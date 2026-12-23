//! Wire request and response DTOs for the AgentCache HTTP API.
//!
//! Keyed requests use a nested `key` field on the wire:
//!
//! ```json
//! { "namespace": "app", "key": { "key": "greeting" }, "allow_stale": false }
//! { "namespace": "app", "key": { "schema": "prompt:v1", "components": { "q": "hi" } } }
//! ```
//!
//! For compatibility with existing clients, deserialization also accepts the
//! flattened forms `{ "namespace": "app", "key": "greeting" }` and
//! `{ "namespace": "app", "schema": "prompt:v1", "components": { ... } }`.
//! Serialization always writes the nested `key` field.

use std::collections::BTreeMap;

use agentcache_core::{
    sha256_hex, CacheError, DeleteRequest, Entry, EntryMeta, GenerationSnapshot, GetRequest,
    GetResult, GetState, InvalidateRequest, InvalidateResult, KeySpec, Persistence, Provenance,
    PruneResult, SetRequest, SetResult, StatsSnapshot, DEFAULT_CONTENT_TYPE,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::constants::{
    DEFAULT_LEASE_MS, MAX_LEASE_MS, PROTOCOL_VERSION, SERVER_NAME, SERVER_VERSION,
};

/// Alias for the namespace generation snapshot carried by lease responses.
pub type GenerationsSnapshot = GenerationSnapshot;

/// Encodes bytes with standard base64 and padding.
pub fn encode_base64(value: &[u8]) -> String {
    BASE64.encode(value)
}

/// Decodes standard base64 with padding.
///
/// Invalid input returns [`CacheError::InvalidInput`].
pub fn decode_base64(value: &str) -> Result<Vec<u8>, CacheError> {
    BASE64
        .decode(value)
        .map_err(|error| CacheError::InvalidInput(format!("value is not valid base64: {error}")))
}

/// Normalizes a keyed request object to always carry a nested `key` object.
///
/// This accepts the canonical nested form and the flattened compatibility
/// forms. It rejects objects that supply both forms.
fn normalize_keyed_object<E: de::Error>(value: Value) -> Result<Value, E> {
    let mut map = match value {
        Value::Object(map) => map,
        _ => return Err(E::custom("request body must be a JSON object")),
    };
    let has_top_schema = map.contains_key("schema");
    let has_top_components = map.contains_key("components");
    let key_value = match map.remove("key") {
        Some(Value::String(raw)) => {
            if has_top_schema || has_top_components {
                return Err(E::custom(
                    "key spec must contain either 'key' or 'schema' and 'components', not both",
                ));
            }
            let mut key_map = Map::new();
            key_map.insert("key".to_string(), Value::String(raw));
            Value::Object(key_map)
        }
        Some(Value::Object(key_map)) => {
            if has_top_schema || has_top_components {
                return Err(E::custom(
                    "key spec must contain either 'key' or 'schema' and 'components', not both",
                ));
            }
            Value::Object(key_map)
        }
        Some(_) => return Err(E::custom("'key' must be a string or a key object")),
        None => {
            let schema = map.remove("schema");
            let components = map.remove("components");
            match (schema, components) {
                (Some(schema), Some(components)) => {
                    let mut key_map = Map::new();
                    key_map.insert("schema".to_string(), schema);
                    key_map.insert("components".to_string(), components);
                    Value::Object(key_map)
                }
                (Some(_), None) => {
                    return Err(E::custom(
                        "key spec with 'schema' must also contain 'components'",
                    ))
                }
                (None, Some(_)) => {
                    return Err(E::custom(
                        "key spec with 'components' must also contain 'schema'",
                    ))
                }
                (None, None) => {
                    return Err(E::custom(
                        "key spec must contain either 'key' or 'schema' and 'components'",
                    ))
                }
            }
        }
    };
    map.insert("key".to_string(), key_value);
    Ok(Value::Object(map))
}

// ---------------------------------------------------------------------------
// Entry wire types
// ---------------------------------------------------------------------------

/// Cached entry with a base64-encoded value, as returned by `get` and hits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryWire {
    /// Standard base64 (with padding) of the plaintext value bytes.
    pub value: String,
    /// Media type of the value.
    pub content_type: String,
    /// Plaintext value length in bytes.
    pub size_bytes: u64,
    /// Creation time in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
    /// Exclusive end of the fresh window.
    pub fresh_until_ms: u64,
    /// Exclusive end of the stale window; `None` when no stale window exists.
    #[serde(default)]
    pub stale_until_ms: Option<u64>,
    /// Entry version: 32 lowercase hexadecimal characters.
    pub version: String,
    /// Lowercase hexadecimal SHA-256 of the plaintext value.
    pub checksum: String,
    /// Deduplicated tags attached to the entry.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Deduplicated data subjects attached to the entry.
    #[serde(default)]
    pub subjects: Vec<String>,
    /// Provenance and trust metadata.
    #[serde(default)]
    pub provenance: Provenance,
    /// True when the entry was persisted to disk.
    #[serde(default)]
    pub persisted: bool,
}

impl EntryWire {
    /// Decodes the base64 value into plaintext bytes.
    pub fn decode_value(&self) -> Result<Vec<u8>, CacheError> {
        decode_base64(&self.value)
    }

    /// Builds [`EntryMeta`] from this wire entry.
    ///
    /// Generation fields are not part of the wire format and default to `0`
    /// and empty maps.
    pub fn to_meta(&self) -> EntryMeta {
        EntryMeta {
            content_type: self.content_type.clone(),
            size_bytes: self.size_bytes,
            created_at_ms: self.created_at_ms,
            fresh_until_ms: self.fresh_until_ms,
            stale_until_ms: self.stale_until_ms,
            version: self.version.clone(),
            checksum: self.checksum.clone(),
            tags: self.tags.clone(),
            subjects: self.subjects.clone(),
            provenance: self.provenance.clone(),
            persisted: self.persisted,
            namespace_generation: 0,
            tag_generations: BTreeMap::new(),
            subject_generations: BTreeMap::new(),
        }
    }

    /// Converts this wire entry into a core [`Entry`].
    ///
    /// The function decodes the base64 value and checks both `size_bytes` and
    /// `checksum` against the decoded bytes. A mismatch returns
    /// [`CacheError::InvalidInput`]. Generation fields default to `0` and empty
    /// maps.
    pub fn to_entry(&self) -> Result<Entry, CacheError> {
        let value = self.decode_value()?;
        if self.size_bytes != value.len() as u64 {
            return Err(CacheError::InvalidInput(format!(
                "entry size_bytes {} does not match decoded value length {}",
                self.size_bytes,
                value.len()
            )));
        }
        let checksum = sha256_hex(&value);
        if !self.checksum.eq_ignore_ascii_case(&checksum) {
            return Err(CacheError::InvalidInput(
                "entry checksum does not match decoded value".to_string(),
            ));
        }
        Ok(Entry {
            meta: self.to_meta(),
            value,
        })
    }
}

impl From<&Entry> for EntryWire {
    fn from(entry: &Entry) -> Self {
        let meta = &entry.meta;
        Self {
            value: encode_base64(&entry.value),
            content_type: meta.content_type.clone(),
            size_bytes: meta.size_bytes,
            created_at_ms: meta.created_at_ms,
            fresh_until_ms: meta.fresh_until_ms,
            stale_until_ms: meta.stale_until_ms,
            version: meta.version.clone(),
            checksum: meta.checksum.clone(),
            tags: meta.tags.clone(),
            subjects: meta.subjects.clone(),
            provenance: meta.provenance.clone(),
            persisted: meta.persisted,
        }
    }
}

impl From<Entry> for EntryWire {
    fn from(entry: Entry) -> Self {
        Self::from(&entry)
    }
}

impl TryFrom<&EntryWire> for Entry {
    type Error = CacheError;

    fn try_from(entry: &EntryWire) -> Result<Self, Self::Error> {
        entry.to_entry()
    }
}

impl TryFrom<EntryWire> for Entry {
    type Error = CacheError;

    fn try_from(entry: EntryWire) -> Result<Self, Self::Error> {
        entry.to_entry()
    }
}

/// Entry metadata without the value, as returned by `set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryMetaWire {
    /// Media type of the value.
    pub content_type: String,
    /// Plaintext value length in bytes.
    pub size_bytes: u64,
    /// Creation time in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
    /// Exclusive end of the fresh window.
    pub fresh_until_ms: u64,
    /// Exclusive end of the stale window; `None` when no stale window exists.
    #[serde(default)]
    pub stale_until_ms: Option<u64>,
    /// Entry version: 32 lowercase hexadecimal characters.
    pub version: String,
    /// Lowercase hexadecimal SHA-256 of the plaintext value.
    pub checksum: String,
    /// Deduplicated tags attached to the entry.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Deduplicated data subjects attached to the entry.
    #[serde(default)]
    pub subjects: Vec<String>,
    /// Provenance and trust metadata.
    #[serde(default)]
    pub provenance: Provenance,
    /// True when the entry was persisted to disk.
    #[serde(default)]
    pub persisted: bool,
}

impl From<&EntryMeta> for EntryMetaWire {
    fn from(meta: &EntryMeta) -> Self {
        Self {
            content_type: meta.content_type.clone(),
            size_bytes: meta.size_bytes,
            created_at_ms: meta.created_at_ms,
            fresh_until_ms: meta.fresh_until_ms,
            stale_until_ms: meta.stale_until_ms,
            version: meta.version.clone(),
            checksum: meta.checksum.clone(),
            tags: meta.tags.clone(),
            subjects: meta.subjects.clone(),
            provenance: meta.provenance.clone(),
            persisted: meta.persisted,
        }
    }
}

impl From<&EntryWire> for EntryMetaWire {
    fn from(entry: &EntryWire) -> Self {
        Self {
            content_type: entry.content_type.clone(),
            size_bytes: entry.size_bytes,
            created_at_ms: entry.created_at_ms,
            fresh_until_ms: entry.fresh_until_ms,
            stale_until_ms: entry.stale_until_ms,
            version: entry.version.clone(),
            checksum: entry.checksum.clone(),
            tags: entry.tags.clone(),
            subjects: entry.subjects.clone(),
            provenance: entry.provenance.clone(),
            persisted: entry.persisted,
        }
    }
}

// ---------------------------------------------------------------------------
// get
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/get`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GetRequestWire {
    /// Namespace to read from.
    pub namespace: String,
    /// Key specification; serializes as a nested `{ "key": ... }` object.
    pub key: KeySpec,
    /// When true, entries inside their stale window are returned. Defaults to false.
    pub allow_stale: bool,
}

#[derive(Deserialize)]
struct GetRequestCanonical {
    namespace: String,
    key: KeySpec,
    #[serde(default)]
    allow_stale: bool,
}

impl<'de> Deserialize<'de> for GetRequestWire {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let normalized = normalize_keyed_object::<D::Error>(value)?;
        let parsed: GetRequestCanonical =
            serde_json::from_value(normalized).map_err(de::Error::custom)?;
        Ok(Self {
            namespace: parsed.namespace,
            key: parsed.key,
            allow_stale: parsed.allow_stale,
        })
    }
}

impl GetRequestWire {
    /// Creates a request with `allow_stale = false`.
    pub fn new(namespace: impl Into<String>, key: KeySpec) -> Self {
        Self {
            namespace: namespace.into(),
            key,
            allow_stale: false,
        }
    }

    /// Sets `allow_stale`.
    pub fn with_allow_stale(mut self, allow_stale: bool) -> Self {
        self.allow_stale = allow_stale;
        self
    }

    /// Converts this wire request into a core [`GetRequest`].
    pub fn to_core_request(&self) -> GetRequest {
        GetRequest {
            namespace: self.namespace.clone(),
            key: self.key.clone(),
            allow_stale: self.allow_stale,
        }
    }
}

impl From<&GetRequest> for GetRequestWire {
    fn from(request: &GetRequest) -> Self {
        Self {
            namespace: request.namespace.clone(),
            key: request.key.clone(),
            allow_stale: request.allow_stale,
        }
    }
}

/// Response body for `POST /v1/get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetResponse {
    /// `fresh`, `stale`, or `miss`.
    pub state: GetState,
    /// The entry for fresh and stale results; omitted for a miss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<EntryWire>,
}

impl GetResponse {
    /// Creates a miss response. The serialized form is `{"state":"miss"}`.
    pub fn miss() -> Self {
        Self {
            state: GetState::Miss,
            entry: None,
        }
    }

    /// Creates a hit response. A miss state is normalized to [`GetResponse::miss`].
    pub fn hit(state: GetState, entry: EntryWire) -> Self {
        match state {
            GetState::Fresh | GetState::Stale => Self {
                state,
                entry: Some(entry),
            },
            GetState::Miss => Self::miss(),
        }
    }

    /// Converts a core [`GetResult`] into a wire response.
    pub fn from_result(result: &GetResult) -> Self {
        match (result.state, &result.entry) {
            (GetState::Fresh | GetState::Stale, Some(entry)) => {
                Self::hit(result.state, EntryWire::from(entry))
            }
            _ => Self::miss(),
        }
    }

    /// Returns true for fresh and stale responses that carry an entry.
    pub fn is_hit(&self) -> bool {
        self.state != GetState::Miss && self.entry.is_some()
    }
}

impl From<&GetResult> for GetResponse {
    fn from(result: &GetResult) -> Self {
        Self::from_result(result)
    }
}

impl From<GetResult> for GetResponse {
    fn from(result: GetResult) -> Self {
        Self::from_result(&result)
    }
}

// ---------------------------------------------------------------------------
// set
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/set`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetRequestWire {
    /// Namespace to write to.
    pub namespace: String,
    /// Key specification; serializes as a nested `{ "key": ... }` object.
    pub key: KeySpec,
    /// Standard base64 (with padding) of the plaintext value.
    pub value: String,
    /// Media type of the value; defaults to `application/octet-stream`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// Time-to-live in milliseconds.
    pub ttl_ms: u64,
    /// Stale window length in milliseconds; defaults to `0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_ms: Option<u64>,
    /// Tags attached to the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Data subjects attached to the entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subjects: Option<Vec<String>>,
    /// Provenance and trust metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
    /// Requested persistence mode: `auto`, `memory`, or `disk`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistence: Option<Persistence>,
    /// Optional load-lease identifier acquired before loading the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
}

#[derive(Deserialize)]
struct SetRequestCanonical {
    namespace: String,
    key: KeySpec,
    value: String,
    #[serde(default)]
    content_type: Option<String>,
    ttl_ms: u64,
    #[serde(default)]
    stale_ms: Option<u64>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    subjects: Option<Vec<String>>,
    #[serde(default)]
    provenance: Option<Provenance>,
    #[serde(default)]
    persistence: Option<Persistence>,
    #[serde(default)]
    lease_id: Option<String>,
}

impl<'de> Deserialize<'de> for SetRequestWire {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let normalized = normalize_keyed_object::<D::Error>(value)?;
        let parsed: SetRequestCanonical =
            serde_json::from_value(normalized).map_err(de::Error::custom)?;
        Ok(Self {
            namespace: parsed.namespace,
            key: parsed.key,
            value: parsed.value,
            content_type: parsed.content_type,
            ttl_ms: parsed.ttl_ms,
            stale_ms: parsed.stale_ms,
            tags: parsed.tags,
            subjects: parsed.subjects,
            provenance: parsed.provenance,
            persistence: parsed.persistence,
            lease_id: parsed.lease_id,
        })
    }
}

impl SetRequestWire {
    /// Creates a minimal set request with a base64-encoded value.
    ///
    /// Optional fields stay `None` so the serialized body omits them.
    pub fn new(namespace: impl Into<String>, key: KeySpec, value: &[u8], ttl_ms: u64) -> Self {
        Self {
            namespace: namespace.into(),
            key,
            value: encode_base64(value),
            content_type: None,
            ttl_ms,
            stale_ms: None,
            tags: None,
            subjects: None,
            provenance: None,
            persistence: None,
            lease_id: None,
        }
    }

    /// Sets `content_type`.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Sets `stale_ms`.
    pub fn with_stale_ms(mut self, stale_ms: u64) -> Self {
        self.stale_ms = Some(stale_ms);
        self
    }

    /// Sets `tags`.
    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Sets `subjects`.
    pub fn with_subjects(mut self, subjects: Vec<String>) -> Self {
        self.subjects = Some(subjects);
        self
    }

    /// Sets `provenance`.
    pub fn with_provenance(mut self, provenance: Provenance) -> Self {
        self.provenance = Some(provenance);
        self
    }

    /// Sets `persistence`.
    pub fn with_persistence(mut self, persistence: Persistence) -> Self {
        self.persistence = Some(persistence);
        self
    }

    /// Sets `lease_id`.
    pub fn with_lease_id(mut self, lease_id: impl Into<String>) -> Self {
        self.lease_id = Some(lease_id.into());
        self
    }

    /// Decodes the base64 value into plaintext bytes.
    pub fn decode_value(&self) -> Result<Vec<u8>, CacheError> {
        decode_base64(&self.value)
    }

    /// Converts this wire request into a core [`SetRequest`].
    ///
    /// The function decodes the base64 value. `lease_id` is not part of
    /// [`SetRequest`] and stays with the daemon.
    pub fn to_core_request(&self) -> Result<SetRequest, CacheError> {
        Ok(SetRequest {
            namespace: self.namespace.clone(),
            key: self.key.clone(),
            value: self.decode_value()?,
            content_type: self
                .content_type
                .clone()
                .unwrap_or_else(|| DEFAULT_CONTENT_TYPE.to_string()),
            ttl_ms: self.ttl_ms,
            stale_ms: self.stale_ms.unwrap_or(0),
            tags: self.tags.clone().unwrap_or_default(),
            subjects: self.subjects.clone().unwrap_or_default(),
            provenance: self.provenance.clone().unwrap_or_default(),
            persistence: self.persistence.unwrap_or_default(),
        })
    }
}

impl From<&SetRequest> for SetRequestWire {
    fn from(request: &SetRequest) -> Self {
        Self {
            namespace: request.namespace.clone(),
            key: request.key.clone(),
            value: encode_base64(&request.value),
            content_type: Some(request.content_type.clone()),
            ttl_ms: request.ttl_ms,
            stale_ms: (request.stale_ms != 0).then_some(request.stale_ms),
            tags: (!request.tags.is_empty()).then(|| request.tags.clone()),
            subjects: (!request.subjects.is_empty()).then(|| request.subjects.clone()),
            provenance: (request.provenance != Provenance::default())
                .then(|| request.provenance.clone()),
            persistence: Some(request.persistence),
            lease_id: None,
        }
    }
}

/// Response body for `POST /v1/set`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetResponse {
    /// Always true for a successful set.
    pub stored: bool,
    /// True when the entry was written to disk.
    pub persisted: bool,
    /// Metadata of the stored entry, without the value.
    pub entry: EntryMetaWire,
}

impl SetResponse {
    /// Converts a core [`SetResult`] into a wire response.
    pub fn from_result(result: &SetResult) -> Self {
        Self {
            stored: result.stored,
            persisted: result.persisted,
            entry: EntryMetaWire::from(&result.entry),
        }
    }
}

impl From<&SetResult> for SetResponse {
    fn from(result: &SetResult) -> Self {
        Self::from_result(result)
    }
}

impl From<SetResult> for SetResponse {
    fn from(result: SetResult) -> Self {
        Self::from_result(&result)
    }
}

// ---------------------------------------------------------------------------
// delete
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/delete`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeleteRequestWire {
    /// Namespace to delete from.
    pub namespace: String,
    /// Key specification; serializes as a nested `{ "key": ... }` object.
    pub key: KeySpec,
    /// When present, delete only when the current entry has this exact version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<String>,
}

#[derive(Deserialize)]
struct DeleteRequestCanonical {
    namespace: String,
    key: KeySpec,
    #[serde(default)]
    expected_version: Option<String>,
}

impl<'de> Deserialize<'de> for DeleteRequestWire {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let normalized = normalize_keyed_object::<D::Error>(value)?;
        let parsed: DeleteRequestCanonical =
            serde_json::from_value(normalized).map_err(de::Error::custom)?;
        Ok(Self {
            namespace: parsed.namespace,
            key: parsed.key,
            expected_version: parsed.expected_version,
        })
    }
}

impl DeleteRequestWire {
    /// Creates a delete request without a version precondition.
    pub fn new(namespace: impl Into<String>, key: KeySpec) -> Self {
        Self {
            namespace: namespace.into(),
            key,
            expected_version: None,
        }
    }

    /// Sets `expected_version`.
    pub fn with_expected_version(mut self, expected_version: impl Into<String>) -> Self {
        self.expected_version = Some(expected_version.into());
        self
    }

    /// Converts this wire request into a core [`DeleteRequest`].
    pub fn to_core_request(&self) -> DeleteRequest {
        DeleteRequest {
            namespace: self.namespace.clone(),
            key: self.key.clone(),
            expected_version: self.expected_version.clone(),
        }
    }
}

impl From<&DeleteRequest> for DeleteRequestWire {
    fn from(request: &DeleteRequest) -> Self {
        Self {
            namespace: request.namespace.clone(),
            key: request.key.clone(),
            expected_version: request.expected_version.clone(),
        }
    }
}

/// Response body for `POST /v1/delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteResponse {
    /// True when an entry was deleted.
    pub deleted: bool,
}

impl From<bool> for DeleteResponse {
    fn from(deleted: bool) -> Self {
        Self { deleted }
    }
}

// ---------------------------------------------------------------------------
// invalidate
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/invalidate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidateRequestWire {
    /// Namespace that owns the tags.
    pub namespace: String,
    /// Tags to invalidate.
    pub tags: Vec<String>,
}

impl InvalidateRequestWire {
    /// Creates an invalidation request.
    pub fn new(namespace: impl Into<String>, tags: Vec<String>) -> Self {
        Self {
            namespace: namespace.into(),
            tags,
        }
    }

    /// Converts this wire request into a core [`InvalidateRequest`].
    pub fn to_core_request(&self) -> InvalidateRequest {
        InvalidateRequest {
            namespace: self.namespace.clone(),
            tags: self.tags.clone(),
        }
    }
}

impl From<&InvalidateRequest> for InvalidateRequestWire {
    fn from(request: &InvalidateRequest) -> Self {
        Self {
            namespace: request.namespace.clone(),
            tags: request.tags.clone(),
        }
    }
}

/// Response body for `POST /v1/invalidate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidateResponse {
    /// New generation value for each unique invalidated tag.
    pub generations: BTreeMap<String, u64>,
}

impl From<&InvalidateResult> for InvalidateResponse {
    fn from(result: &InvalidateResult) -> Self {
        Self {
            generations: result.generations.clone(),
        }
    }
}

impl From<InvalidateResult> for InvalidateResponse {
    fn from(result: InvalidateResult) -> Self {
        Self {
            generations: result.generations,
        }
    }
}

// ---------------------------------------------------------------------------
// erase and prune
// ---------------------------------------------------------------------------

/// The single selector chosen by an erase request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EraseSelection {
    /// Erase the entire namespace.
    All,
    /// Erase entries attached to the listed subjects.
    Subjects,
}

/// Validates that an erase request provides exactly one selector.
///
/// `all: Some(true)` selects [`EraseSelection::All`]. Otherwise `subjects`
/// must be `Some` and non-empty and selects [`EraseSelection::Subjects`].
/// Supplying both selectors, an empty subject list, or neither selector returns
/// [`CacheError::InvalidInput`].
pub fn validate_erase_selector(
    all: Option<bool>,
    subjects: Option<&[String]>,
) -> Result<EraseSelection, CacheError> {
    if all.unwrap_or(false) {
        if subjects.is_some() {
            return Err(CacheError::invalid_input(
                "erase request must use exactly one selector: 'all' or 'subjects'",
            ));
        }
        return Ok(EraseSelection::All);
    }
    match subjects {
        Some(subjects) if !subjects.is_empty() => Ok(EraseSelection::Subjects),
        Some(_) => Err(CacheError::invalid_input(
            "erase 'subjects' must not be empty",
        )),
        None => Err(CacheError::invalid_input(
            "erase request requires 'all': true or a non-empty 'subjects' list",
        )),
    }
}

/// Request body for `POST /v1/erase`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraseRequestWire {
    /// Namespace to erase from.
    pub namespace: String,
    /// Set to `true` to erase the whole namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub all: Option<bool>,
    /// Non-empty list of data subjects to erase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subjects: Option<Vec<String>>,
}

impl EraseRequestWire {
    /// Creates a namespace erase request: `all: Some(true)`.
    pub fn all(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            all: Some(true),
            subjects: None,
        }
    }

    /// Creates a subject erase request.
    pub fn subjects(namespace: impl Into<String>, subjects: Vec<String>) -> Self {
        Self {
            namespace: namespace.into(),
            all: None,
            subjects: Some(subjects),
        }
    }

    /// Returns the single selector of this request, or [`CacheError::InvalidInput`].
    pub fn selector(&self) -> Result<EraseSelection, CacheError> {
        validate_erase_selector(self.all, self.subjects.as_deref())
    }
}

/// Response body for `POST /v1/erase`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraseResponse {
    /// Number of entries removed from disk by the erase operation.
    pub erased_entries: u64,
}

impl From<u64> for EraseResponse {
    fn from(erased_entries: u64) -> Self {
        Self { erased_entries }
    }
}

/// Response body for `POST /v1/prune`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneResponse {
    /// Total entries removed from memory and disk.
    pub erased_entries: u64,
}

impl From<&PruneResult> for PruneResponse {
    fn from(result: &PruneResult) -> Self {
        Self {
            erased_entries: result.total_removed(),
        }
    }
}

impl From<PruneResult> for PruneResponse {
    fn from(result: PruneResult) -> Self {
        Self::from(&result)
    }
}

// ---------------------------------------------------------------------------
// leases
// ---------------------------------------------------------------------------

/// Request body for `POST /v1/lease/acquire`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LeaseAcquireRequest {
    /// Namespace of the key to load.
    pub namespace: String,
    /// Key specification; serializes as a nested `{ "key": ... }` object.
    pub key: KeySpec,
    /// When true, a stale entry counts as a hit. Defaults to false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_stale: Option<bool>,
    /// Requested lease duration in milliseconds; defaults to 30000, maximum 300000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_ms: Option<u64>,
}

#[derive(Deserialize)]
struct LeaseAcquireCanonical {
    namespace: String,
    key: KeySpec,
    #[serde(default)]
    allow_stale: Option<bool>,
    #[serde(default)]
    lease_ms: Option<u64>,
}

impl<'de> Deserialize<'de> for LeaseAcquireRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let normalized = normalize_keyed_object::<D::Error>(value)?;
        let parsed: LeaseAcquireCanonical =
            serde_json::from_value(normalized).map_err(de::Error::custom)?;
        Ok(Self {
            namespace: parsed.namespace,
            key: parsed.key,
            allow_stale: parsed.allow_stale,
            lease_ms: parsed.lease_ms,
        })
    }
}

impl LeaseAcquireRequest {
    /// Creates a lease acquire request with default `allow_stale` and `lease_ms`.
    pub fn new(namespace: impl Into<String>, key: KeySpec) -> Self {
        Self {
            namespace: namespace.into(),
            key,
            allow_stale: None,
            lease_ms: None,
        }
    }

    /// Sets `allow_stale`.
    pub fn with_allow_stale(mut self, allow_stale: bool) -> Self {
        self.allow_stale = Some(allow_stale);
        self
    }

    /// Sets `lease_ms`.
    pub fn with_lease_ms(mut self, lease_ms: u64) -> Self {
        self.lease_ms = Some(lease_ms);
        self
    }

    /// Returns the effective `allow_stale` value, defaulting to false.
    pub fn allow_stale_enabled(&self) -> bool {
        self.allow_stale.unwrap_or(false)
    }

    /// Returns the effective lease duration and validates `1..=300000`.
    ///
    /// `None` defaults to [`DEFAULT_LEASE_MS`]. Invalid durations return
    /// [`CacheError::InvalidInput`].
    pub fn resolved_lease_ms(&self) -> Result<u64, CacheError> {
        let lease_ms = self.lease_ms.unwrap_or(DEFAULT_LEASE_MS);
        if lease_ms == 0 || lease_ms > MAX_LEASE_MS {
            return Err(CacheError::InvalidInput(format!(
                "lease_ms must be 1..={MAX_LEASE_MS}"
            )));
        }
        Ok(lease_ms)
    }
}

/// Status of a lease acquire response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseStatus {
    /// A serveable entry exists; no lease was created.
    Hit,
    /// A lease was granted to the caller.
    Acquired,
    /// Another caller holds a lease for this key.
    Wait,
}

/// Response body for `POST /v1/lease/acquire`.
///
/// Only the fields for the active [`LeaseStatus`] are present on the wire:
///
/// - `hit`: `status`, `state`, `entry`
/// - `acquired`: `status`, `lease_id`, `expires_at_ms`, `generations`
/// - `wait`: `status`, `retry_after_ms`, `expires_at_ms`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseAcquireResponse {
    /// Response status.
    pub status: LeaseStatus,
    /// Entry state for a hit: `fresh` or `stale`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<GetState>,
    /// Entry for a hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<EntryWire>,
    /// Lease identifier for an acquired lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_id: Option<String>,
    /// Lease expiry in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// Retry hint for a wait response, in milliseconds (25..=100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    /// Namespace generation snapshot captured when the lease was acquired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generations: Option<GenerationsSnapshot>,
}

impl LeaseAcquireResponse {
    /// Creates a hit response.
    ///
    /// Callers pass [`GetState::Fresh`] or [`GetState::Stale`].
    pub fn hit(state: GetState, entry: EntryWire) -> Self {
        Self {
            status: LeaseStatus::Hit,
            state: Some(state),
            entry: Some(entry),
            lease_id: None,
            expires_at_ms: None,
            retry_after_ms: None,
            generations: None,
        }
    }

    /// Creates a hit response from a core [`GetResult`], or `None` for a miss.
    pub fn from_get_result(result: &GetResult) -> Option<Self> {
        match (result.state, &result.entry) {
            (GetState::Fresh | GetState::Stale, Some(entry)) => {
                Some(Self::hit(result.state, EntryWire::from(entry)))
            }
            _ => None,
        }
    }

    /// Creates an acquired response.
    pub fn acquired(
        lease_id: impl Into<String>,
        expires_at_ms: u64,
        generations: GenerationsSnapshot,
    ) -> Self {
        Self {
            status: LeaseStatus::Acquired,
            state: None,
            entry: None,
            lease_id: Some(lease_id.into()),
            expires_at_ms: Some(expires_at_ms),
            retry_after_ms: None,
            generations: Some(generations),
        }
    }

    /// Creates a wait response.
    pub fn wait(retry_after_ms: u64, expires_at_ms: u64) -> Self {
        Self {
            status: LeaseStatus::Wait,
            state: None,
            entry: None,
            lease_id: None,
            expires_at_ms: Some(expires_at_ms),
            retry_after_ms: Some(retry_after_ms),
            generations: None,
        }
    }
}

/// Request body for `POST /v1/lease/release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReleaseRequest {
    /// Lease identifier returned by `lease/acquire`.
    pub lease_id: String,
}

impl LeaseReleaseRequest {
    /// Creates a lease release request.
    pub fn new(lease_id: impl Into<String>) -> Self {
        Self {
            lease_id: lease_id.into(),
        }
    }
}

/// Response body for `POST /v1/lease/release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseReleaseResponse {
    /// True when the caller's active lease was released.
    pub released: bool,
}

impl From<bool> for LeaseReleaseResponse {
    fn from(released: bool) -> Self {
        Self { released }
    }
}

// ---------------------------------------------------------------------------
// stats, health, shutdown
// ---------------------------------------------------------------------------

/// Server-side counters and gauges reported inside [`StatsResponse`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerStats {
    /// Total HTTP requests received by the daemon.
    pub requests: u64,
    /// Requests that ended with an error response.
    pub errors: u64,
    /// Rejected requests without a valid bearer token.
    pub unauthorized: u64,
    /// Rejected requests from authenticated callers without permission.
    pub forbidden: u64,
    /// Requests rejected because the lease table is full.
    pub rate_limited: u64,
    /// Load leases granted (`status: "acquired"`).
    pub leases_acquired: u64,
    /// Lease acquire responses with `status: "wait"`.
    pub lease_waits: u64,
    /// Leases released explicitly or consumed by a lease-backed set.
    pub lease_releases: u64,
    /// Leases that are currently active.
    pub active_leases: u64,
}

/// Response body for `GET /v1/stats`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsResponse {
    /// Core cache counters and L1 gauges.
    pub core: agentcache_core::CoreStats,
    /// Disk tier counters.
    pub disk: agentcache_core::DiskStats,
    /// Daemon request and lease counters.
    pub server: ServerStats,
}

impl StatsResponse {
    /// Creates a stats response from its three sections.
    pub fn new(
        core: agentcache_core::CoreStats,
        disk: agentcache_core::DiskStats,
        server: ServerStats,
    ) -> Self {
        Self { core, disk, server }
    }

    /// Combines a core [`StatsSnapshot`] with server counters.
    pub fn from_snapshot(snapshot: &StatsSnapshot, server: ServerStats) -> Self {
        Self {
            core: snapshot.core.clone(),
            disk: snapshot.disk.clone(),
            server,
        }
    }
}

/// Response body for `GET /health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    /// Always `"ok"` for a healthy daemon.
    pub status: String,
    /// Server name: `"agentcache"`.
    pub name: String,
    /// Server version: `"0.1.0"` for v0.1.
    pub version: String,
    /// Wire protocol version: `1` for v0.1.
    pub protocol: u32,
}

impl HealthResponse {
    /// Creates the healthy response for this build.
    pub fn ok() -> Self {
        Self {
            status: "ok".to_string(),
            name: SERVER_NAME.to_string(),
            version: SERVER_VERSION.to_string(),
            protocol: PROTOCOL_VERSION,
        }
    }
}

impl Default for HealthResponse {
    fn default() -> Self {
        Self::ok()
    }
}

/// Response body for `POST /v1/admin/shutdown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShutdownResponse {
    /// Always true when shutdown was accepted.
    pub ok: bool,
}

impl Default for ShutdownResponse {
    fn default() -> Self {
        Self { ok: true }
    }
}

impl From<bool> for ShutdownResponse {
    fn from(ok: bool) -> Self {
        Self { ok }
    }
}
