//! Shared test support: a manual clock and an in-memory fake `DiskStore` with
//! failure injection and call recording.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use agentcache_core::{
    CacheError, Clock, DiskStats, DiskStore, GenerationRecord, HybridCache, KeySpec, Policy,
    StoredEntry,
};

/// A manually controlled millisecond clock.
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    pub fn new(now_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(now_ms),
        }
    }

    pub fn set(&self, now_ms: u64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct FakeState {
    entries: HashMap<(String, String), StoredEntry>,
    generations: HashMap<(String, String, String), GenerationRecord>,
    reads: u64,
    writes: u64,
    deletes: u64,
    delete_subject_calls: u64,
    delete_namespace_calls: u64,
    load_generation_calls: u64,
    flush_calls: u64,
    prune_calls: u64,
}

/// In-memory [`DiskStore`] for tests.
///
/// Entries are keyed by `(namespace, disk_id)`; generation records are keyed
/// by `(namespace, kind, name)`. Failure flags let tests inject storage errors
/// per operation.
pub struct FakeDisk {
    state: Mutex<FakeState>,
    pub fail_load: AtomicBool,
    pub fail_save: AtomicBool,
    pub fail_delete: AtomicBool,
    pub fail_load_generations: AtomicBool,
    /// When true, every `save_generation` call fails.
    pub fail_save_generation: AtomicBool,
    /// 1-based index of a single `save_generation` call to fail (0 disables).
    /// The index counts `save_generation` attempts since the disk was created.
    pub fail_save_generation_at: AtomicUsize,
    save_generation_attempts: AtomicU64,
    pub fail_delete_subjects: AtomicBool,
    pub fail_delete_namespace: AtomicBool,
    pub fail_prune: AtomicBool,
    pub fail_stats: AtomicBool,
}

impl Default for FakeDisk {
    fn default() -> Self {
        Self {
            state: Mutex::new(FakeState::default()),
            fail_load: AtomicBool::new(false),
            fail_save: AtomicBool::new(false),
            fail_delete: AtomicBool::new(false),
            fail_load_generations: AtomicBool::new(false),
            fail_save_generation: AtomicBool::new(false),
            fail_save_generation_at: AtomicUsize::new(0),
            save_generation_attempts: AtomicU64::new(0),
            fail_delete_subjects: AtomicBool::new(false),
            fail_delete_namespace: AtomicBool::new(false),
            fail_prune: AtomicBool::new(false),
            fail_stats: AtomicBool::new(false),
        }
    }
}

impl FakeDisk {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Number of entries physically stored.
    pub fn entry_count(&self) -> usize {
        self.lock().entries.len()
    }

    /// Clone of the stored entry for `(namespace, disk_id)`, if any.
    pub fn stored(&self, namespace: &str, disk_id: &str) -> Option<StoredEntry> {
        self.lock()
            .entries
            .get(&(namespace.to_string(), disk_id.to_string()))
            .cloned()
    }

    /// Returns true when `(namespace, disk_id)` exists on disk.
    pub fn has_entry(&self, namespace: &str, disk_id: &str) -> bool {
        self.lock()
            .entries
            .contains_key(&(namespace.to_string(), disk_id.to_string()))
    }

    /// Inserts an entry directly, bypassing generation and identity checks.
    pub fn insert_raw(&self, stored: StoredEntry) {
        let key = (stored.namespace.clone(), stored.disk_id.clone());
        self.lock().entries.insert(key, stored);
    }

    /// Inserts an entry under a different lookup disk id to simulate a
    /// misrouted or corrupt record.
    pub fn insert_under(&self, namespace: &str, lookup_disk_id: &str, stored: StoredEntry) {
        self.lock()
            .entries
            .insert((namespace.to_string(), lookup_disk_id.to_string()), stored);
    }

    /// Returns the persisted value of a generation record.
    pub fn generation(&self, namespace: &str, kind: &str, name: &str) -> Option<u64> {
        self.lock()
            .generations
            .get(&(namespace.to_string(), kind.to_string(), name.to_string()))
            .map(|record| record.value)
    }

    /// Returns all persisted generation records.
    pub fn generation_records(&self) -> Vec<GenerationRecord> {
        let mut records: Vec<GenerationRecord> =
            self.lock().generations.values().cloned().collect();
        records.sort_by(|a, b| {
            (&a.namespace, &a.kind, &a.name).cmp(&(&b.namespace, &b.kind, &b.name))
        });
        records
    }

    /// Seeds a generation record directly.
    pub fn seed_generation(&self, namespace: &str, kind: &str, name: &str, value: u64) {
        self.lock().generations.insert(
            (namespace.to_string(), kind.to_string(), name.to_string()),
            GenerationRecord {
                namespace: namespace.to_string(),
                kind: kind.to_string(),
                name: name.to_string(),
                value,
            },
        );
    }

    pub fn delete_subject_calls(&self) -> u64 {
        self.lock().delete_subject_calls
    }

    pub fn delete_namespace_calls(&self) -> u64 {
        self.lock().delete_namespace_calls
    }

    pub fn prune_calls(&self) -> u64 {
        self.lock().prune_calls
    }

    pub fn flush_calls(&self) -> u64 {
        self.lock().flush_calls
    }

    pub fn load_generation_calls(&self) -> u64 {
        self.lock().load_generation_calls
    }

    pub fn save_generation_attempts(&self) -> u64 {
        self.save_generation_attempts.load(Ordering::SeqCst)
    }

    /// Clears every failure flag.
    pub fn clear_failures(&self) {
        self.fail_load.store(false, Ordering::SeqCst);
        self.fail_save.store(false, Ordering::SeqCst);
        self.fail_delete.store(false, Ordering::SeqCst);
        self.fail_load_generations.store(false, Ordering::SeqCst);
        self.fail_save_generation.store(false, Ordering::SeqCst);
        self.fail_save_generation_at.store(0, Ordering::SeqCst);
        self.fail_delete_subjects.store(false, Ordering::SeqCst);
        self.fail_delete_namespace.store(false, Ordering::SeqCst);
        self.fail_prune.store(false, Ordering::SeqCst);
        self.fail_stats.store(false, Ordering::SeqCst);
    }
}

fn injected(operation: &str) -> CacheError {
    CacheError::Storage(format!("injected {operation} failure"))
}

impl DiskStore for FakeDisk {
    fn load(&self, namespace: &str, disk_id: &str) -> Result<Option<StoredEntry>, CacheError> {
        if self.fail_load.load(Ordering::SeqCst) {
            return Err(injected("load"));
        }
        let mut state = self.lock();
        let entry = state
            .entries
            .get(&(namespace.to_string(), disk_id.to_string()))
            .cloned();
        if entry.is_some() {
            state.reads += 1;
        }
        Ok(entry)
    }

    fn save(&self, stored: &StoredEntry) -> Result<(), CacheError> {
        if self.fail_save.load(Ordering::SeqCst) {
            return Err(injected("save"));
        }
        let mut state = self.lock();
        state.entries.insert(
            (stored.namespace.clone(), stored.disk_id.clone()),
            stored.clone(),
        );
        state.writes += 1;
        Ok(())
    }

    fn delete(&self, namespace: &str, disk_id: &str) -> Result<bool, CacheError> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(injected("delete"));
        }
        let mut state = self.lock();
        let removed = state
            .entries
            .remove(&(namespace.to_string(), disk_id.to_string()))
            .is_some();
        if removed {
            state.deletes += 1;
        }
        Ok(removed)
    }

    fn load_generations(&self) -> Result<Vec<GenerationRecord>, CacheError> {
        if self.fail_load_generations.load(Ordering::SeqCst) {
            return Err(injected("load_generations"));
        }
        let mut state = self.lock();
        state.load_generation_calls += 1;
        let mut records: Vec<GenerationRecord> = state.generations.values().cloned().collect();
        records.sort_by(|a, b| {
            (&a.namespace, &a.kind, &a.name).cmp(&(&b.namespace, &b.kind, &b.name))
        });
        Ok(records)
    }

    fn save_generation(&self, record: &GenerationRecord) -> Result<(), CacheError> {
        let attempt = self.save_generation_attempts.fetch_add(1, Ordering::SeqCst) + 1;
        let fail_at = self.fail_save_generation_at.load(Ordering::SeqCst) as u64;
        if self.fail_save_generation.load(Ordering::SeqCst) || (fail_at != 0 && attempt == fail_at)
        {
            return Err(injected("save_generation"));
        }
        let mut state = self.lock();
        state.generations.insert(
            (
                record.namespace.clone(),
                record.kind.clone(),
                record.name.clone(),
            ),
            record.clone(),
        );
        state.writes += 1;
        Ok(())
    }

    fn delete_subjects(&self, namespace: &str, subjects: &[String]) -> Result<u64, CacheError> {
        if self.fail_delete_subjects.load(Ordering::SeqCst) {
            return Err(injected("delete_subjects"));
        }
        let mut state = self.lock();
        state.delete_subject_calls += 1;
        let mut removed = 0u64;
        let keys: Vec<(String, String)> = state
            .entries
            .iter()
            .filter(|((entry_namespace, _), stored)| {
                entry_namespace == namespace
                    && stored
                        .entry
                        .meta
                        .subjects
                        .iter()
                        .any(|subject| subjects.contains(subject))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if state.entries.remove(&key).is_some() {
                removed += 1;
            }
        }
        state.deletes += removed;
        Ok(removed)
    }

    fn delete_namespace(&self, namespace: &str) -> Result<u64, CacheError> {
        if self.fail_delete_namespace.load(Ordering::SeqCst) {
            return Err(injected("delete_namespace"));
        }
        let mut state = self.lock();
        state.delete_namespace_calls += 1;
        let keys: Vec<(String, String)> = state
            .entries
            .keys()
            .filter(|(entry_namespace, _)| entry_namespace == namespace)
            .cloned()
            .collect();
        let removed = keys.len() as u64;
        for key in keys {
            state.entries.remove(&key);
        }
        state.deletes += removed;
        Ok(removed)
    }

    fn prune_expired(&self, now_ms: u64) -> Result<u64, CacheError> {
        if self.fail_prune.load(Ordering::SeqCst) {
            return Err(injected("prune_expired"));
        }
        let mut state = self.lock();
        state.prune_calls += 1;
        let keys: Vec<(String, String)> = state
            .entries
            .iter()
            .filter(|(_, stored)| {
                let meta = &stored.entry.meta;
                let fresh = now_ms < meta.fresh_until_ms;
                let stale = meta
                    .stale_until_ms
                    .is_some_and(|stale_until_ms| now_ms < stale_until_ms);
                !fresh && !stale
            })
            .map(|(key, _)| key.clone())
            .collect();
        let removed = keys.len() as u64;
        for key in keys {
            state.entries.remove(&key);
        }
        state.deletes += removed;
        Ok(removed)
    }

    fn flush(&self) -> Result<(), CacheError> {
        self.lock().flush_calls += 1;
        Ok(())
    }

    fn stats(&self) -> Result<DiskStats, CacheError> {
        if self.fail_stats.load(Ordering::SeqCst) {
            return Err(injected("stats"));
        }
        let state = self.lock();
        Ok(DiskStats {
            engine: "sqlite".to_string(),
            sqlite_version: "fake".to_string(),
            entries: state.entries.len() as u64,
            bytes: state
                .entries
                .values()
                .map(|stored| stored.entry.value.len() as u64)
                .sum(),
            blob_files: 0,
            blob_bytes: 0,
            reads: state.reads,
            writes: state.writes,
            deletes: state.deletes,
            evictions: 0,
            corruptions: 0,
            quarantined: 0,
            encryption_enabled: false,
        })
    }
}

/// Opens a cache over the fake disk with a manual clock.
pub fn open_cache(disk: &Arc<FakeDisk>, policy: Policy, clock: &Arc<ManualClock>) -> HybridCache {
    HybridCache::open(disk.clone(), policy, clock.clone()).expect("cache opens")
}

/// Returns the disk id for a raw key in a namespace.
pub fn disk_id_for(namespace: &str, key: &KeySpec) -> String {
    key.resolve()
        .expect("valid key")
        .disk_id(namespace)
        .expect("valid namespace")
}

/// Polls `condition` every millisecond until it is true or the timeout elapses.
pub fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}
