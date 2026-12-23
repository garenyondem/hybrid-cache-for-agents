//! Disk-tier contract implemented by `agentcache-disk`.

use serde::{Deserialize, Serialize};

pub use crate::error::CacheError;
use crate::model::Entry;
pub use crate::stats::DiskStats;

/// An entry as stored on disk, together with its indexing metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredEntry {
    /// Storage identifier: `hex(SHA-256("agentcache.storage.v1\0" + namespace + "\0" + resolved_key))`.
    pub disk_id: String,
    /// Namespace that owns the entry.
    pub namespace: String,
    /// `hex(SHA-256("agentcache.resolved.v1\0" + resolved_key))`.
    pub key_hash: String,
    /// Entry metadata and plaintext value.
    pub entry: Entry,
}

/// A persisted generation counter record.
///
/// `kind` is `"ns"`, `"tag"`, or `"subject"`. Records of kind `"ns"` always
/// use the name `"*"`. A missing record means generation 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationRecord {
    /// Namespace the generation belongs to.
    pub namespace: String,
    /// Generation kind: `"ns"`, `"tag"`, or `"subject"`.
    pub kind: String,
    /// Tag name, subject name, or `"*"` for namespace generations.
    pub name: String,
    /// Monotonically increasing generation value.
    pub value: u64,
}

/// Persistent storage contract for the L2 tier.
///
/// Disk errors are returned as [`CacheError::Storage`] for I/O or database
/// failures, or as [`CacheError::QuotaExceeded`] when a quota cannot fit an
/// entry. Corrupt entries are handled inside the disk store: quarantine or
/// remove the entry, increment `corruptions` (and `quarantined` where a copy
/// is kept), and return `Ok(None)` from [`DiskStore::load`].
///
/// Generation records are keyed by `(namespace, kind, name)`. Saving a record
/// replaces any previous value for that key. `delete_subjects` and
/// `delete_namespace` remove entries only; generation records must survive
/// those operations and restarts. Implementations that keep quarantine records
/// also purge matching records on `delete`, `delete_subjects`, and
/// `delete_namespace`, and retain at most 128 quarantine records at runtime.
pub trait DiskStore: Send + Sync {
    /// Loads an entry by namespace and storage identifier.
    ///
    /// Returns `Ok(None)` when the entry is missing or was found corrupt.
    fn load(&self, namespace: &str, disk_id: &str) -> Result<Option<StoredEntry>, CacheError>;

    /// Saves an entry, replacing any existing entry with the same
    /// `(namespace, disk_id)`.
    fn save(&self, stored: &StoredEntry) -> Result<(), CacheError>;

    /// Deletes an entry and any quarantine record for the same
    /// `(namespace, disk_id)`. Returns `true` when a live entry was removed.
    fn delete(&self, namespace: &str, disk_id: &str) -> Result<bool, CacheError>;

    /// Loads all persisted generation records.
    fn load_generations(&self) -> Result<Vec<GenerationRecord>, CacheError>;

    /// Persists one generation record, replacing any previous record for the
    /// same `(namespace, kind, name)`.
    fn save_generation(&self, record: &GenerationRecord) -> Result<(), CacheError>;

    /// Deletes all entries in `namespace` that carry at least one of
    /// `subjects`. Returns the number of entries removed.
    fn delete_subjects(&self, namespace: &str, subjects: &[String]) -> Result<u64, CacheError>;

    /// Deletes all entries in `namespace`. Returns the number of entries
    /// removed.
    fn delete_namespace(&self, namespace: &str) -> Result<u64, CacheError>;

    /// Removes entries whose freshness and stale windows have both elapsed at
    /// `now_ms` (`now_ms >= fresh_until_ms` and `stale_until_ms` is `None` or
    /// `now_ms >= stale_until_ms`), compared as exact `u64` timestamps.
    /// Returns the number of entries removed.
    fn prune_expired(&self, now_ms: u64) -> Result<u64, CacheError>;

    /// Flushes pending writes to stable storage.
    fn flush(&self) -> Result<(), CacheError>;

    /// Returns disk statistics.
    fn stats(&self) -> Result<DiskStats, CacheError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_record_round_trips_through_json() {
        let record = GenerationRecord {
            namespace: "tenant:acme".to_string(),
            kind: "tag".to_string(),
            name: "prompt:v1".to_string(),
            value: 7,
        };
        let json = serde_json::to_string(&record).unwrap();
        let parsed: GenerationRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, record);
    }
}
