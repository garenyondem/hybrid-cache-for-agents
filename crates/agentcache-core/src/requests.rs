//! Request and result types for [`HybridCache`](crate::HybridCache) operations.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::key::KeySpec;
use crate::model::{Entry, EntryMeta, Provenance, DEFAULT_CONTENT_TYPE};
use crate::policy::Persistence;

/// Outcome state of a cache lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GetState {
    /// The entry is fresh and is being served.
    Fresh,
    /// The entry is in its stale window and was served because `allow_stale`
    /// was true.
    Stale,
    /// No serveable entry exists.
    Miss,
}

/// Request for [`HybridCache::get`](crate::HybridCache::get).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetRequest {
    /// Namespace to read from.
    pub namespace: String,
    /// Key specification identifying the entry.
    pub key: KeySpec,
    /// When true, entries inside their stale window are returned instead of
    /// treated as misses. Defaults to false.
    #[serde(default)]
    pub allow_stale: bool,
}

impl GetRequest {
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
}

/// Result of [`HybridCache::get`](crate::HybridCache::get) and
/// [`HybridCache::get_or_load`](crate::HybridCache::get_or_load).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetResult {
    /// Fresh, stale, or miss.
    pub state: GetState,
    /// The entry for fresh and stale results; `None` for a miss.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<Entry>,
}

impl GetResult {
    /// Creates a miss result.
    pub fn miss() -> Self {
        Self {
            state: GetState::Miss,
            entry: None,
        }
    }

    /// Creates a hit result. `state` must be [`GetState::Fresh`] or
    /// [`GetState::Stale`]; a miss state is normalised to a miss result.
    pub fn hit(state: GetState, entry: Entry) -> Self {
        match state {
            GetState::Fresh | GetState::Stale => Self {
                state,
                entry: Some(entry),
            },
            GetState::Miss => Self::miss(),
        }
    }

    /// Returns true for fresh and stale results.
    pub fn is_hit(&self) -> bool {
        self.state != GetState::Miss
    }
}

impl Default for GetResult {
    fn default() -> Self {
        Self::miss()
    }
}

/// Request for [`HybridCache::set`](crate::HybridCache::set).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SetRequest {
    /// Namespace to write to.
    pub namespace: String,
    /// Key specification identifying the entry.
    pub key: KeySpec,
    /// Plaintext value bytes.
    pub value: Vec<u8>,
    /// Media type of the value. Defaults to `application/octet-stream`.
    #[serde(default = "default_content_type")]
    pub content_type: String,
    /// Time-to-live in milliseconds; must be `1..=limits.max_ttl_ms`.
    pub ttl_ms: u64,
    /// Stale window length in milliseconds after freshness ends; defaults to 0
    /// and must be `<= limits.max_stale_ms`.
    #[serde(default)]
    pub stale_ms: u64,
    /// Tags attached to the entry.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Data subjects attached to the entry.
    #[serde(default)]
    pub subjects: Vec<String>,
    /// Provenance and trust metadata.
    #[serde(default)]
    pub provenance: Provenance,
    /// Requested persistence mode.
    #[serde(default)]
    pub persistence: Persistence,
}

fn default_content_type() -> String {
    DEFAULT_CONTENT_TYPE.to_string()
}

impl SetRequest {
    /// Creates a set request with default content type, zero stale window, no
    /// tags or subjects, default provenance, and [`Persistence::Auto`].
    pub fn new(
        namespace: impl Into<String>,
        key: KeySpec,
        value: impl Into<Vec<u8>>,
        ttl_ms: u64,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            key,
            value: value.into(),
            content_type: default_content_type(),
            ttl_ms,
            stale_ms: 0,
            tags: Vec::new(),
            subjects: Vec::new(),
            provenance: Provenance::default(),
            persistence: Persistence::Auto,
        }
    }
}

/// Result of [`HybridCache::set`](crate::HybridCache::set).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetResult {
    /// Always true for a successful set.
    pub stored: bool,
    /// True when the entry was written to disk.
    pub persisted: bool,
    /// Metadata of the stored entry.
    pub entry: EntryMeta,
}

/// Request for [`HybridCache::delete`](crate::HybridCache::delete).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeleteRequest {
    /// Namespace to delete from.
    pub namespace: String,
    /// Key specification identifying the entry.
    pub key: KeySpec,
    /// When present, the entry is deleted only if the current entry has this
    /// exact version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<String>,
}

impl DeleteRequest {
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
}

/// Result of [`HybridCache::delete`](crate::HybridCache::delete).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteResult {
    /// True when an entry was deleted.
    pub deleted: bool,
}

/// Request for [`HybridCache::invalidate_tags`](crate::HybridCache::invalidate_tags).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidateRequest {
    /// Namespace that owns the tags.
    pub namespace: String,
    /// Tags to invalidate.
    pub tags: Vec<String>,
}

impl InvalidateRequest {
    /// Creates an invalidation request.
    pub fn new(namespace: impl Into<String>, tags: Vec<String>) -> Self {
        Self {
            namespace: namespace.into(),
            tags,
        }
    }
}

/// Result of [`HybridCache::invalidate_tags`](crate::HybridCache::invalidate_tags).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvalidateResult {
    /// New generation value for each unique invalidated tag.
    pub generations: BTreeMap<String, u64>,
}

/// Result of [`HybridCache::erase_subjects`](crate::HybridCache::erase_subjects)
/// and [`HybridCache::erase_namespace`](crate::HybridCache::erase_namespace).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EraseResult {
    /// Number of entries removed from disk by the erase operation.
    pub erased_entries: u64,
}

/// Result of [`HybridCache::prune`](crate::HybridCache::prune).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PruneResult {
    /// Entries removed from L1 because they were expired or invalid.
    pub memory_removed: u64,
    /// Entries removed from disk by `prune_expired`.
    pub disk_removed: u64,
}

impl PruneResult {
    /// Returns `memory_removed + disk_removed`.
    pub fn total_removed(&self) -> u64 {
        self.memory_removed.saturating_add(self.disk_removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builders_apply_defaults() {
        let get = GetRequest::new("ns", KeySpec::raw("k"));
        assert!(!get.allow_stale);
        assert!(get.with_allow_stale(true).allow_stale);

        let set = SetRequest::new("ns", KeySpec::raw("k"), b"value".to_vec(), 1000);
        assert_eq!(set.content_type, "application/octet-stream");
        assert_eq!(set.stale_ms, 0);
        assert!(set.tags.is_empty());
        assert!(set.subjects.is_empty());
        assert_eq!(set.provenance, Provenance::default());
        assert_eq!(set.persistence, Persistence::Auto);

        let delete = DeleteRequest::new("ns", KeySpec::raw("k"));
        assert_eq!(delete.expected_version, None);
        assert_eq!(
            delete
                .with_expected_version("v")
                .expected_version
                .as_deref(),
            Some("v")
        );
        let invalidate = InvalidateRequest::new("ns", vec!["a".to_string()]);
        assert_eq!(invalidate.tags, vec!["a".to_string()]);
    }

    #[test]
    fn requests_and_results_round_trip_through_json() {
        let set = SetRequest::new(
            "ns",
            KeySpec::canonical("s", serde_json::json!({"a": 1})),
            b"x".to_vec(),
            10,
        );
        let json = serde_json::to_string(&set).unwrap();
        let parsed: SetRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, set);

        let get = GetRequest::new("ns", KeySpec::raw("k"));
        let parsed: GetRequest =
            serde_json::from_str(&serde_json::to_string(&get).unwrap()).unwrap();
        assert_eq!(parsed, get);

        let miss = GetResult::miss();
        assert!(!miss.is_hit());
        assert_eq!(serde_json::to_string(&miss).unwrap(), r#"{"state":"miss"}"#);
        assert_eq!(GetResult::default(), miss);
        assert!(
            serde_json::to_string(&GetResult::hit(GetState::Fresh, test_entry()))
                .unwrap()
                .contains("\"state\":\"fresh\"")
        );

        let result = InvalidateResult {
            generations: BTreeMap::from([("t".to_string(), 2)]),
        };
        let parsed: InvalidateResult =
            serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
        assert_eq!(parsed, result);
        assert_eq!(
            serde_json::to_string(&result).unwrap(),
            r#"{"generations":{"t":2}}"#
        );
        assert_eq!(
            serde_json::to_string(&EraseResult { erased_entries: 3 }).unwrap(),
            r#"{"erased_entries":3}"#
        );
        assert_eq!(
            serde_json::to_string(&DeleteResult { deleted: false }).unwrap(),
            r#"{"deleted":false}"#
        );
        let prune = PruneResult {
            memory_removed: 1,
            disk_removed: 2,
        };
        assert_eq!(prune.total_removed(), 3);
        let parsed: PruneResult =
            serde_json::from_str(&serde_json::to_string(&prune).unwrap()).unwrap();
        assert_eq!(parsed, prune);
    }

    fn test_entry() -> Entry {
        Entry {
            meta: EntryMeta {
                content_type: DEFAULT_CONTENT_TYPE.to_string(),
                size_bytes: 1,
                created_at_ms: 0,
                fresh_until_ms: 10,
                stale_until_ms: None,
                version: "0".repeat(32),
                checksum: crate::key::sha256_hex(b"x"),
                tags: Vec::new(),
                subjects: Vec::new(),
                provenance: Provenance::default(),
                persisted: false,
                namespace_generation: 0,
                tag_generations: BTreeMap::new(),
                subject_generations: BTreeMap::new(),
            },
            value: b"x".to_vec(),
        }
    }
}
