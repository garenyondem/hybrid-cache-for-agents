//! Key specifications, canonical key resolution, and storage identifiers.
//!
//! A [`KeySpec`] is either a raw key (`{ "key": "..." }`) or a canonical key
//! (`{ "schema": "...", "components": <any JSON value> }`). Resolution maps a
//! key specification to a domain-separated, prefixed resolved key:
//!
//! - Raw: `"k:" + key`
//! - Canonical: `"j:" + hex(SHA-256("agentcache.key.v1\0" + schema + "\0" + JCS(components)))`
//!
//! where `JCS` is RFC 8785 JSON Canonicalization Scheme output as produced by
//! [`serde_jcs`].

use std::fmt;

use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::ser::{SerializeMap, Serializer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::CacheError;
use crate::validation::{validate_namespace, validate_schema};

/// Maximum raw key length in UTF-8 bytes (1024).
pub const MAX_RAW_KEY_BYTES: usize = 1024;
pub use crate::validation::MAX_SCHEMA_BYTES;
/// Maximum canonical component JSON size after JCS serialization (64 KiB).
pub const MAX_CANONICAL_COMPONENTS_BYTES: usize = 64 * 1024;

/// Prefix of a resolved raw key.
pub const RAW_KEY_PREFIX: &str = "k:";
/// Prefix of a resolved canonical key.
pub const CANONICAL_KEY_PREFIX: &str = "j:";

/// Domain separator for canonical key digests.
pub const KEY_DIGEST_DOMAIN: &str = "agentcache.key.v1";
/// Domain separator for storage identifiers.
pub const STORAGE_ID_DOMAIN: &str = "agentcache.storage.v1";
/// Domain separator for resolved key hashes.
pub const RESOLVED_KEY_DOMAIN: &str = "agentcache.resolved.v1";

/// Returns the lowercase hexadecimal SHA-256 digest of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Computes `SHA-256(domain + "\0" + part[0] + "\0" + part[1] + ...)`.
fn domain_digest(domain: &str, parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0u8]);
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            hasher.update([0u8]);
        }
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// A key specification supplied with cache requests.
///
/// # JSON representation
///
/// `KeySpec` serializes and deserializes as a JSON object in one of two
/// shapes:
///
/// - `{ "key": "<non-empty string, <= 1024 UTF-8 bytes>" }`
/// - `{ "schema": "<1..128 identifier chars>", "components": <any JSON value> }`
///
/// Objects that contain both shapes or neither shape are rejected. Raw key
/// length, schema bounds, and duplicate object keys inside `components` (at any
/// nesting level) are enforced during deserialization. The 64 KiB JCS
/// canonical-size bound is checked by [`KeySpec::validate`] and
/// [`KeySpec::resolve`], which return `CacheError::TooLarge`. Unknown sibling
/// keys are ignored so that `KeySpec` can be used with `#[serde(flatten)]`
/// inside larger wire request objects.
#[derive(Debug, Clone, PartialEq)]
pub enum KeySpec {
    // JSON numbers are compared by representation, so `KeySpec` is `PartialEq`
    // but not `Eq`.
    /// A raw key. The resolved key is `"k:" + key`.
    Raw {
        /// Non-empty raw key of at most 1024 UTF-8 bytes.
        key: String,
    },
    /// A canonical JSON key.
    Canonical {
        /// Schema identifier of 1..=128 identifier characters.
        schema: String,
        /// Any JSON value. Its JCS form must not exceed 64 KiB.
        components: Value,
    },
}

impl KeySpec {
    /// Creates a raw key specification.
    pub fn raw(key: impl Into<String>) -> Self {
        Self::Raw { key: key.into() }
    }

    /// Creates a canonical key specification.
    pub fn canonical(schema: impl Into<String>, components: impl Into<Value>) -> Self {
        Self::Canonical {
            schema: schema.into(),
            components: components.into(),
        }
    }

    /// Returns the raw key string when this is a raw key.
    pub fn as_raw(&self) -> Option<&str> {
        match self {
            Self::Raw { key } => Some(key),
            Self::Canonical { .. } => None,
        }
    }

    /// Returns the schema when this is a canonical key.
    pub fn schema(&self) -> Option<&str> {
        match self {
            Self::Raw { .. } => None,
            Self::Canonical { schema, .. } => Some(schema),
        }
    }

    /// Returns the RFC 8785 JCS serialization of `components`.
    ///
    /// Returns `Ok(None)` for raw keys. For canonical keys the schema and
    /// the 64 KiB component bound are checked. JSON values that cannot be
    /// serialized (for example non-finite numbers) yield
    /// [`CacheError::InvalidInput`].
    pub fn jcs(&self) -> Result<Option<String>, CacheError> {
        match self {
            Self::Raw { .. } => Ok(None),
            Self::Canonical { schema, components } => canonical_jcs(schema, components).map(Some),
        }
    }

    /// Validates the key specification against the fixed key bounds.
    pub fn validate(&self) -> Result<(), CacheError> {
        match self {
            Self::Raw { key } => validate_raw_key(key),
            Self::Canonical { .. } => self.jcs().map(|_| ()),
        }
    }

    /// Validates and resolves this key specification.
    ///
    /// The returned [`ResolvedKey`] contains the prefixed resolved key and its
    /// `key_hash`. Use [`ResolvedKey::disk_id`] or [`compute_disk_id`] to
    /// obtain the storage identifier for a namespace. Canonical components
    /// are serialized with JCS once per resolution.
    pub fn resolve(&self) -> Result<ResolvedKey, CacheError> {
        let resolved_key = match self {
            Self::Raw { key } => {
                validate_raw_key(key)?;
                format!("{RAW_KEY_PREFIX}{key}")
            }
            Self::Canonical { schema, components } => {
                let canonical = canonical_jcs(schema, components)?;
                let digest = domain_digest(
                    KEY_DIGEST_DOMAIN,
                    &[schema.as_bytes(), canonical.as_bytes()],
                );
                format!("{CANONICAL_KEY_PREFIX}{}", hex::encode(digest))
            }
        };
        let key_hash = hex::encode(domain_digest(
            RESOLVED_KEY_DOMAIN,
            &[resolved_key.as_bytes()],
        ));
        Ok(ResolvedKey {
            resolved_key,
            key_hash,
        })
    }
}

fn validate_raw_key(key: &str) -> Result<(), CacheError> {
    if key.is_empty() || key.len() > MAX_RAW_KEY_BYTES {
        return Err(CacheError::invalid_input(format!(
            "raw key must be 1..={MAX_RAW_KEY_BYTES} UTF-8 bytes"
        )));
    }
    Ok(())
}

/// Validates schema and computes canonical JCS once, enforcing the 64 KiB bound.
fn canonical_jcs(schema: &str, components: &Value) -> Result<String, CacheError> {
    validate_schema(schema)?;
    let canonical = serde_jcs::to_string(components).map_err(|error| {
        CacheError::invalid_input(format!(
            "canonical key components cannot be serialized as JCS: {error}"
        ))
    })?;
    if canonical.len() > MAX_CANONICAL_COMPONENTS_BYTES {
        return Err(CacheError::TooLarge(format!(
            "canonical key components are {} bytes after JCS serialization; maximum is {MAX_CANONICAL_COMPONENTS_BYTES}",
            canonical.len()
        )));
    }
    Ok(canonical)
}

impl fmt::Display for KeySpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Raw { key } => write!(f, "raw key {key:?}"),
            Self::Canonical { schema, .. } => write!(f, "canonical key schema {schema:?}"),
        }
    }
}

impl Serialize for KeySpec {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Raw { key } => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("key", key)?;
                map.end()
            }
            Self::Canonical { schema, components } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("schema", schema)?;
                map.serialize_entry("components", components)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for KeySpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(KeySpecVisitor)
    }
}

struct KeySpecVisitor;

impl<'de> Visitor<'de> for KeySpecVisitor {
    type Value = KeySpec;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a key spec object with 'key' or with 'schema' and 'components'")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut raw_key: Option<Value> = None;
        let mut schema: Option<Value> = None;
        let mut components: Option<Value> = None;

        while let Some(field) = map.next_key::<String>()? {
            match field.as_str() {
                "key" => {
                    if raw_key.is_some() {
                        return Err(de::Error::custom("duplicate 'key' field in key spec"));
                    }
                    raw_key = Some(map.next_value::<UniqueValue>()?.0);
                }
                "schema" => {
                    if schema.is_some() {
                        return Err(de::Error::custom("duplicate 'schema' field in key spec"));
                    }
                    schema = Some(map.next_value::<UniqueValue>()?.0);
                }
                "components" => {
                    if components.is_some() {
                        return Err(de::Error::custom(
                            "duplicate 'components' field in key spec",
                        ));
                    }
                    components = Some(map.next_value::<UniqueValue>()?.0);
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }

        if raw_key.is_some() && (schema.is_some() || components.is_some()) {
            return Err(de::Error::custom(
                "key spec must contain either 'key' or 'schema' and 'components', not both",
            ));
        }

        if let Some(value) = raw_key {
            let key = match value {
                Value::String(key) => key,
                _ => return Err(de::Error::custom("'key' must be a string")),
            };
            validate_raw_key(&key).map_err(|error| de::Error::custom(error.message()))?;
            return Ok(KeySpec::Raw { key });
        }

        match (schema, components) {
            (Some(schema_value), Some(components)) => {
                let schema = match schema_value {
                    Value::String(schema) => schema,
                    _ => return Err(de::Error::custom("'schema' must be a string")),
                };
                validate_schema(&schema).map_err(|error| de::Error::custom(error.message()))?;
                Ok(KeySpec::Canonical { schema, components })
            }
            (Some(_), None) => Err(de::Error::custom(
                "key spec with 'schema' must also contain 'components'",
            )),
            (None, Some(_)) => Err(de::Error::custom(
                "key spec with 'components' must also contain 'schema'",
            )),
            (None, None) => Err(de::Error::custom(
                "key spec must contain either 'key' or 'schema' and 'components'",
            )),
        }
    }
}

/// Parses JSON bytes into a [`Value`], rejecting duplicate object keys at any nesting level.
///
/// Standard `serde_json::Value` deserialization keeps the last duplicate key.
/// Request bodies and canonical components use this parser so ambiguous JSON is
/// rejected instead of silently overwriting an earlier value.
pub fn parse_json_strict(bytes: &[u8]) -> Result<Value, CacheError> {
    serde_json::from_slice::<UniqueValue>(bytes)
        .map(|wrapped| wrapped.0)
        .map_err(|error| CacheError::invalid_input(error.to_string()))
}

/// A JSON value deserializer that rejects duplicate object keys recursively.
struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(UniqueValueVisitor)
    }
}

struct UniqueValueVisitor;

impl<'de> Visitor<'de> for UniqueValueVisitor {
    type Value = UniqueValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value without duplicate object keys")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueValue(Value::Null))
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(UniqueValue(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(UniqueValue(Value::Number(value.into())))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(UniqueValue(Value::Number(value.into())))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        serde_json::Number::from_f64(value)
            .map(|number| UniqueValue(Value::Number(number)))
            .ok_or_else(|| de::Error::custom("non-finite number is not valid JSON"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        self.visit_string(value.to_owned())
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(UniqueValue(Value::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(UniqueValue(Value::Null))
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        UniqueValue::deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(item) = seq.next_element::<UniqueValue>()? {
            values.push(item.0);
        }
        Ok(UniqueValue(Value::Array(values)))
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: MapAccess<'de>,
    {
        let mut object = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate object key '{key}'")));
            }
            let value = map.next_value::<UniqueValue>()?;
            object.insert(key, value.0);
        }
        Ok(UniqueValue(Value::Object(object)))
    }
}

/// The result of resolving a [`KeySpec`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ResolvedKey {
    /// The resolved key: `"k:" + raw key` or `"j:" + 64 hex digits`.
    pub resolved_key: String,
    /// `hex(SHA-256("agentcache.resolved.v1\0" + resolved_key))`.
    pub key_hash: String,
}

impl ResolvedKey {
    /// Computes the storage identifier for `namespace`.
    ///
    /// Returns [`CacheError::InvalidInput`] when `namespace` is invalid.
    pub fn disk_id(&self, namespace: &str) -> Result<String, CacheError> {
        validate_namespace(namespace)?;
        Ok(compute_disk_id(namespace, &self.resolved_key))
    }
}

/// Computes `disk_id = hex(SHA-256("agentcache.storage.v1\0" + namespace + "\0" + resolved_key))`.
///
/// This function does not validate `namespace`; callers that accept untrusted
/// input must validate it with [`validate_namespace`] first.
pub fn compute_disk_id(namespace: &str, resolved_key: &str) -> String {
    hex::encode(domain_digest(
        STORAGE_ID_DOMAIN,
        &[namespace.as_bytes(), resolved_key.as_bytes()],
    ))
}

/// Computes `key_hash = hex(SHA-256("agentcache.resolved.v1\0" + resolved_key))`.
pub fn compute_key_hash(resolved_key: &str) -> String {
    hex::encode(domain_digest(
        RESOLVED_KEY_DOMAIN,
        &[resolved_key.as_bytes()],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn digest_hex(domain: &str, parts: &[&str]) -> String {
        let mut input = Vec::new();
        input.extend_from_slice(domain.as_bytes());
        for part in parts {
            input.push(0);
            input.extend_from_slice(part.as_bytes());
        }
        sha256_hex(&input)
    }

    #[test]
    fn raw_key_resolves_with_documented_domains() {
        let spec = KeySpec::raw("hello");
        let resolved = spec.resolve().unwrap();
        assert_eq!(resolved.resolved_key, "k:hello");
        assert_eq!(
            resolved.key_hash,
            digest_hex("agentcache.resolved.v1", &["k:hello"])
        );
        let disk_id = resolved.disk_id("tenant:acme").unwrap();
        assert_eq!(
            disk_id,
            digest_hex("agentcache.storage.v1", &["tenant:acme", "k:hello"],)
        );
        assert_eq!(disk_id, compute_disk_id("tenant:acme", "k:hello"));
        assert_eq!(resolved.key_hash, compute_key_hash("k:hello"));
    }

    #[test]
    fn canonical_key_resolves_with_documented_domains() {
        let spec = KeySpec::canonical("prompt:v1", json!({"z": 1, "a": [true, null]}));
        let jcs = spec.jcs().unwrap().unwrap();
        assert_eq!(jcs, r#"{"a":[true,null],"z":1}"#);
        let resolved = spec.resolve().unwrap();
        let expected_digest = digest_hex(
            "agentcache.key.v1",
            &["prompt:v1", r#"{"a":[true,null],"z":1}"#],
        );
        assert_eq!(resolved.resolved_key, format!("j:{expected_digest}"));
        assert_eq!(resolved.resolved_key.len(), 66);
        assert_eq!(
            resolved.key_hash,
            digest_hex("agentcache.resolved.v1", &[&resolved.resolved_key])
        );
        let disk_id = resolved.disk_id("ns1").unwrap();
        assert_eq!(
            disk_id,
            digest_hex("agentcache.storage.v1", &["ns1", &resolved.resolved_key])
        );
    }

    #[test]
    fn key_order_does_not_change_canonical_resolution() {
        let first: Value = serde_json::from_str(r#"{"b": 2, "a": {"y": 1, "x": 2}}"#).unwrap();
        let second: Value = serde_json::from_str(r#"{"a": {"x": 2, "y": 1}, "b": 2}"#).unwrap();
        let r1 = KeySpec::canonical("s", first).resolve().unwrap();
        let r2 = KeySpec::canonical("s", second).resolve().unwrap();
        assert_eq!(r1, r2);
        assert_eq!(
            KeySpec::canonical("s", json!({"a": {"x": 2, "y": 1}, "b": 2}))
                .jcs()
                .unwrap()
                .unwrap(),
            r#"{"a":{"x":2,"y":1},"b":2}"#
        );
    }

    #[test]
    fn different_schema_or_components_change_resolution() {
        let base = KeySpec::canonical("schema-a", json!({"q": "x"}))
            .resolve()
            .unwrap();
        let other_schema = KeySpec::canonical("schema-b", json!({"q": "x"}))
            .resolve()
            .unwrap();
        let other_components = KeySpec::canonical("schema-a", json!({"q": "y"}))
            .resolve()
            .unwrap();
        assert_ne!(base.resolved_key, other_schema.resolved_key);
        assert_ne!(base.resolved_key, other_components.resolved_key);

        // Schema/component boundaries are unambiguous because the separator is encoded by domain hashing.
        let a = KeySpec::canonical("ab", json!("c")).resolve().unwrap();
        let b = KeySpec::canonical("a", json!("bc")).resolve().unwrap();
        assert_ne!(a.resolved_key, b.resolved_key);
        assert_eq!(
            KeySpec::canonical("ab", json!("c")).jcs().unwrap().unwrap(),
            "\"c\""
        );
    }

    #[test]
    fn raw_and_canonical_keys_never_collide() {
        // A raw key whose text looks like a canonical resolved key still resolves under "k:".
        let canonical = KeySpec::canonical("s", json!({"a": 1})).resolve().unwrap();
        let spoof = KeySpec::raw(canonical.resolved_key.clone())
            .resolve()
            .unwrap();
        assert_eq!(spoof.resolved_key, format!("k:{}", canonical.resolved_key));
        assert_ne!(spoof.resolved_key, canonical.resolved_key);
        assert_ne!(
            compute_disk_id("ns", &spoof.resolved_key),
            compute_disk_id("ns", &canonical.resolved_key)
        );
    }

    #[test]
    fn resolved_values_separate_namespaces_and_keys() {
        let key_a = KeySpec::raw("a").resolve().unwrap();
        let key_b = KeySpec::raw("b").resolve().unwrap();
        assert_ne!(key_a.disk_id("ns").unwrap(), key_b.disk_id("ns").unwrap());
        assert_ne!(key_a.disk_id("ns1").unwrap(), key_a.disk_id("ns2").unwrap());
        assert_eq!(key_a.disk_id("ns1").unwrap().len(), 64);
        assert!(key_a.disk_id("bad ns").is_err());
    }

    #[test]
    fn raw_keys_allow_any_utf8_up_to_the_byte_bound() {
        assert!(KeySpec::raw("").validate().is_err());
        assert!(KeySpec::raw("a\0b\n\u{1f600}").validate().is_ok());
        let max = "k".repeat(1024);
        assert!(KeySpec::raw(max.clone()).validate().is_ok());
        assert_eq!(
            KeySpec::raw(max.clone()).resolve().unwrap().resolved_key,
            format!("k:{max}")
        );
        assert!(KeySpec::raw("k".repeat(1025)).validate().is_err());

        // The bound is measured in UTF-8 bytes, not characters.
        let two_byte_512 = "\u{e9}".repeat(512);
        assert_eq!(two_byte_512.len(), 1024);
        assert!(KeySpec::raw(two_byte_512).validate().is_ok());
        let two_byte_513 = "\u{e9}".repeat(513);
        assert!(KeySpec::raw(two_byte_513).validate().is_err());
    }

    #[test]
    fn schema_validation_enforces_identifier_bounds() {
        for schema in ["a", "A", "0", "a.b_c:d/e-f", &"s".repeat(128)] {
            assert!(
                KeySpec::canonical(schema, Value::Null).validate().is_ok(),
                "schema {schema:?}"
            );
        }
        for schema in [
            "",
            "has space",
            "star*",
            "caf\u{e9}",
            "newline\n",
            &"s".repeat(129),
        ] {
            assert!(
                KeySpec::canonical(schema, Value::Null).validate().is_err(),
                "schema {schema:?}"
            );
        }
    }

    #[test]
    fn components_accept_every_json_type() {
        let values = [
            Value::Null,
            json!(true),
            json!(false),
            json!(0),
            json!(-12.5),
            json!("text"),
            json!([1, "two", {"three": 3}]),
            json!({"nested": {"b": 2, "a": 1}}),
        ];
        for value in values {
            let spec = KeySpec::canonical("s", value.clone());
            let jcs = spec.jcs().unwrap().unwrap();
            assert_eq!(jcs, serde_jcs::to_string(&value).unwrap());
            assert!(spec.resolve().is_ok());
        }
    }

    #[test]
    fn canonical_components_bound_is_64_kib_after_jcs() {
        // JCS of a string adds two quote bytes.
        let fits = "x".repeat(MAX_CANONICAL_COMPONENTS_BYTES - 2);
        let spec = KeySpec::canonical("s", Value::String(fits));
        assert_eq!(
            spec.jcs().unwrap().unwrap().len(),
            MAX_CANONICAL_COMPONENTS_BYTES
        );
        assert!(spec.resolve().is_ok());

        let too_big = "x".repeat(MAX_CANONICAL_COMPONENTS_BYTES - 1);
        let spec = KeySpec::canonical("s", Value::String(too_big));
        let err = spec.resolve().unwrap_err();
        assert_eq!(err.code(), "too_large");
        assert_eq!(spec.validate().unwrap_err().code(), "too_large");
    }

    #[test]
    fn rfc8785_section_3_2_vector() {
        // Input from RFC 8785 Section 3.2.2, canonical output from Sections 3.2.2-3.2.4.
        let input: Value = serde_json::from_str(
            r#"{
                "numbers": [333333333.33333329, 1E30, 4.50, 2e-3, 0.000000000000000000000000001],
                "string": "\u20ac$\u000F\u000aA'\u0042\u0022\u005c\\\"\/",
                "literals": [null, true, false]
            }"#,
        )
        .unwrap();
        let spec = KeySpec::canonical("rfc8785", input);
        let expected = concat!(
            r#"{"literals":[null,true,false],"numbers":[333333333.3333333,1e+30,4.5,0.002,1e-27],"#,
            r#""string":"€$\u000f\nA'B\"\\\\\"/"}"#
        );
        assert_eq!(spec.jcs().unwrap().unwrap(), expected);

        // The resolved key must be the digest of the exact canonical bytes.
        let resolved = spec.resolve().unwrap();
        let expected_digest = digest_hex("agentcache.key.v1", &["rfc8785", expected]);
        assert_eq!(resolved.resolved_key, format!("j:{expected_digest}"));
    }

    #[test]
    fn rfc8785_section_3_2_3_sorting_vector() {
        // Input and expected property order from RFC 8785 Section 3.2.3.
        let input: Value = serde_json::from_str(
            r#"{
                "\u20ac": "Euro Sign",
                "\r": "Carriage Return",
                "\ufb33": "Hebrew Letter Dalet With Dagesh",
                "1": "One",
                "\ud83d\ude00": "Emoji: Grinning Face",
                "\u0080": "Control",
                "\u00f6": "Latin Small Letter O With Diaeresis"
            }"#,
        )
        .unwrap();
        let expected = concat!(
            r#"{"\r":"Carriage Return","1":"One",""#,
            "\u{0080}",
            r#"":"Control",""#,
            "\u{00f6}",
            r#"":"Latin Small Letter O With Diaeresis",""#,
            "\u{20ac}",
            r#"":"Euro Sign",""#,
            "\u{1f600}",
            r#"":"Emoji: Grinning Face",""#,
            "\u{fb33}",
            r#"":"Hebrew Letter Dalet With Dagesh"}"#,
        );
        let spec = KeySpec::canonical("rfc8785", input);
        assert_eq!(spec.jcs().unwrap().unwrap(), expected);
    }

    #[test]
    fn object_keys_sort_by_utf16_code_units_not_code_points() {
        // U+10000 is D800 DC00 and U+1F600 is D83D DE00 in UTF-16, so both sort
        // before U+E000 (E000) and U+FFFD (FFFD), unlike UTF-8/code-point order.
        let input: Value = serde_json::from_str(
            "{\"\u{e000}\":4,\"\u{fffd}\":5,\"\u{10000}\":2,\"\u{1f600}\":3,\"a\":1}",
        )
        .unwrap();
        let expected = "{\"a\":1,\"\u{10000}\":2,\"\u{1f600}\":3,\"\u{e000}\":4,\"\u{fffd}\":5}";
        let spec = KeySpec::canonical("utf16", input);
        assert_eq!(spec.jcs().unwrap().unwrap(), expected);
    }

    #[test]
    fn nested_objects_are_sorted_recursively_but_arrays_keep_order() {
        let input: Value =
            serde_json::from_str(r#"{"b": [{"y": 1, "x": 2}, {"d": 4, "c": 3}], "a": {"z": 0}}"#)
                .unwrap();
        let spec = KeySpec::canonical("nested", input);
        assert_eq!(
            spec.jcs().unwrap().unwrap(),
            r#"{"a":{"z":0},"b":[{"x":2,"y":1},{"c":3,"d":4}]}"#
        );
    }

    #[test]
    fn rfc8785_appendix_b_number_vectors() {
        // (IEEE-754 bits or sample literal, expected ECMAScript serialization)
        let samples: &[(f64, &str)] = &[
            (0.0, "0"),
            (-0.0, "0"),
            (f64::from_bits(0x0000_0000_0000_0001), "5e-324"),
            (f64::from_bits(0x8000_0000_0000_0001), "-5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (f64::MIN, "-1.7976931348623157e+308"),
            (9_007_199_254_740_992.0, "9007199254740992"),
            (-9_007_199_254_740_992.0, "-9007199254740992"),
            (295_147_905_179_352_830_000.0, "295147905179352830000"),
            (
                f64::from_bits(0x44b5_2d02_c7e1_4af5),
                "9.999999999999997e+22",
            ),
            (f64::from_bits(0x44b5_2d02_c7e1_4af6), "1e+23"),
            (
                f64::from_bits(0x44b5_2d02_c7e1_4af7),
                "1.0000000000000001e+23",
            ),
            (
                f64::from_bits(0x444b_1ae4_d6e2_ef4e),
                "999999999999999700000",
            ),
            (
                f64::from_bits(0x444b_1ae4_d6e2_ef4f),
                "999999999999999900000",
            ),
            (f64::from_bits(0x444b_1ae4_d6e2_ef50), "1e+21"),
            (
                f64::from_bits(0x3eb0_c6f7_a0b5_ed8c),
                "9.999999999999997e-7",
            ),
            (f64::from_bits(0x3eb0_c6f7_a0b5_ed8d), "0.000001"),
            (f64::from_bits(0x41b3_de43_5555_5553), "333333333.3333332"),
            (f64::from_bits(0x41b3_de43_5555_5554), "333333333.33333325"),
            (f64::from_bits(0x41b3_de43_5555_5555), "333333333.3333333"),
            (f64::from_bits(0x41b3_de43_5555_5556), "333333333.3333334"),
            (f64::from_bits(0x41b3_de43_5555_5557), "333333333.33333343"),
            (
                f64::from_bits(0xbecb_f647_612f_3696),
                "-0.0000033333333333333333",
            ),
            (f64::from_bits(0x4314_3ff3_c1cb_0959), "1424953923781206.2"),
        ];
        for (value, expected) in samples {
            let number = serde_json::Number::from_f64(*value).expect("finite sample");
            let spec = KeySpec::canonical("numbers", Value::Number(number));
            assert_eq!(
                spec.jcs().unwrap().unwrap(),
                *expected,
                "value bits {:#x}",
                value.to_bits()
            );
        }

        // Integer inputs inside the safe range and -0.0 parsed from JSON text.
        for (input, expected) in [
            ("0", "0"),
            ("-0", "0"),
            ("-0.0", "0"),
            ("1.0", "1"),
            ("4.50", "4.5"),
            ("1E30", "1e+30"),
            ("0.002", "0.002"),
            ("1e-27", "1e-27"),
            ("9007199254740991", "9007199254740991"),
            ("-1", "-1"),
        ] {
            let value: Value = serde_json::from_str(input).unwrap();
            let spec = KeySpec::canonical("numbers", value);
            assert_eq!(spec.jcs().unwrap().unwrap(), expected, "input {input}");
        }
    }

    #[test]
    fn key_spec_serializes_and_deserializes_wire_shapes() {
        let raw = KeySpec::raw("abc");
        assert_eq!(serde_json::to_value(&raw).unwrap(), json!({"key": "abc"}));
        assert_eq!(
            serde_json::from_str::<KeySpec>(r#"{"key":"abc"}"#).unwrap(),
            raw
        );

        let canonical = KeySpec::canonical("schema", json!({"b": 1, "a": [2]}));
        assert_eq!(
            serde_json::to_value(&canonical).unwrap(),
            json!({"schema": "schema", "components": {"b": 1, "a": [2]}})
        );
        assert_eq!(
            serde_json::from_str::<KeySpec>(r#"{"schema":"schema","components":{"a":[2],"b":1}}"#)
                .unwrap(),
            canonical
        );

        // Extra sibling fields are ignored for #[serde(flatten)] compatibility.
        let from_flat =
            serde_json::from_str::<KeySpec>(r#"{"namespace":"ns","key":"abc","allow_stale":true}"#)
                .unwrap();
        assert_eq!(from_flat, raw);
    }

    #[test]
    fn key_spec_deserialization_rejects_both_neither_and_invalid() {
        for input in [
            r#"{}"#,
            r#"{"namespace":"ns"}"#,
            r#"{"schema":"s"}"#,
            r#"{"components":1}"#,
            r#"{"key":"a","schema":"s","components":1}"#,
            r#"{"key":"a","components":1}"#,
            r#"{"key":"a","schema":"s"}"#,
            r#"{"key":123}"#,
            r#"{"key":null}"#,
            r#"{"key":""}"#,
            r#"{"key":"a","schema":null,"components":null}"#,
            r#"{"schema":123,"components":1}"#,
            r#"{"schema":"s","components":null}"#,
            r#""just a string""#,
            r#"["key"]"#,
            r#"null"#,
        ] {
            let parsed = serde_json::from_str::<KeySpec>(input);
            if input == r#"{"schema":"s","components":null}"# {
                assert!(parsed.is_ok(), "null components are valid JSON");
            } else {
                assert!(parsed.is_err(), "input should be rejected: {input}");
            }
        }
        // Shape and string bounds are enforced during deserialization.
        assert!(serde_json::from_str::<KeySpec>(r#"{"key":""}"#).is_err());
        assert!(
            serde_json::from_str::<KeySpec>(r#"{"schema":"bad schema","components":1}"#).is_err()
        );
        assert!(serde_json::from_str::<KeySpec>(r#"{"key":"ok","schema":123}"#).is_err());
        assert!(serde_json::from_str::<KeySpec>(&format!(
            r#"{{"key":"{}"}}"#,
            "k".repeat(MAX_RAW_KEY_BYTES + 1)
        ))
        .is_err());
        assert!(serde_json::from_str::<KeySpec>(&format!(
            r#"{{"schema":"{}","components":1}}"#,
            "s".repeat(MAX_SCHEMA_BYTES + 1)
        ))
        .is_err());

        // JCS size is not checked during serde deserialization so that
        // validate()/resolve() can return the typed TooLarge error (HTTP 413).
        let too_big = format!(
            r#"{{"schema":"s","components":"{}"}}"#,
            "x".repeat(MAX_CANONICAL_COMPONENTS_BYTES)
        );
        let spec = serde_json::from_str::<KeySpec>(&too_big).unwrap();
        assert_eq!(spec.validate().unwrap_err().code(), "too_large");
        assert_eq!(spec.resolve().unwrap_err().code(), "too_large");

        // GetRequest deserialization also succeeds and core validation rejects.
        let get_body = format!(
            r#"{{"namespace":"ns","key":{{"schema":"s","components":"{}"}}}}"#,
            "x".repeat(MAX_CANONICAL_COMPONENTS_BYTES)
        );
        let get: crate::requests::GetRequest = serde_json::from_str(&get_body).unwrap();
        assert_eq!(
            get.key.resolve().unwrap_err().code(),
            "too_large",
            "core prepare path returns TooLarge"
        );
    }

    #[test]
    fn key_spec_rejects_duplicate_component_keys_at_any_depth() {
        for bad in [
            r#"{"schema":"s","components":{"a":1,"a":2}}"#,
            r#"{"schema":"s","components":{"outer":{"a":1,"a":2}}}"#,
            r#"{"schema":"s","components":[{"x":1,"x":"second"}]}"#,
            r#"{"schema":"s","components":{"a":1,"\u0061":2}}"#,
            r#"{"schema":"s","components":{"outer":[{"deep":{"k":1,"k":2}}]}}"#,
        ] {
            let err = serde_json::from_str::<KeySpec>(bad).expect_err(bad);
            assert!(err.to_string().contains("duplicate"), "{bad}: {err}");
        }

        // Duplicate keys inside a KeySpec nested in a request are rejected too.
        let bad_get = r#"{"namespace":"ns","key":{"schema":"s","components":{"a":1,"a":2}}}"#;
        assert!(serde_json::from_str::<crate::requests::GetRequest>(bad_get).is_err());

        // Distinct keys that merely look similar remain valid.
        let ok =
            serde_json::from_str::<KeySpec>(r#"{"schema":"s","components":{"a":1,"b":{"a":2}}}"#)
                .unwrap();
        assert!(ok.resolve().is_ok());
    }

    #[test]
    fn key_spec_works_with_serde_flatten_in_wire_requests() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct WireRequest {
            namespace: String,
            #[serde(flatten)]
            key: KeySpec,
            #[serde(default)]
            allow_stale: bool,
        }

        let raw_request: WireRequest = serde_json::from_str(
            r#"{"namespace":"tenant:acme","key":"greeting","allow_stale":true}"#,
        )
        .unwrap();
        assert_eq!(raw_request.namespace, "tenant:acme");
        assert_eq!(raw_request.key, KeySpec::raw("greeting"));
        assert!(raw_request.allow_stale);

        let canonical_request: WireRequest = serde_json::from_str(
            r#"{"namespace":"tenant:acme","schema":"prompt:v1","components":{"q":"hi"},"allow_stale":false}"#,
        )
        .unwrap();
        assert_eq!(
            canonical_request.key,
            KeySpec::canonical("prompt:v1", json!({"q": "hi"}))
        );
        assert!(!canonical_request.allow_stale);

        for bad in [
            r#"{"namespace":"ns","allow_stale":true}"#,
            r#"{"namespace":"ns","key":"a","schema":"s","components":1}"#,
            r#"{"namespace":"ns","schema":"s"}"#,
            r#"{"namespace":"ns","components":{}}"#,
            r#"{"namespace":"ns","key":""}"#,
            r#"{"namespace":"ns","key":123}"#,
        ] {
            assert!(
                serde_json::from_str::<WireRequest>(bad).is_err(),
                "input should be rejected: {bad}"
            );
        }
    }

    #[test]
    fn key_spec_display_is_concise() {
        assert_eq!(KeySpec::raw("abc").to_string(), "raw key \"abc\"");
        assert_eq!(
            KeySpec::canonical("s", Value::Null).to_string(),
            "canonical key schema \"s\""
        );
        assert_eq!(KeySpec::raw("a").as_raw(), Some("a"));
        assert_eq!(KeySpec::raw("a").schema(), None);
        assert_eq!(KeySpec::canonical("s", Value::Null).schema(), Some("s"));
        assert_eq!(
            KeySpec::canonical("s", Value::Null)
                .jcs()
                .unwrap()
                .as_deref(),
            Some("null")
        );
        assert_eq!(KeySpec::raw("a").jcs().unwrap(), None);
    }
}
