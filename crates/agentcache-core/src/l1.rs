//! Sharded, byte-bounded L1 memory cache.
//!
//! Entries live in 16 independently locked shards. The global byte budget is
//! enforced with an atomic total: after an insertion exceeds the budget,
//! expired or generation-invalid entries are evicted first, then entries are
//! evicted in global least-recently-used order until the total fits.
//!
//! Each shard keeps two indexes next to its entry map:
//!
//! - `lru` maps the monotonically increasing access tick to the entry key, so
//!   the least-recently-used entry of a shard is the first item in the map.
//! - `expiries` maps `(expires_at_ms, key)` to the entry, where `expires_at_ms`
//!   is the end of the stale window (or of the fresh window when no stale
//!   window exists), so expired entries can be found without scanning.
//!
//! Generation-invalid entries are found by a full sweep that runs only when
//! the generation tracker's epoch has advanced since the last sweep.
//!
//! Byte accounting counts plaintext value bytes (`entry.value.len()`), not
//! metadata or allocator overhead. Setting `max_bytes` to zero disables the
//! cache completely.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use crate::generation::GenerationTracker;
use crate::model::{classify_entry, Entry, EntryMeta, EntryState};
use crate::sync::lock_unpoisoned;

/// Number of independently locked shards.
pub(crate) const NUM_SHARDS: usize = 16;

struct L1Record {
    namespace: String,
    entry: Entry,
    bytes: u64,
    last_access: u64,
    expires_at_ms: u64,
}

/// Returns the time from which the entry can no longer be served (neither
/// fresh nor stale).
fn expires_at_ms(meta: &EntryMeta) -> u64 {
    match meta.stale_until_ms {
        Some(stale_until_ms) => stale_until_ms.max(meta.fresh_until_ms),
        None => meta.fresh_until_ms,
    }
}

#[derive(Default)]
struct Shard {
    entries: HashMap<String, L1Record>,
    bytes: u64,
    lru: BTreeMap<u64, String>,
    expiries: BTreeSet<(u64, String)>,
}

impl Shard {
    /// Removes an entry and updates all shard-local indexes.
    fn remove_key(&mut self, key: &str) -> Option<L1Record> {
        let record = self.entries.remove(key)?;
        self.bytes = self.bytes.saturating_sub(record.bytes);
        self.lru.remove(&record.last_access);
        self.expiries
            .remove(&(record.expires_at_ms, key.to_string()));
        Some(record)
    }

    /// Inserts a new entry. The key must not be present.
    fn insert_new(&mut self, key: String, record: L1Record) {
        debug_assert!(!self.entries.contains_key(&key));
        self.lru.insert(record.last_access, key.clone());
        self.expiries.insert((record.expires_at_ms, key.clone()));
        self.bytes = self.bytes.saturating_add(record.bytes);
        self.entries.insert(key, record);
    }
}

/// Point-in-time L1 counters exposed through [`CoreStats`](crate::CoreStats).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct L1Stats {
    pub(crate) entries: u64,
    pub(crate) bytes: u64,
    pub(crate) evictions: u64,
}

/// Sharded byte-bounded L1 cache keyed by `disk_id`.
pub(crate) struct L1Cache {
    shards: Vec<Mutex<Shard>>,
    max_bytes: u64,
    next_tick: AtomicU64,
    evictions: AtomicU64,
    total_bytes: AtomicU64,
    /// Generation epoch observed by the last full invalid-entry sweep.
    /// `u64::MAX` means no sweep has run yet.
    validated_epoch: AtomicU64,
}

impl L1Cache {
    /// Creates an L1 cache with a global byte budget. A budget of zero
    /// disables the cache.
    pub(crate) fn new(max_bytes: u64) -> Self {
        let shards = (0..NUM_SHARDS)
            .map(|_| Mutex::new(Shard::default()))
            .collect();
        Self {
            shards,
            max_bytes,
            next_tick: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            validated_epoch: AtomicU64::new(u64::MAX),
        }
    }

    /// FNV-1a hash of the key, modulo the shard count.
    fn shard_index(&self, disk_id: &str) -> usize {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in disk_id.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        (hash as usize) % self.shards.len()
    }

    fn tick(&self) -> u64 {
        self.next_tick.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn total_bytes(&self) -> u64 {
        self.total_bytes.load(Ordering::SeqCst)
    }

    fn add_total(&self, bytes: u64) {
        if bytes > 0 {
            self.total_bytes.fetch_add(bytes, Ordering::SeqCst);
        }
    }

    fn sub_total(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let mut current = self.total_bytes.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(bytes);
            match self.total_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }

    /// Marks `disk_id` as the most recently used entry of its shard.
    fn touch(&self, shard: &mut Shard, disk_id: &str) -> Entry {
        let tick = self.tick();
        let old_tick = shard
            .entries
            .get(disk_id)
            .expect("caller verified the entry exists")
            .last_access;
        shard.lru.remove(&old_tick);
        shard.lru.insert(tick, disk_id.to_string());
        let record = shard
            .entries
            .get_mut(disk_id)
            .expect("caller verified the entry exists");
        record.last_access = tick;
        record.entry.clone()
    }

    /// Looks up an entry.
    ///
    /// Returns `Some((state, entry))` only for a fresh entry, or for a stale
    /// entry when `allow_stale` is true. A stale entry that is not allowed is
    /// kept in the cache. Expired and generation-invalid entries are removed
    /// and never returned.
    pub(crate) fn get(
        &self,
        disk_id: &str,
        allow_stale: bool,
        now_ms: u64,
        generations: &GenerationTracker,
    ) -> Option<(EntryState, Entry)> {
        if self.max_bytes == 0 {
            return None;
        }
        let index = self.shard_index(disk_id);
        let mut shard = lock_unpoisoned(&self.shards[index]);
        let state = {
            let record = shard.entries.get(disk_id)?;
            classify_entry(&record.entry, &record.namespace, now_ms, generations)
        };
        match state {
            EntryState::Fresh => Some((EntryState::Fresh, self.touch(&mut shard, disk_id))),
            EntryState::Stale => {
                if allow_stale {
                    Some((EntryState::Stale, self.touch(&mut shard, disk_id)))
                } else {
                    None
                }
            }
            EntryState::Expired | EntryState::Invalid => {
                if let Some(removed) = shard.remove_key(disk_id) {
                    self.sub_total(removed.bytes);
                }
                None
            }
        }
    }

    /// Inserts or replaces an entry when it is admitted by the byte budget.
    ///
    /// An entry is admitted when the cache is enabled and
    /// `entry.value.len() <= max_bytes`. When the entry is not admitted, any
    /// previous entry for the same key is removed so that an older version
    /// cannot be served after a newer write. Returns `true` when the entry was
    /// stored.
    pub(crate) fn put(
        &self,
        namespace: &str,
        disk_id: &str,
        entry: Entry,
        now_ms: u64,
        generations: &GenerationTracker,
    ) -> bool {
        if self.max_bytes == 0 {
            return false;
        }
        let bytes = entry.value.len() as u64;
        if bytes > self.max_bytes {
            self.remove(disk_id);
            return false;
        }

        let index = self.shard_index(disk_id);
        let tick = self.tick();
        let expires = expires_at_ms(&entry.meta);
        {
            let mut shard = lock_unpoisoned(&self.shards[index]);
            if let Some(old) = shard.remove_key(disk_id) {
                self.sub_total(old.bytes);
            }
            shard.insert_new(
                disk_id.to_string(),
                L1Record {
                    namespace: namespace.to_string(),
                    entry,
                    bytes,
                    last_access: tick,
                    expires_at_ms: expires,
                },
            );
            self.add_total(bytes);
        }

        if self.total_bytes() > self.max_bytes {
            self.evict_until_within(disk_id, now_ms, generations);
        }
        true
    }

    /// Removes an entry and returns it when present.
    pub(crate) fn remove(&self, disk_id: &str) -> Option<Entry> {
        let index = self.shard_index(disk_id);
        let mut shard = lock_unpoisoned(&self.shards[index]);
        let removed = shard.remove_key(disk_id)?;
        self.sub_total(removed.bytes);
        Some(removed.entry)
    }

    /// Returns the version of a current L1 entry without touching its LRU rank.
    ///
    /// An entry is current when it is generation-valid and inside its fresh or
    /// stale window (independent of `allow_stale`). Expired or generation-invalid
    /// entries are removed and return `None`.
    pub(crate) fn current_version(
        &self,
        disk_id: &str,
        now_ms: u64,
        generations: &GenerationTracker,
    ) -> Option<String> {
        if self.max_bytes == 0 {
            return None;
        }
        let index = self.shard_index(disk_id);
        let mut shard = lock_unpoisoned(&self.shards[index]);
        let version = {
            let record = shard.entries.get(disk_id)?;
            match classify_entry(&record.entry, &record.namespace, now_ms, generations) {
                EntryState::Fresh | EntryState::Stale => Some(record.entry.meta.version.clone()),
                EntryState::Expired | EntryState::Invalid => None,
            }
        };
        match version {
            Some(version) => Some(version),
            None => {
                if let Some(removed) = shard.remove_key(disk_id) {
                    self.sub_total(removed.bytes);
                }
                None
            }
        }
    }

    /// Removes every entry matching `predicate` and returns the count.
    pub(crate) fn purge_where<F>(&self, mut predicate: F) -> u64
    where
        F: FnMut(&str, &Entry) -> bool,
    {
        let mut removed_count = 0;
        for shard_mutex in &self.shards {
            let mut shard = lock_unpoisoned(shard_mutex);
            let keys: Vec<String> = shard
                .entries
                .iter()
                .filter(|(_, record)| predicate(&record.namespace, &record.entry))
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                if let Some(removed) = shard.remove_key(&key) {
                    self.sub_total(removed.bytes);
                    removed_count += 1;
                }
            }
        }
        removed_count
    }

    /// Removes every entry in `namespace`.
    pub(crate) fn purge_namespace(&self, namespace: &str) -> u64 {
        self.purge_where(|entry_namespace, _| entry_namespace == namespace)
    }

    /// Removes every entry in `namespace` whose generation snapshots are no
    /// longer current.
    pub(crate) fn purge_invalid(&self, namespace: &str, generations: &GenerationTracker) -> u64 {
        self.purge_where(|entry_namespace, entry| {
            entry_namespace == namespace && !generations.is_current(namespace, &entry.meta)
        })
    }

    /// Removes every expired or generation-invalid entry and returns the
    /// count. Fresh and stale entries are kept.
    pub(crate) fn prune(&self, now_ms: u64, generations: &GenerationTracker) -> u64 {
        self.purge_where(|namespace, entry| {
            matches!(
                classify_entry(entry, namespace, now_ms, generations),
                EntryState::Expired | EntryState::Invalid
            )
        })
    }

    /// Returns entries, bytes, and eviction counters.
    pub(crate) fn stats(&self) -> L1Stats {
        let mut entries = 0u64;
        let mut bytes = 0u64;
        for shard_mutex in &self.shards {
            let shard = lock_unpoisoned(shard_mutex);
            entries = entries.saturating_add(shard.entries.len() as u64);
            bytes = bytes.saturating_add(shard.bytes);
        }
        L1Stats {
            entries,
            bytes,
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }

    /// Evicts entries until the total fits the budget or only the protected
    /// entry (the entry that triggered eviction) remains.
    fn evict_until_within(&self, protected: &str, now_ms: u64, generations: &GenerationTracker) {
        if self.max_bytes == 0 || self.total_bytes() <= self.max_bytes {
            return;
        }

        // Phase 1a: entries whose freshness and stale windows have elapsed.
        for shard_mutex in &self.shards {
            if self.total_bytes() <= self.max_bytes {
                return;
            }
            let mut shard = lock_unpoisoned(shard_mutex);
            let expired: Vec<String> = shard
                .expiries
                .iter()
                .take_while(|(expires_at, _)| *expires_at <= now_ms)
                .filter(|(_, key)| key.as_str() != protected)
                .map(|(_, key)| key.clone())
                .collect();
            for key in expired {
                if let Some(removed) = shard.remove_key(&key) {
                    self.sub_total(removed.bytes);
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                    if self.total_bytes() <= self.max_bytes {
                        return;
                    }
                }
            }
        }

        // Phase 1b: generation-invalid entries. The epoch check makes this a
        // single full sweep per generation change instead of a scan per insert.
        self.evict_invalid(protected, generations);
        if self.total_bytes() <= self.max_bytes {
            return;
        }

        // Phase 2: global least-recently-used order, one victim per pass.
        while self.total_bytes() > self.max_bytes {
            let Some((index, key)) = self.find_lru_victim(Some(protected)) else {
                break;
            };
            let mut shard = lock_unpoisoned(&self.shards[index]);
            if let Some(removed) = shard.remove_key(&key) {
                self.sub_total(removed.bytes);
                self.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }

        // Last resort for concurrent inserts: evict the protected entry too
        // so the byte budget is never exceeded when this call returns.
        if self.total_bytes() > self.max_bytes {
            let index = self.shard_index(protected);
            let mut shard = lock_unpoisoned(&self.shards[index]);
            if let Some(removed) = shard.remove_key(protected) {
                self.sub_total(removed.bytes);
                self.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Removes generation-invalid entries when the generation epoch has
    /// advanced since the last sweep.
    fn evict_invalid(&self, protected: &str, generations: &GenerationTracker) {
        let epoch = generations.epoch();
        if self.validated_epoch.load(Ordering::SeqCst) == epoch {
            return;
        }
        for shard_mutex in &self.shards {
            let mut shard = lock_unpoisoned(shard_mutex);
            let keys: Vec<String> = shard
                .entries
                .iter()
                .filter(|(key, record)| {
                    key.as_str() != protected
                        && !generations.is_current(&record.namespace, &record.entry.meta)
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in keys {
                if let Some(removed) = shard.remove_key(&key) {
                    self.sub_total(removed.bytes);
                    self.evictions.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.validated_epoch.store(epoch, Ordering::SeqCst);
    }

    /// Finds the globally least-recently-used entry with non-zero byte size,
    /// excluding `protected`.
    fn find_lru_victim(&self, protected: Option<&str>) -> Option<(usize, String)> {
        let mut best: Option<(u64, usize, String)> = None;
        for (index, shard_mutex) in self.shards.iter().enumerate() {
            let shard = lock_unpoisoned(shard_mutex);
            for (tick, key) in &shard.lru {
                if protected.is_some_and(|skip| skip == key) {
                    continue;
                }
                match shard.entries.get(key) {
                    Some(record) if record.bytes > 0 => {
                        if best
                            .as_ref()
                            .is_none_or(|(best_tick, _, _)| *tick < *best_tick)
                        {
                            best = Some((*tick, index, key.clone()));
                        }
                        // Later entries in this shard are more recent.
                        break;
                    }
                    // Zero-byte entries cannot reduce the total; keep looking.
                    _ => continue,
                }
            }
        }
        best.map(|(_, index, key)| (index, key))
    }

    /// Verifies index and accounting invariants. Test-only.
    #[cfg(test)]
    fn assert_invariants(&self) {
        let mut total = 0u64;
        let mut all_entries = 0usize;
        for shard_mutex in &self.shards {
            let shard = lock_unpoisoned(shard_mutex);
            assert_eq!(shard.entries.len(), shard.lru.len(), "lru index size");
            assert_eq!(
                shard.entries.len(),
                shard.expiries.len(),
                "expiry index size"
            );
            let mut bytes = 0u64;
            for (key, record) in &shard.entries {
                bytes += record.bytes;
                assert_eq!(record.bytes, record.entry.value.len() as u64);
                assert_eq!(record.expires_at_ms, expires_at_ms(&record.entry.meta));
                assert_eq!(shard.lru.get(&record.last_access), Some(key));
                assert!(shard
                    .expiries
                    .contains(&(record.expires_at_ms, key.clone())));
            }
            for (tick, key) in &shard.lru {
                let record = shard.entries.get(key).expect("lru key must exist");
                assert_eq!(record.last_access, *tick);
            }
            assert_eq!(bytes, shard.bytes, "shard byte accounting");
            total += bytes;
            all_entries += shard.entries.len();
        }
        assert_eq!(total, self.total_bytes(), "global byte accounting");
        assert_eq!(all_entries as u64, self.stats().entries);
        assert!(
            total <= self.max_bytes,
            "budget exceeded: {total} > {}",
            self.max_bytes
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::disk::GenerationRecord;
    use crate::model::{EntryMeta, Provenance, DEFAULT_CONTENT_TYPE};
    use crate::policy::Limits;

    fn make_entry(
        value: &[u8],
        fresh_until: u64,
        stale_until: Option<u64>,
        tags: &[&str],
    ) -> Entry {
        let tag_generations = tags
            .iter()
            .map(|tag| ((*tag).to_string(), 0))
            .collect::<BTreeMap<_, _>>();
        Entry {
            meta: EntryMeta {
                content_type: DEFAULT_CONTENT_TYPE.to_string(),
                size_bytes: value.len() as u64,
                created_at_ms: 0,
                fresh_until_ms: fresh_until,
                stale_until_ms: stale_until,
                version: "a".repeat(32),
                checksum: crate::key::sha256_hex(value),
                tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
                subjects: Vec::new(),
                provenance: Provenance::default(),
                persisted: false,
                namespace_generation: 0,
                tag_generations,
                subject_generations: BTreeMap::new(),
            },
            value: value.to_vec(),
        }
    }

    fn tag_tracker(namespace: &str, tag: &str, value: u64) -> GenerationTracker {
        GenerationTracker::from_records(vec![GenerationRecord {
            namespace: namespace.to_string(),
            kind: "tag".to_string(),
            name: tag.to_string(),
            value,
        }])
        .unwrap()
    }

    #[test]
    fn disabled_cache_stores_nothing() {
        let cache = L1Cache::new(0);
        let tracker = GenerationTracker::default();
        assert!(!cache.put("ns", "id", make_entry(b"abc", 100, None, &[]), 0, &tracker));
        assert!(cache.get("id", false, 0, &tracker).is_none());
        assert!(cache.get("id", true, 0, &tracker).is_none());
        assert_eq!(cache.stats(), L1Stats::default());
        assert!(cache.current_version("id", 0, &tracker).is_none());
        assert!(cache.remove("id").is_none());
        cache.assert_invariants();
    }

    #[test]
    fn stores_and_returns_fresh_entries() {
        let cache = L1Cache::new(Limits::default().max_memory_bytes);
        let tracker = GenerationTracker::default();
        let entry = make_entry(b"hello", 100, None, &[]);
        assert!(cache.put("ns", "id", entry.clone(), 0, &tracker));

        let (state, got) = cache.get("id", false, 50, &tracker).unwrap();
        assert_eq!(state, EntryState::Fresh);
        assert_eq!(got, entry);
        assert_eq!(got.value, b"hello");

        let stats = cache.stats();
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.bytes, 5);
        assert_eq!(stats.evictions, 0);
        assert!(cache.current_version("id", 50, &tracker).is_some());
        cache.assert_invariants();
    }

    #[test]
    fn stale_entries_are_only_returned_when_allowed() {
        let cache = L1Cache::new(1024);
        let tracker = GenerationTracker::default();
        let entry = make_entry(b"value", 100, Some(150), &[]);
        assert!(cache.put("ns", "id", entry, 0, &tracker));

        // Stale, not allowed: miss, and the entry is kept.
        assert!(cache.get("id", false, 100, &tracker).is_none());
        assert!(cache.get("id", false, 149, &tracker).is_none());
        assert_eq!(cache.stats().entries, 1);

        // Stale, allowed: hit.
        let (state, got) = cache.get("id", true, 100, &tracker).unwrap();
        assert_eq!(state, EntryState::Stale);
        assert_eq!(got.value, b"value");
        assert_eq!(cache.stats().entries, 1);

        // Fresh still wins with allow_stale both ways.
        assert_eq!(
            cache.get("id", false, 99, &tracker).unwrap().0,
            EntryState::Fresh
        );
        assert_eq!(
            cache.get("id", true, 99, &tracker).unwrap().0,
            EntryState::Fresh
        );

        // At stale_until the entry is expired; lookup removes it.
        assert!(cache.get("id", true, 150, &tracker).is_none());
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().bytes, 0);
        cache.assert_invariants();
    }

    #[test]
    fn expired_entries_are_removed_on_read() {
        let cache = L1Cache::new(1024);
        let tracker = GenerationTracker::default();
        assert!(cache.put("ns", "id", make_entry(b"abc", 10, None, &[]), 0, &tracker));
        assert!(cache.get("id", false, 10, &tracker).is_none());
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().bytes, 0);
        cache.assert_invariants();
    }

    #[test]
    fn generation_invalid_entries_are_never_served_and_are_removed() {
        let cache = L1Cache::new(1024);
        let fresh_tracker = GenerationTracker::default();
        let entry = make_entry(b"abc", 1_000, Some(2_000), &["tag"]);
        assert!(cache.put("ns", "id", entry, 0, &fresh_tracker));

        let invalid_tracker = tag_tracker("ns", "tag", 1);
        assert!(cache.get("id", false, 0, &invalid_tracker).is_none());
        assert!(cache.get("id", true, 0, &invalid_tracker).is_none());
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().bytes, 0);

        // Invalidation in another namespace does not affect this entry.
        assert!(cache.put(
            "ns",
            "id",
            make_entry(b"abc", 1_000, None, &["tag"]),
            0,
            &fresh_tracker
        ));
        let other_ns = tag_tracker("other", "tag", 5);
        assert_eq!(
            cache.get("id", false, 0, &other_ns).unwrap().0,
            EntryState::Fresh
        );
        cache.assert_invariants();
    }

    #[test]
    fn oversized_entry_is_not_admitted_and_removes_previous_value() {
        let cache = L1Cache::new(10);
        let tracker = GenerationTracker::default();
        assert!(cache.put(
            "ns",
            "id",
            make_entry(b"12345", 100, None, &[]),
            0,
            &tracker
        ));
        assert_eq!(cache.stats().entries, 1);

        // 11 bytes > 10-byte budget: rejected, and the old entry is gone.
        assert!(!cache.put(
            "ns",
            "id",
            make_entry(b"12345678901", 100, None, &[]),
            0,
            &tracker
        ));
        assert!(cache.get("id", false, 0, &tracker).is_none());
        assert_eq!(cache.stats(), L1Stats::default());

        // Exactly the budget fits.
        assert!(cache.put(
            "ns",
            "exact",
            make_entry(b"0123456789", 100, None, &[]),
            0,
            &tracker
        ));
        assert_eq!(
            cache.get("exact", false, 0, &tracker).unwrap().1.value,
            b"0123456789"
        );
        assert_eq!(cache.stats().bytes, 10);
        cache.assert_invariants();
    }

    #[test]
    fn replacement_updates_byte_accounting() {
        let cache = L1Cache::new(100);
        let tracker = GenerationTracker::default();
        assert!(cache.put(
            "ns",
            "id",
            make_entry(b"12345", 100, None, &[]),
            0,
            &tracker
        ));
        assert!(cache.put(
            "ns",
            "id",
            make_entry(b"1234567890", 100, None, &[]),
            0,
            &tracker
        ));
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.stats().bytes, 10);
        assert_eq!(
            cache.get("id", false, 0, &tracker).unwrap().1.value,
            b"1234567890"
        );
        assert_eq!(cache.stats().bytes, 10);
        cache.assert_invariants();
    }

    #[test]
    fn zero_byte_entries_are_stored_without_consuming_budget() {
        let cache = L1Cache::new(4);
        let tracker = GenerationTracker::default();
        assert!(cache.put("ns", "empty", make_entry(b"", 100, None, &[]), 0, &tracker));
        assert!(cache.put(
            "ns",
            "full",
            make_entry(b"abcd", 100, None, &[]),
            0,
            &tracker
        ));
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().bytes, 4);
        assert_eq!(cache.get("empty", false, 0, &tracker).unwrap().1.value, b"");
        assert_eq!(
            cache.get("full", false, 0, &tracker).unwrap().1.value,
            b"abcd"
        );
        cache.assert_invariants();
    }

    #[test]
    fn evicts_least_recently_used_entry_when_over_budget() {
        let cache = L1Cache::new(10);
        let tracker = GenerationTracker::default();
        assert!(cache.put("ns", "a", make_entry(b"aaaa", 1000, None, &[]), 0, &tracker));
        assert!(cache.put("ns", "b", make_entry(b"bbbb", 1000, None, &[]), 0, &tracker));
        assert_eq!(cache.stats().bytes, 8);

        // Touch "a" so "b" becomes least recently used.
        assert!(cache.get("a", false, 1, &tracker).is_some());

        // Inserting "c" needs 2 bytes; "b" (LRU) is evicted, "a" stays.
        assert!(cache.put("ns", "c", make_entry(b"cccc", 1000, None, &[]), 2, &tracker));
        assert!(cache.get("b", false, 3, &tracker).is_none());
        assert!(cache.get("a", false, 3, &tracker).is_some());
        assert!(cache.get("c", false, 3, &tracker).is_some());
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.bytes, 8);
        assert_eq!(stats.evictions, 1);
        cache.assert_invariants();
    }

    #[test]
    fn eviction_continues_until_total_fits() {
        let cache = L1Cache::new(10);
        let tracker = GenerationTracker::default();
        assert!(cache.put("ns", "a", make_entry(b"aaaa", 1000, None, &[]), 0, &tracker));
        assert!(cache.put("ns", "b", make_entry(b"bbbb", 1000, None, &[]), 0, &tracker));
        // 9 bytes with a 10-byte budget: evicting a single 4-byte entry is not enough.
        assert!(cache.put(
            "ns",
            "c",
            make_entry(b"ccccccccc", 1000, None, &[]),
            1,
            &tracker
        ));
        let stats = cache.stats();
        assert_eq!(stats.bytes, 9);
        assert_eq!(stats.entries, 1);
        assert_eq!(stats.evictions, 2);
        assert_eq!(
            cache.get("c", false, 2, &tracker).unwrap().1.value,
            b"ccccccccc"
        );
        cache.assert_invariants();
    }

    #[test]
    fn expired_entries_are_evicted_before_lru_entries() {
        let cache = L1Cache::new(10);
        let tracker = GenerationTracker::default();
        // "a" expires at 10, "b" at 1000. Both 4 bytes.
        assert!(cache.put("ns", "a", make_entry(b"aaaa", 10, None, &[]), 0, &tracker));
        assert!(cache.put("ns", "b", make_entry(b"bbbb", 1000, None, &[]), 0, &tracker));
        // Make "a" the most recently used entry.
        assert!(cache.get("a", false, 5, &tracker).is_some());
        assert!(cache.stats().entries == 2);

        // At now=10 "a" is expired. Inserting "c" must evict expired "a"
        // even though "b" is the LRU entry.
        assert!(cache.put(
            "ns",
            "c",
            make_entry(b"cccc", 1000, None, &[]),
            10,
            &tracker
        ));
        assert!(
            cache.get("b", false, 11, &tracker).is_some(),
            "b must survive"
        );
        assert_eq!(
            cache.get("c", false, 11, &tracker).unwrap().1.value,
            b"cccc"
        );
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.bytes, 8);
        assert_eq!(stats.evictions, 1);
        cache.assert_invariants();
    }

    #[test]
    fn stale_window_expiry_index_uses_stale_until() {
        let cache = L1Cache::new(10);
        let tracker = GenerationTracker::default();
        // "a" is fresh until 10 and stale until 20; "b" is fresh until 1000.
        assert!(cache.put(
            "ns",
            "a",
            make_entry(b"aaaa", 10, Some(20), &[]),
            0,
            &tracker
        ));
        assert!(cache.put("ns", "b", make_entry(b"bbbb", 1000, None, &[]), 0, &tracker));
        // Touch "a" so it is newer than "b".
        assert!(cache.get("a", true, 15, &tracker).is_some());
        // At now=15 "a" is stale, not expired: LRU "b" is evicted instead.
        assert!(cache.put(
            "ns",
            "c",
            make_entry(b"cccc", 1000, None, &[]),
            15,
            &tracker
        ));
        assert!(
            cache.get("a", true, 16, &tracker).is_some(),
            "stale a must survive"
        );
        assert!(cache.get("b", false, 16, &tracker).is_none());
        cache.assert_invariants();

        // At now=20 "a" is expired: inserting "d" evicts "a" before "c".
        assert!(cache.put(
            "ns",
            "d",
            make_entry(b"dddd", 1000, None, &[]),
            20,
            &tracker
        ));
        assert!(
            cache.get("c", false, 21, &tracker).is_some(),
            "c must survive"
        );
        assert_eq!(
            cache.get("d", false, 21, &tracker).unwrap().1.value,
            b"dddd"
        );
        cache.assert_invariants();
    }

    #[test]
    fn invalid_entries_are_evicted_before_lru_entries() {
        let cache = L1Cache::new(10);
        let fresh_tracker = GenerationTracker::default();
        assert!(cache.put(
            "ns",
            "a",
            make_entry(b"aaaa", 1000, None, &["t"]),
            0,
            &fresh_tracker
        ));
        assert!(cache.put(
            "ns",
            "b",
            make_entry(b"bbbb", 1000, None, &[]),
            0,
            &fresh_tracker
        ));
        // Touch "a" while it is still valid so that "b" becomes the LRU entry.
        assert!(cache.get("a", false, 1, &fresh_tracker).is_some());
        // "a" is now generation-invalid. Inserting "c" must evict invalid "a"
        // before LRU "b", even though "a" was used more recently.
        let invalid_tracker = tag_tracker("ns", "t", 1);
        assert!(cache.put(
            "ns",
            "c",
            make_entry(b"cccc", 1000, None, &[]),
            2,
            &invalid_tracker
        ));
        assert!(
            cache.get("b", false, 3, &invalid_tracker).is_some(),
            "b must survive"
        );
        assert!(cache.get("c", false, 3, &invalid_tracker).is_some());
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().bytes, 8);
        assert_eq!(cache.stats().evictions, 1);
        cache.assert_invariants();
    }

    #[test]
    fn prune_removes_expired_and_invalid_but_keeps_fresh_and_stale() {
        let cache = L1Cache::new(1024);
        let fresh_tracker = GenerationTracker::default();
        assert!(cache.put(
            "ns",
            "fresh",
            make_entry(b"f", 200, None, &[]),
            0,
            &fresh_tracker
        ));
        assert!(cache.put(
            "ns",
            "stale",
            make_entry(b"s", 100, Some(200), &[]),
            0,
            &fresh_tracker
        ));
        assert!(cache.put(
            "ns",
            "expired",
            make_entry(b"e", 100, None, &[]),
            0,
            &fresh_tracker
        ));
        assert!(cache.put(
            "ns",
            "invalid",
            make_entry(b"i", 1000, None, &["t"]),
            0,
            &fresh_tracker
        ));
        assert!(cache.put(
            "other",
            "other-expired",
            make_entry(b"o", 50, None, &[]),
            0,
            &fresh_tracker
        ));

        let tracker = tag_tracker("ns", "t", 1);
        assert_eq!(cache.prune(150, &tracker), 3);
        assert_eq!(cache.stats().entries, 2);
        assert_eq!(cache.stats().bytes, 2);
        assert!(cache.get("fresh", false, 150, &tracker).is_some());
        assert!(cache.get("stale", true, 150, &tracker).is_some());
        cache.assert_invariants();
    }

    #[test]
    fn purge_helpers_remove_matching_entries_and_update_bytes() {
        let cache = L1Cache::new(1024);
        let tracker = GenerationTracker::default();
        assert!(cache.put(
            "ns1",
            "a",
            make_entry(b"aa", 1000, None, &["t"]),
            0,
            &tracker
        ));
        assert!(cache.put(
            "ns1",
            "b",
            make_entry(b"bbb", 1000, None, &["t"]),
            0,
            &tracker
        ));
        assert!(cache.put(
            "ns2",
            "c",
            make_entry(b"cccc", 1000, None, &["t"]),
            0,
            &tracker
        ));

        let invalid_tracker = tag_tracker("ns1", "t", 1);
        assert_eq!(cache.purge_invalid("ns1", &invalid_tracker), 2);
        assert!(cache.get("a", false, 0, &invalid_tracker).is_none());
        assert!(cache.get("c", false, 0, &tracker).is_some());
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.stats().bytes, 4);

        assert_eq!(cache.purge_namespace("ns2"), 1);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().bytes, 0);

        assert!(cache.put("ns1", "x", make_entry(b"x", 1000, None, &[]), 0, &tracker));
        assert!(cache.put("ns1", "y", make_entry(b"yy", 1000, None, &[]), 0, &tracker));
        assert_eq!(
            cache.purge_where(|namespace, entry| namespace == "ns1" && entry.value == b"yy"),
            1
        );
        assert_eq!(cache.stats().entries, 1);
        assert_eq!(cache.stats().bytes, 1);
        cache.assert_invariants();
    }

    #[test]
    fn remove_returns_entry_and_updates_accounting() {
        let cache = L1Cache::new(1024);
        let tracker = GenerationTracker::default();
        let entry = make_entry(b"hello", 1000, None, &[]);
        assert!(cache.put("ns", "id", entry.clone(), 0, &tracker));
        assert_eq!(cache.remove("id"), Some(entry));
        assert_eq!(cache.remove("id"), None);
        assert_eq!(cache.stats(), L1Stats::default());
        cache.assert_invariants();
    }

    #[test]
    fn many_entries_across_shards_respect_the_global_budget() {
        let cache = L1Cache::new(100);
        let tracker = GenerationTracker::default();
        for index in 0..50u32 {
            let key = format!("key-{index:04}");
            let value = vec![b'x'; 7];
            assert!(cache.put(
                "ns",
                &key,
                make_entry(&value, 10_000, None, &[]),
                0,
                &tracker
            ));
            let stats = cache.stats();
            assert!(stats.bytes <= 100, "bytes {} exceeded budget", stats.bytes);
            assert_eq!(stats.bytes, stats.entries * 7);
        }
        let stats = cache.stats();
        assert_eq!(stats.entries, 14);
        assert_eq!(stats.bytes, 98);
        // Only the most recent 14 keys survive.
        for index in 0..50u32 {
            let key = format!("key-{index:04}");
            let hit = cache.get(&key, false, 1, &tracker).is_some();
            assert_eq!(hit, index >= 36, "key {key}");
        }
        cache.assert_invariants();
    }

    #[test]
    fn current_version_checks_window_and_generations() {
        let cache = L1Cache::new(1024);
        let tracker = GenerationTracker::default();
        let mut entry = make_entry(b"hello", 1000, Some(1500), &["t"]);
        entry.meta.tag_generations.insert("t".to_string(), 0);
        let version = entry.meta.version.clone();
        assert!(cache.put("ns", "id", entry, 0, &tracker));

        // Fresh and stale windows both count as current; LRU is untouched.
        assert_eq!(
            cache.current_version("id", 0, &tracker),
            Some(version.clone())
        );
        assert_eq!(
            cache.current_version("id", 1200, &tracker),
            Some(version.clone())
        );
        assert_eq!(cache.stats().entries, 1);

        // Expired at stale_until: removed and never reported.
        assert_eq!(cache.current_version("id", 1500, &tracker), None);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.stats().bytes, 0);

        // Generation-invalid: removed and never reported even inside fresh window.
        assert!(cache.put(
            "ns",
            "id",
            make_entry(b"hi", 1000, None, &["t"]),
            0,
            &tracker
        ));
        let invalid = tag_tracker("ns", "t", 1);
        assert_eq!(cache.current_version("id", 10, &invalid), None);
        assert_eq!(cache.stats().entries, 0);
        assert_eq!(cache.current_version("missing", 10, &tracker), None);
        cache.assert_invariants();
    }

    #[test]
    fn mixed_operations_preserve_invariants() {
        let cache = L1Cache::new(64);
        let tracker = GenerationTracker::default();
        // Deterministic pseudo-random sequence over a small key space with
        // varying sizes, TTLs, stale windows, touches, removals and purges.
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 33
        };
        let mut now_ms = 0u64;
        for step in 0..2_000 {
            now_ms += next() % 5;
            let key = format!("key-{}", next() % 12);
            match next() % 10 {
                0..=4 => {
                    let len = (next() % 14) as usize;
                    let value = vec![b'v'; len];
                    let fresh_until = now_ms + 10 + next() % 60;
                    let stale_until = if next() % 3 == 0 {
                        Some(fresh_until + next() % 40)
                    } else {
                        None
                    };
                    cache.put(
                        "ns",
                        &key,
                        make_entry(&value, fresh_until, stale_until, &[]),
                        now_ms,
                        &tracker,
                    );
                }
                5..=7 => {
                    let allow_stale = next() % 2 == 0;
                    if let Some((entry_state, entry)) =
                        cache.get(&key, allow_stale, now_ms, &tracker)
                    {
                        match entry_state {
                            EntryState::Fresh => {
                                assert!(now_ms < entry.meta.fresh_until_ms);
                            }
                            EntryState::Stale => {
                                assert!(allow_stale);
                                assert!(now_ms >= entry.meta.fresh_until_ms);
                                assert!(now_ms < entry.meta.stale_until_ms.unwrap());
                            }
                            EntryState::Expired | EntryState::Invalid => {
                                panic!("get returned a non-serveable entry")
                            }
                        }
                        assert_eq!(entry.value.len() as u64, entry.meta.size_bytes);
                    }
                }
                8 => {
                    cache.remove(&key);
                }
                _ => {
                    if step % 50 == 0 {
                        cache.prune(now_ms, &tracker);
                    } else {
                        cache.purge_where(|_, entry| entry.value.len() % 7 == 0);
                    }
                }
            }
            cache.assert_invariants();
        }
    }
}
