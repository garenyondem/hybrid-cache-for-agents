//! Statistics snapshots.

use serde::{Deserialize, Serialize};

/// Counters and gauges maintained by [`HybridCache`](crate::HybridCache).
///
/// All counters are cumulative since the cache was opened. The gauges
/// `l1_entries`, `l1_bytes`, and `l1_evictions` describe the L1 memory tier at
/// the time of the snapshot.
///
/// Invariants:
///
/// - `gets == fresh_hits + stale_hits + misses`.
/// - `sets == persisted_sets + memory_only_sets`.
/// - `l1_evictions` counts entries removed from L1 to enforce the byte budget,
///   whether they were removed because they were expired/invalid or because
///   they were least-recently-used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CoreStats {
    /// Number of cache lookups, including re-checks and retries inside
    /// `get_or_load`.
    pub gets: u64,
    /// Lookups answered with a fresh entry.
    pub fresh_hits: u64,
    /// Lookups answered with a stale entry because `allow_stale` was set.
    pub stale_hits: u64,
    /// Lookups that returned a miss (including disk read errors and expired or
    /// invalid entries).
    pub misses: u64,
    /// Lookups answered directly from L1 (fresh or stale).
    pub l1_hits: u64,
    /// Disk entries loaded successfully with matching identity metadata,
    /// regardless of whether they were fresh, stale, expired, or invalid.
    pub disk_loads: u64,
    /// Successful `set` operations.
    pub sets: u64,
    /// Successful `set` operations that persisted the entry to disk.
    pub persisted_sets: u64,
    /// Successful `set` operations that stored the entry in memory only.
    pub memory_only_sets: u64,
    /// Delete operations that removed an entry from disk or from L1.
    pub deletes: u64,
    /// Successful `invalidate_tags` calls.
    pub invalidates: u64,
    /// Unique tag generations incremented by `invalidate_tags`.
    pub tags_invalidated: u64,
    /// Successful `erase_subjects` calls.
    pub subject_erasures: u64,
    /// Unique subject generations incremented by `erase_subjects`.
    pub subjects_erased: u64,
    /// Successful `erase_namespace` calls.
    pub namespace_erasures: u64,
    /// Entries removed from disk by `erase_subjects` and `erase_namespace`.
    pub entries_erased: u64,
    /// Successful `prune` calls.
    pub prunes: u64,
    /// L1 entries removed by `prune`.
    pub l1_pruned: u64,
    /// L1 entries evicted to enforce the byte budget (expired/invalid first,
    /// then LRU).
    pub l1_evictions: u64,
    /// Number of entries currently held in L1.
    pub l1_entries: u64,
    /// Total plaintext value bytes currently held in L1.
    pub l1_bytes: u64,
    /// Failed disk operations, including disk snapshots in `stats`.
    pub disk_errors: u64,
    /// Number of loader invocations started by `get_or_load`.
    pub load_attempts: u64,
    /// Number of `get_or_load` calls that returned another flight's result
    /// directly without running their own loader.
    pub load_coalesced: u64,
    /// Number of loader invocations that failed because the loader returned an
    /// error, returned a mismatched `SetRequest`, or the resulting set failed.
    pub load_errors: u64,
}

/// Statistics for the disk tier, as returned by
/// [`DiskStore::stats`](crate::DiskStore::stats).
///
/// The disk tier sets `engine` to `"sqlite"` and fills `sqlite_version` with
/// the bundled SQLite version string. The default value carries `engine =
/// "sqlite"` with empty version and zero counters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiskStats {
    /// Storage engine name; `"sqlite"` for the bundled disk tier.
    pub engine: String,
    /// SQLite library version string.
    pub sqlite_version: String,
    /// Number of live entries stored on disk.
    pub entries: u64,
    /// Total bytes stored on disk (metadata plus payloads).
    pub bytes: u64,
    /// Number of blob files currently stored.
    pub blob_files: u64,
    /// Total size of blob files in bytes.
    pub blob_bytes: u64,
    /// Successful entry reads from disk.
    pub reads: u64,
    /// Successful entry or generation writes to disk.
    pub writes: u64,
    /// Successful entry deletions from disk.
    pub deletes: u64,
    /// Entries evicted to satisfy quotas or disk budget.
    pub evictions: u64,
    /// Corrupt entries detected and removed or quarantined.
    pub corruptions: u64,
    /// Corrupt entries whose quarantine record was actually written.
    pub quarantined: u64,
    /// Whether value bytes are encrypted at rest.
    pub encryption_enabled: bool,
}

impl Default for DiskStats {
    fn default() -> Self {
        Self {
            engine: "sqlite".to_string(),
            sqlite_version: String::new(),
            entries: 0,
            bytes: 0,
            blob_files: 0,
            blob_bytes: 0,
            reads: 0,
            writes: 0,
            deletes: 0,
            evictions: 0,
            corruptions: 0,
            quarantined: 0,
            encryption_enabled: false,
        }
    }
}

/// A point-in-time snapshot of core and disk statistics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatsSnapshot {
    /// Core cache counters and L1 gauges.
    pub core: CoreStats,
    /// Disk tier counters from [`DiskStore::stats`](crate::DiskStore::stats).
    pub disk: DiskStats,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_stats_default_identifies_sqlite_engine() {
        let stats = DiskStats::default();
        assert_eq!(stats.engine, "sqlite");
        assert_eq!(stats.sqlite_version, "");
        assert!(!stats.encryption_enabled);
        assert_eq!(stats.entries, 0);
        assert_eq!(stats.writes, 0);
    }

    #[test]
    fn stats_round_trip_through_json_with_defaults() {
        let core = CoreStats {
            gets: 3,
            misses: 1,
            load_coalesced: 2,
            ..CoreStats::default()
        };
        let snapshot = StatsSnapshot {
            core,
            disk: DiskStats::default(),
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let parsed: StatsSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, snapshot);

        // Missing fields fall back to defaults.
        let partial: CoreStats = serde_json::from_str(r#"{"gets":5}"#).unwrap();
        assert_eq!(partial.gets, 5);
        assert_eq!(partial.misses, 0);
        let partial_disk: DiskStats = serde_json::from_str(r#"{"entries":2}"#).unwrap();
        assert_eq!(partial_disk.entries, 2);
        assert_eq!(partial_disk.engine, "sqlite");
    }
}
