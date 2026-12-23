//! The hybrid L1 memory + L2 disk cache.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use crate::clock::Clock;
use crate::disk::{DiskStore, StoredEntry};
use crate::error::CacheError;
use crate::generation::GenerationTracker;
use crate::key::{compute_disk_id, sha256_hex, KeySpec, ResolvedKey};
use crate::l1::{L1Cache, L1Stats};
use crate::model::{classify_entry, generate_version, Entry, EntryMeta, EntryState};
use crate::policy::{PersistenceDecision, Policy};
use crate::requests::{
    DeleteRequest, DeleteResult, EraseResult, GetRequest, GetResult, GetState, InvalidateRequest,
    InvalidateResult, PruneResult, SetRequest, SetResult,
};
use crate::stats::{CoreStats, StatsSnapshot};
use crate::sync::lock_unpoisoned;
use crate::validation::{
    validate_content_type, validate_namespace, validate_subjects, validate_tags,
};

type FlightKey = (String, String);

/// Default maximum time a `get_or_load` caller waits on another caller's flight.
const DEFAULT_FLIGHT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The resolved identity of a request.
struct PreparedRequest {
    namespace: String,
    disk_id: String,
    key_hash: String,
}

/// A successful write: the public result plus the full entry for
/// `get_or_load`.
struct StoredOutcome {
    result: SetResult,
    entry: Entry,
}

/// Core counters. Gauges for the L1 tier are read from [`L1Cache`] when a
/// snapshot is taken.
#[derive(Debug, Default)]
struct CoreCounters {
    gets: AtomicU64,
    fresh_hits: AtomicU64,
    stale_hits: AtomicU64,
    misses: AtomicU64,
    l1_hits: AtomicU64,
    disk_loads: AtomicU64,
    sets: AtomicU64,
    persisted_sets: AtomicU64,
    memory_only_sets: AtomicU64,
    deletes: AtomicU64,
    invalidates: AtomicU64,
    tags_invalidated: AtomicU64,
    subject_erasures: AtomicU64,
    subjects_erased: AtomicU64,
    namespace_erasures: AtomicU64,
    entries_erased: AtomicU64,
    prunes: AtomicU64,
    l1_pruned: AtomicU64,
    disk_errors: AtomicU64,
    load_attempts: AtomicU64,
    load_coalesced: AtomicU64,
    load_errors: AtomicU64,
}

impl CoreCounters {
    fn snapshot(&self, l1: &L1Stats) -> CoreStats {
        CoreStats {
            gets: self.gets.load(Ordering::Relaxed),
            fresh_hits: self.fresh_hits.load(Ordering::Relaxed),
            stale_hits: self.stale_hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            l1_hits: self.l1_hits.load(Ordering::Relaxed),
            disk_loads: self.disk_loads.load(Ordering::Relaxed),
            sets: self.sets.load(Ordering::Relaxed),
            persisted_sets: self.persisted_sets.load(Ordering::Relaxed),
            memory_only_sets: self.memory_only_sets.load(Ordering::Relaxed),
            deletes: self.deletes.load(Ordering::Relaxed),
            invalidates: self.invalidates.load(Ordering::Relaxed),
            tags_invalidated: self.tags_invalidated.load(Ordering::Relaxed),
            subject_erasures: self.subject_erasures.load(Ordering::Relaxed),
            subjects_erased: self.subjects_erased.load(Ordering::Relaxed),
            namespace_erasures: self.namespace_erasures.load(Ordering::Relaxed),
            entries_erased: self.entries_erased.load(Ordering::Relaxed),
            prunes: self.prunes.load(Ordering::Relaxed),
            l1_pruned: self.l1_pruned.load(Ordering::Relaxed),
            l1_evictions: l1.evictions,
            l1_entries: l1.entries,
            l1_bytes: l1.bytes,
            disk_errors: self.disk_errors.load(Ordering::Relaxed),
            load_attempts: self.load_attempts.load(Ordering::Relaxed),
            load_coalesced: self.load_coalesced.load(Ordering::Relaxed),
            load_errors: self.load_errors.load(Ordering::Relaxed),
        }
    }
}

/// One in-flight `get_or_load` slot.
///
/// `outcome` holds the leader's `Result<GetResult, CacheError>` once finished.
/// `done` is set to `true` before waking waiters, with `outcome = None` only
/// when the leader panicked or unwound before producing an outcome.
struct Flight {
    leader_thread: thread::ThreadId,
    shared: Mutex<FlightShared>,
    ready: Condvar,
}

#[derive(Default)]
struct FlightShared {
    done: bool,
    outcome: Option<Result<GetResult, CacheError>>,
}

impl Flight {
    fn new(leader_thread: thread::ThreadId) -> Self {
        Self {
            leader_thread,
            shared: Mutex::new(FlightShared::default()),
            ready: Condvar::new(),
        }
    }

    /// Waits up to `timeout` for the leader to finish.
    ///
    /// Returns `Err(())` on timeout, `Ok(None)` if the flight completed without
    /// an outcome (leader panic), or `Ok(Some(outcome))` with the outcome.
    fn wait(&self, timeout: Duration) -> Result<Option<Result<GetResult, CacheError>>, ()> {
        let shared = lock_unpoisoned(&self.shared);
        let (shared, _) = self
            .ready
            .wait_timeout_while(shared, timeout, |state| !state.done)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !shared.done {
            return Err(());
        }
        Ok(shared.outcome.clone())
    }
}

/// Releases a single-flight slot when the leader finishes, returns an error,
/// or unwinds from a panic. Removing the slot before waking waiters guarantees
/// that woken callers can claim a fresh slot for their retry. Any outcome must
/// already be stored in `flight.shared.outcome` before the guard is dropped.
struct FlightGuard<'a> {
    cache: &'a HybridCache,
    key: FlightKey,
    flight: Arc<Flight>,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        {
            let mut flights = lock_unpoisoned(&self.cache.flights);
            if flights
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
            {
                flights.remove(&self.key);
            }
        }
        {
            let mut shared = lock_unpoisoned(&self.flight.shared);
            shared.done = true;
        }
        self.flight.ready.notify_all();
    }
}

/// A hybrid cache with an in-memory L1 tier and a persistent L2 disk tier.
///
/// `HybridCache` is `Send + Sync` and all methods take `&self`.
///
/// # Locking
///
/// Mutating operations (`set`, `delete`, invalidation, erasure, `prune`, and
/// the disk-load/promotion step of a miss) are serialised by an internal
/// mutation lock. Reads served from L1 do not take this lock and do not wait on
/// generation persistence disk I/O. This makes barrier operations, versioned
/// deletes, and disk writes atomic relative to each other inside one process.
/// The mutation lock is never held while a `get_or_load` loader runs.
///
/// # Failure policy
///
/// - Reads fail open: a disk error returns a miss and increments
///   `disk_errors`; L1 entries are still served.
/// - Writes fail closed: a disk error leaves L1 unchanged and returns the
///   error.
/// - Generation bumps persist to disk before memory changes. A persistence
///   failure leaves the in-memory generation unchanged.
pub struct HybridCache {
    disk: Arc<dyn DiskStore>,
    policy: Policy,
    clock: Arc<dyn Clock>,
    generations: GenerationTracker,
    l1: L1Cache,
    counters: CoreCounters,
    mutation_lock: Mutex<()>,
    flights: Mutex<HashMap<FlightKey, Arc<Flight>>>,
    flight_wait_timeout: Duration,
}

impl HybridCache {
    /// Opens a cache over `disk` with `policy` and `clock`.
    ///
    /// All generation records are loaded from disk. A disk failure while
    /// loading generations fails the open operation.
    pub fn open(
        disk: Arc<dyn DiskStore>,
        policy: Policy,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, CacheError> {
        let generations = GenerationTracker::load(disk.as_ref())?;
        let l1 = L1Cache::new(policy.limits.max_memory_bytes);
        Ok(Self {
            disk,
            policy,
            clock,
            generations,
            l1,
            counters: CoreCounters::default(),
            mutation_lock: Mutex::new(()),
            flights: Mutex::new(HashMap::new()),
            flight_wait_timeout: DEFAULT_FLIGHT_WAIT_TIMEOUT,
        })
    }

    /// Returns the policy this cache was opened with.
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// Returns the generation tracker used for invalidation barriers.
    ///
    /// API layers can use [`GenerationTracker::namespace_snapshot`] to capture
    /// lease generations and [`GenerationTracker::is_current`] to compare
    /// them.
    pub fn generation_tracker(&self) -> &GenerationTracker {
        &self.generations
    }

    fn lock_mutations(&self) -> MutexGuard<'_, ()> {
        lock_unpoisoned(&self.mutation_lock)
    }

    fn prepare(namespace: &str, key: &KeySpec) -> Result<PreparedRequest, CacheError> {
        validate_namespace(namespace)?;
        let resolved: ResolvedKey = key.resolve()?;
        let disk_id = compute_disk_id(namespace, &resolved.resolved_key);
        Ok(PreparedRequest {
            namespace: namespace.to_string(),
            disk_id,
            key_hash: resolved.key_hash,
        })
    }

    /// Reads an entry.
    ///
    /// Fresh entries are returned regardless of `allow_stale`. Stale entries
    /// are returned only when `allow_stale` is true. Expired and
    /// generation-invalid entries are never returned.
    ///
    /// On an L1 miss the disk tier is consulted. Fresh entries, and stale
    /// entries when allowed, are promoted into L1 if they fit the memory
    /// budget. A disk read error is counted and treated as a miss.
    pub fn get(&self, req: &GetRequest) -> Result<GetResult, CacheError> {
        let prepared = Self::prepare(&req.namespace, &req.key)?;
        Ok(self.lookup_prepared(&prepared, req.allow_stale))
    }

    fn lookup_prepared(&self, prepared: &PreparedRequest, allow_stale: bool) -> GetResult {
        self.counters.gets.fetch_add(1, Ordering::Relaxed);

        // Fast path: L1 lookup without the mutation lock.
        let now_ms = self.clock.now_ms();
        if let Some((state, entry)) =
            self.l1
                .get(&prepared.disk_id, allow_stale, now_ms, &self.generations)
        {
            self.counters.l1_hits.fetch_add(1, Ordering::Relaxed);
            return self.record_hit(state, entry);
        }

        // Disk path. The mutation lock serialises the promotion with writes,
        // deletes, and invalidations so a stale read cannot re-insert an entry
        // that a concurrent delete or write just removed.
        let _mutation = self.lock_mutations();
        let now_ms = self.clock.now_ms();
        match self.disk.load(&prepared.namespace, &prepared.disk_id) {
            Err(_) => {
                self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                self.record_miss()
            }
            Ok(None) => self.record_miss(),
            Ok(Some(stored)) => {
                if stored.namespace != prepared.namespace
                    || stored.disk_id != prepared.disk_id
                    || stored.key_hash != prepared.key_hash
                {
                    // Structurally inconsistent record: never serve it, and
                    // best-effort delete it (under mutation_lock) so later
                    // reads do not keep loading the same corrupt row.
                    self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                    let _ = self.disk.delete(&prepared.namespace, &prepared.disk_id);
                    return self.record_miss();
                }
                self.counters.disk_loads.fetch_add(1, Ordering::Relaxed);
                let state = classify_entry(
                    &stored.entry,
                    &prepared.namespace,
                    now_ms,
                    &self.generations,
                );
                match (state, allow_stale) {
                    (EntryState::Fresh, _) => {
                        self.l1.put(
                            &prepared.namespace,
                            &prepared.disk_id,
                            stored.entry.clone(),
                            now_ms,
                            &self.generations,
                        );
                        self.record_hit(EntryState::Fresh, stored.entry)
                    }
                    (EntryState::Stale, true) => {
                        self.l1.put(
                            &prepared.namespace,
                            &prepared.disk_id,
                            stored.entry.clone(),
                            now_ms,
                            &self.generations,
                        );
                        self.record_hit(EntryState::Stale, stored.entry)
                    }
                    _ => self.record_miss(),
                }
            }
        }
    }

    fn record_hit(&self, state: EntryState, entry: Entry) -> GetResult {
        match state {
            EntryState::Fresh => {
                self.counters.fresh_hits.fetch_add(1, Ordering::Relaxed);
                GetResult::hit(GetState::Fresh, entry)
            }
            EntryState::Stale => {
                self.counters.stale_hits.fetch_add(1, Ordering::Relaxed);
                GetResult::hit(GetState::Stale, entry)
            }
            EntryState::Expired | EntryState::Invalid => {
                // Callers never pass expired or invalid entries here, but do
                // not serve them even if that invariant changes.
                self.record_miss()
            }
        }
    }

    fn record_miss(&self) -> GetResult {
        self.counters.misses.fetch_add(1, Ordering::Relaxed);
        GetResult::miss()
    }

    /// Stores a value.
    ///
    /// The entry snapshots the current namespace, tag, and subject
    /// generations. When the persistence decision is disk, the entry is saved
    /// to disk before L1 is updated; a save failure leaves L1 unchanged and
    /// returns the error. Memory-only requests (`MemoryOnly`, or `Auto` with
    /// `restricted` sensitivity and encryption disabled) must fit in L1
    /// (`max_memory_bytes > 0` and value length `<= max_memory_bytes`) or fail
    /// with [`CacheError::PolicyViolation`] before touching disk or L1. A
    /// successful memory-only `set` deletes any older disk row for the key
    /// (fail-closed on disk delete error, before updating L1) and returns
    /// `persisted = false`.
    pub fn set(&self, req: &SetRequest) -> Result<SetResult, CacheError> {
        Ok(self.store(req)?.result)
    }

    fn store(&self, req: &SetRequest) -> Result<StoredOutcome, CacheError> {
        let limits = &self.policy.limits;
        let prepared = Self::prepare(&req.namespace, &req.key)?;

        if req.ttl_ms == 0 || req.ttl_ms > limits.max_ttl_ms {
            return Err(CacheError::invalid_input(format!(
                "ttl_ms must be between 1 and {}",
                limits.max_ttl_ms
            )));
        }
        if req.stale_ms > limits.max_stale_ms {
            return Err(CacheError::invalid_input(format!(
                "stale_ms must be at most {}",
                limits.max_stale_ms
            )));
        }
        if req.value.len() as u64 > limits.max_entry_bytes {
            return Err(CacheError::TooLarge(format!(
                "value is {} bytes; max_entry_bytes is {}",
                req.value.len(),
                limits.max_entry_bytes
            )));
        }
        validate_content_type(&req.content_type)?;
        let tags = validate_tags(&req.tags, limits.max_tags)?;
        let subjects = validate_subjects(&req.subjects, limits.max_subjects)?;
        req.provenance.validate()?;
        let decision = self
            .policy
            .resolve_persistence(req.persistence, req.provenance.sensitivity)?;
        if decision == PersistenceDecision::MemoryOnly
            && (limits.max_memory_bytes == 0 || req.value.len() as u64 > limits.max_memory_bytes)
        {
            return Err(CacheError::PolicyViolation(format!(
                "memory-only entry of {} bytes does not fit the L1 memory budget of {} bytes",
                req.value.len(),
                limits.max_memory_bytes
            )));
        }

        let _mutation = self.lock_mutations();
        let now_ms = self.clock.now_ms();
        let fresh_until_ms = now_ms.checked_add(req.ttl_ms).ok_or_else(|| {
            CacheError::invalid_input("ttl_ms overflows the millisecond timestamp range")
        })?;
        let stale_until_ms = if req.stale_ms == 0 {
            None
        } else {
            Some(fresh_until_ms.checked_add(req.stale_ms).ok_or_else(|| {
                CacheError::invalid_input("stale_ms overflows the millisecond timestamp range")
            })?)
        };
        let version = generate_version()?;
        let checksum = sha256_hex(&req.value);
        let snapshot = self.generations.snapshot(&req.namespace, &tags, &subjects);
        let persisted = decision == PersistenceDecision::Disk;

        let meta = EntryMeta {
            content_type: req.content_type.clone(),
            size_bytes: req.value.len() as u64,
            created_at_ms: now_ms,
            fresh_until_ms,
            stale_until_ms,
            version,
            checksum,
            tags,
            subjects,
            provenance: req.provenance.clone(),
            persisted,
            namespace_generation: snapshot.namespace_generation,
            tag_generations: snapshot.tag_generations,
            subject_generations: snapshot.subject_generations,
        };
        let entry = Entry {
            meta,
            value: req.value.clone(),
        };

        match decision {
            PersistenceDecision::Disk => {
                let stored = StoredEntry {
                    disk_id: prepared.disk_id.clone(),
                    namespace: prepared.namespace.clone(),
                    key_hash: prepared.key_hash.clone(),
                    entry: entry.clone(),
                };
                if let Err(error) = self.disk.save(&stored) {
                    self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                    return Err(error);
                }
                let meta = entry.meta.clone();
                self.l1.put(
                    &prepared.namespace,
                    &prepared.disk_id,
                    entry.clone(),
                    now_ms,
                    &self.generations,
                );
                self.counters.sets.fetch_add(1, Ordering::Relaxed);
                self.counters.persisted_sets.fetch_add(1, Ordering::Relaxed);
                Ok(StoredOutcome {
                    result: SetResult {
                        stored: true,
                        persisted: true,
                        entry: meta,
                    },
                    entry,
                })
            }
            PersistenceDecision::MemoryOnly => {
                // Remove any older disk row first so it cannot resurface after
                // L1 eviction, expiry, or restart. Fail closed before L1 changes.
                if let Err(error) = self.disk.delete(&prepared.namespace, &prepared.disk_id) {
                    self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                    return Err(error);
                }
                let meta = entry.meta.clone();
                self.l1.put(
                    &prepared.namespace,
                    &prepared.disk_id,
                    entry.clone(),
                    now_ms,
                    &self.generations,
                );
                self.counters.sets.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .memory_only_sets
                    .fetch_add(1, Ordering::Relaxed);
                Ok(StoredOutcome {
                    result: SetResult {
                        stored: true,
                        persisted: false,
                        entry: meta,
                    },
                    entry,
                })
            }
        }
    }

    /// Deletes an entry.
    ///
    /// When `expected_version` is present, the delete happens only if the
    /// current entry has exactly that version: a current (generation-valid,
    /// within its fresh or stale window) L1 entry takes precedence over disk;
    /// otherwise disk is consulted. Expired or invalid L1 entries never match
    /// `expected_version`. A version mismatch returns `deleted = false`
    /// without changing anything.
    ///
    /// Disk is updated first; on success L1 is updated. A disk error leaves L1
    /// unchanged and returns the error.
    pub fn delete(&self, req: &DeleteRequest) -> Result<DeleteResult, CacheError> {
        let prepared = Self::prepare(&req.namespace, &req.key)?;
        let _mutation = self.lock_mutations();

        if let Some(expected_version) = &req.expected_version {
            let now_ms = self.clock.now_ms();
            let l1_version = self
                .l1
                .current_version(&prepared.disk_id, now_ms, &self.generations);
            let current_version = match l1_version {
                Some(version) => Some(version),
                None => match self.disk.load(&prepared.namespace, &prepared.disk_id) {
                    Ok(Some(stored)) => {
                        if stored.namespace != prepared.namespace
                            || stored.disk_id != prepared.disk_id
                            || stored.key_hash != prepared.key_hash
                        {
                            self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                            return Err(CacheError::storage(
                                "stored entry metadata does not match the delete request",
                            ));
                        }
                        Some(stored.entry.meta.version)
                    }
                    Ok(None) => None,
                    Err(error) => {
                        self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                        return Err(error);
                    }
                },
            };
            match current_version {
                Some(version) if version == *expected_version => {}
                _ => return Ok(DeleteResult { deleted: false }),
            }
        }

        let disk_deleted = match self.disk.delete(&prepared.namespace, &prepared.disk_id) {
            Ok(deleted) => deleted,
            Err(error) => {
                self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                return Err(error);
            }
        };
        let l1_removed = self.l1.remove(&prepared.disk_id).is_some();
        let deleted = disk_deleted || l1_removed;
        if deleted {
            self.counters.deletes.fetch_add(1, Ordering::Relaxed);
        }
        Ok(DeleteResult { deleted })
    }

    /// Invalidates all entries tagged with any of the requested tags.
    ///
    /// For each unique tag the next generation is persisted to disk and then
    /// applied in memory. If a persistence step fails, that tag is not updated
    /// in memory and the disk error is returned; tags already updated remain
    /// updated. Invalid L1 entries are purged after the bumps.
    pub fn invalidate_tags(&self, req: &InvalidateRequest) -> Result<InvalidateResult, CacheError> {
        validate_namespace(&req.namespace)?;
        let tags = validate_tags(&req.tags, self.policy.limits.max_tags)?;
        let _mutation = self.lock_mutations();

        let mut generations = BTreeMap::new();
        for tag in &tags {
            match self
                .generations
                .bump_tag(self.disk.as_ref(), &req.namespace, tag)
            {
                Ok(value) => {
                    self.counters
                        .tags_invalidated
                        .fetch_add(1, Ordering::Relaxed);
                    generations.insert(tag.clone(), value);
                }
                Err(error) => {
                    self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                    if !generations.is_empty() {
                        self.l1.purge_invalid(&req.namespace, &self.generations);
                    }
                    return Err(error);
                }
            }
        }
        if !tags.is_empty() {
            self.l1.purge_invalid(&req.namespace, &self.generations);
        }
        self.counters.invalidates.fetch_add(1, Ordering::Relaxed);
        Ok(InvalidateResult { generations })
    }

    /// Erases a data subject's data in a namespace.
    ///
    /// For each unique subject the next generation is persisted to disk and
    /// applied in memory, then L1 entries made invalid are purged, then the
    /// disk store deletes matching entries. Returns the number of entries
    /// removed from disk. Persistence failures fail closed: the error is
    /// returned and the remaining steps are not performed.
    pub fn erase_subjects(
        &self,
        namespace: &str,
        subjects: &[String],
    ) -> Result<EraseResult, CacheError> {
        validate_namespace(namespace)?;
        let subjects = validate_subjects(subjects, self.policy.limits.max_subjects)?;
        let _mutation = self.lock_mutations();

        if subjects.is_empty() {
            self.counters
                .subject_erasures
                .fetch_add(1, Ordering::Relaxed);
            return Ok(EraseResult { erased_entries: 0 });
        }

        for subject in &subjects {
            match self
                .generations
                .bump_subject(self.disk.as_ref(), namespace, subject)
            {
                Ok(_) => {
                    self.counters
                        .subjects_erased
                        .fetch_add(1, Ordering::Relaxed);
                }
                Err(error) => {
                    self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                    self.l1.purge_invalid(namespace, &self.generations);
                    return Err(error);
                }
            }
        }
        self.l1.purge_invalid(namespace, &self.generations);

        let erased_entries = match self.disk.delete_subjects(namespace, &subjects) {
            Ok(count) => count,
            Err(error) => {
                self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                return Err(error);
            }
        };
        self.counters
            .entries_erased
            .fetch_add(erased_entries, Ordering::Relaxed);
        self.counters
            .subject_erasures
            .fetch_add(1, Ordering::Relaxed);
        Ok(EraseResult { erased_entries })
    }

    /// Erases every entry in a namespace.
    ///
    /// The namespace generation is persisted and applied first, so entries
    /// become unreadable even if the disk delete fails. Invalid L1 entries are
    /// purged, then the disk store deletes all entries in the namespace.
    /// Returns the number of entries removed from disk.
    pub fn erase_namespace(&self, namespace: &str) -> Result<EraseResult, CacheError> {
        validate_namespace(namespace)?;
        let _mutation = self.lock_mutations();

        if let Err(error) = self
            .generations
            .bump_namespace(self.disk.as_ref(), namespace)
        {
            self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
            return Err(error);
        }
        self.l1.purge_namespace(namespace);

        let erased_entries = match self.disk.delete_namespace(namespace) {
            Ok(count) => count,
            Err(error) => {
                self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                return Err(error);
            }
        };
        self.counters
            .entries_erased
            .fetch_add(erased_entries, Ordering::Relaxed);
        self.counters
            .namespace_erasures
            .fetch_add(1, Ordering::Relaxed);
        Ok(EraseResult { erased_entries })
    }

    /// Removes expired and invalid entries from L1 and expired entries from
    /// disk. Fresh and stale entries are retained.
    ///
    /// A disk prune failure returns the error; L1 pruning has already been
    /// applied and is reflected in `l1_pruned`.
    pub fn prune(&self) -> Result<PruneResult, CacheError> {
        let _mutation = self.lock_mutations();
        let now_ms = self.clock.now_ms();
        let memory_removed = self.l1.prune(now_ms, &self.generations);
        self.counters
            .l1_pruned
            .fetch_add(memory_removed, Ordering::Relaxed);
        let disk_removed = match self.disk.prune_expired(now_ms) {
            Ok(count) => count,
            Err(error) => {
                self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                return Err(error);
            }
        };
        self.counters.prunes.fetch_add(1, Ordering::Relaxed);
        Ok(PruneResult {
            memory_removed,
            disk_removed,
        })
    }

    /// Returns core counters, L1 gauges, and disk statistics.
    ///
    /// A failure from [`DiskStore::stats`] is counted in `disk_errors` and
    /// returned.
    pub fn stats(&self) -> Result<StatsSnapshot, CacheError> {
        let l1_stats = self.l1.stats();
        let disk = match self.disk.stats() {
            Ok(stats) => stats,
            Err(error) => {
                self.counters.disk_errors.fetch_add(1, Ordering::Relaxed);
                return Err(error);
            }
        };
        Ok(StatsSnapshot {
            core: self.counters.snapshot(&l1_stats),
            disk,
        })
    }

    /// Returns an existing entry or loads it with `loader` under in-process
    /// single-flight.
    ///
    /// An existing fresh entry, or a stale entry when `req.allow_stale` is
    /// true, is returned without calling `loader`. On a miss, concurrent
    /// callers for the same `(namespace, disk_id)` coalesce: one caller (the
    /// leader) invokes its loader, validates that the returned [`SetRequest`]
    /// names the same namespace and key, and stores it. The leader publishes
    /// its `Result<GetResult, CacheError>` outcome inside the flight before
    /// waking waiters, so waiters receive that same outcome directly (even
    /// when L1 cannot retain it) with identical values and versions. Results
    /// are classified against the current time and generations on completion
    /// so an already-expired entry is never labeled [`GetState::Fresh`].
    ///
    /// On a failed or miss-outcome flight, a caller that was waiting retries
    /// at most once after re-checking the cache (at most two flight attempts
    /// per caller); a leader returns its own loader outcome immediately. Final
    /// errors propagate. A loader panic also releases the slot through a drop
    /// guard. Same-thread re-entrant calls on a key already led by the calling
    /// thread fail immediately with [`CacheError::InvalidInput`]. Waiting on a
    /// hung leader is bounded by an internal timeout (30 seconds by default).
    ///
    /// Counters: `load_attempts` counts loader invocations, `load_coalesced`
    /// counts `get_or_load` calls that return another flight's result without
    /// running their own loader, and `load_errors` counts loader invocations
    /// that did not produce a stored entry.
    pub fn get_or_load<F>(&self, req: &GetRequest, loader: F) -> Result<GetResult, CacheError>
    where
        F: FnOnce() -> Result<SetRequest, CacheError>,
    {
        let prepared = Self::prepare(&req.namespace, &req.key)?;
        let flight_key: FlightKey = (prepared.namespace.clone(), prepared.disk_id.clone());
        let mut loader = Some(loader);
        let mut retried = false;

        loop {
            // Initial lookup and cache re-check on every retry.
            let lookup = self.lookup_prepared(&prepared, req.allow_stale);
            if lookup.is_hit() {
                return Ok(lookup);
            }

            enum Claim {
                Leader(Arc<Flight>),
                Wait(Arc<Flight>),
            }

            let claim = {
                let mut flights = lock_unpoisoned(&self.flights);
                if let Some(existing) = flights.get(&flight_key) {
                    Claim::Wait(existing.clone())
                } else {
                    let flight = Arc::new(Flight::new(thread::current().id()));
                    flights.insert(flight_key.clone(), flight.clone());
                    Claim::Leader(flight)
                }
            };

            match claim {
                Claim::Leader(flight) => {
                    let loader = loader.take().expect("leader path returns without looping");
                    return self.run_leader(&prepared, req.allow_stale, flight_key, flight, loader);
                }
                Claim::Wait(flight) => {
                    if flight.leader_thread == thread::current().id() {
                        return Err(CacheError::invalid_input(
                            "re-entrant get_or_load on a key already led by this thread",
                        ));
                    }

                    let waited = match flight.wait(self.flight_wait_timeout) {
                        Err(()) => {
                            return Err(CacheError::Internal(
                                "single-flight wait timed out".to_string(),
                            ));
                        }
                        Ok(waited) => waited,
                    };

                    let Some(outcome) = waited else {
                        // Leader panicked before publishing an outcome.
                        if retried {
                            return Err(CacheError::Internal(
                                "single-flight leader failed before producing a result".to_string(),
                            ));
                        }
                        retried = true;
                        continue;
                    };

                    match outcome {
                        Ok(result) => {
                            if let Some(served) =
                                self.serveable_outcome(&prepared, result, req.allow_stale)
                            {
                                self.counters.load_coalesced.fetch_add(1, Ordering::Relaxed);
                                return Ok(served);
                            }
                            if retried {
                                return Ok(GetResult::miss());
                            }
                            retried = true;
                        }
                        Err(error) => {
                            if retried {
                                return Err(error);
                            }
                            retried = true;
                        }
                    }
                }
            }
        }
    }

    fn run_leader<F>(
        &self,
        prepared: &PreparedRequest,
        allow_stale: bool,
        flight_key: FlightKey,
        flight: Arc<Flight>,
        loader: F,
    ) -> Result<GetResult, CacheError>
    where
        F: FnOnce() -> Result<SetRequest, CacheError>,
    {
        let guard = FlightGuard {
            cache: self,
            key: flight_key,
            flight: flight.clone(),
        };
        // Another writer may have populated the key before we claimed the slot.
        let recheck = self.lookup_prepared(prepared, allow_stale);
        if recheck.is_hit() {
            lock_unpoisoned(&flight.shared).outcome = Some(Ok(recheck.clone()));
            drop(guard);
            return Ok(recheck);
        }

        self.counters.load_attempts.fetch_add(1, Ordering::Relaxed);
        let outcome: Result<GetResult, CacheError> = match self.run_loader(prepared, loader) {
            Ok(entry) => {
                let now_ms = self.clock.now_ms();
                match classify_entry(&entry, &prepared.namespace, now_ms, &self.generations) {
                    EntryState::Fresh => Ok(GetResult::hit(GetState::Fresh, entry)),
                    EntryState::Stale if allow_stale => Ok(GetResult::hit(GetState::Stale, entry)),
                    _ => Ok(GetResult::miss()),
                }
            }
            Err(error) => {
                self.counters.load_errors.fetch_add(1, Ordering::Relaxed);
                Err(error)
            }
        };

        // Store the outcome inside the flight before waking waiters.
        lock_unpoisoned(&flight.shared).outcome = Some(outcome.clone());
        drop(guard);
        outcome
    }

    /// Re-checks a flight's `Ok` result at current time and generations for
    /// this caller's `allow_stale` setting. Returns `None` for non-serveable
    /// (miss, expired, invalid, or stale-not-allowed) results.
    fn serveable_outcome(
        &self,
        prepared: &PreparedRequest,
        result: GetResult,
        allow_stale: bool,
    ) -> Option<GetResult> {
        let entry = result.entry?;
        let now_ms = self.clock.now_ms();
        match classify_entry(&entry, &prepared.namespace, now_ms, &self.generations) {
            EntryState::Fresh => Some(GetResult::hit(GetState::Fresh, entry)),
            EntryState::Stale if allow_stale => Some(GetResult::hit(GetState::Stale, entry)),
            _ => None,
        }
    }

    fn run_loader<F>(&self, prepared: &PreparedRequest, loader: F) -> Result<Entry, CacheError>
    where
        F: FnOnce() -> Result<SetRequest, CacheError>,
    {
        let set_request = loader()?;
        let set_prepared = Self::prepare(&set_request.namespace, &set_request.key)?;
        if set_prepared.namespace != prepared.namespace || set_prepared.disk_id != prepared.disk_id
        {
            return Err(CacheError::invalid_input(
                "loader returned a SetRequest for a different namespace or key",
            ));
        }
        let outcome = self.store(&set_request)?;
        Ok(outcome.entry)
    }
}

impl std::fmt::Debug for HybridCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridCache")
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use crate::disk::GenerationRecord;
    use crate::policy::Policy;
    use crate::stats::DiskStats;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::Barrier;
    use std::time::Instant;

    struct ManualClock {
        now: AtomicU64,
    }

    impl Clock for ManualClock {
        fn now_ms(&self) -> u64 {
            self.now.load(Ordering::SeqCst)
        }
    }

    #[derive(Default)]
    struct MemDisk {
        entries: Mutex<HashMap<(String, String), StoredEntry>>,
        generations: Mutex<Vec<GenerationRecord>>,
        loads: AtomicUsize,
    }

    impl DiskStore for MemDisk {
        fn load(&self, namespace: &str, disk_id: &str) -> Result<Option<StoredEntry>, CacheError> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .entries
                .lock()
                .unwrap()
                .get(&(namespace.to_string(), disk_id.to_string()))
                .cloned())
        }

        fn save(&self, stored: &StoredEntry) -> Result<(), CacheError> {
            self.entries.lock().unwrap().insert(
                (stored.namespace.clone(), stored.disk_id.clone()),
                stored.clone(),
            );
            Ok(())
        }

        fn delete(&self, namespace: &str, disk_id: &str) -> Result<bool, CacheError> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .remove(&(namespace.to_string(), disk_id.to_string()))
                .is_some())
        }

        fn load_generations(&self) -> Result<Vec<GenerationRecord>, CacheError> {
            Ok(self.generations.lock().unwrap().clone())
        }

        fn save_generation(&self, record: &GenerationRecord) -> Result<(), CacheError> {
            self.generations.lock().unwrap().push(record.clone());
            Ok(())
        }

        fn delete_subjects(&self, _: &str, _: &[String]) -> Result<u64, CacheError> {
            Ok(0)
        }

        fn delete_namespace(&self, namespace: &str) -> Result<u64, CacheError> {
            let mut entries = self.entries.lock().unwrap();
            let before = entries.len();
            entries.retain(|(ns, _), _| ns != namespace);
            Ok((before - entries.len()) as u64)
        }

        fn prune_expired(&self, _: u64) -> Result<u64, CacheError> {
            Ok(0)
        }

        fn flush(&self) -> Result<(), CacheError> {
            Ok(())
        }

        fn stats(&self) -> Result<DiskStats, CacheError> {
            Ok(DiskStats::default())
        }
    }

    #[test]
    fn hybrid_cache_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<HybridCache>();
        assert_send_sync::<Arc<dyn DiskStore>>();
        assert_send_sync::<Arc<dyn Clock>>();
    }

    #[test]
    fn coalesced_waiters_receive_flight_outcome_without_l1_or_disk_copy() {
        // Non-retained result: nothing is in L1 or on disk, yet callers attached
        // to the same flight receive its outcome directly with one version.
        let clock = Arc::new(ManualClock {
            now: AtomicU64::new(1_000),
        });
        let cache =
            HybridCache::open(Arc::new(MemDisk::default()), Policy::default(), clock).unwrap();

        let prepared = HybridCache::prepare("ns", &KeySpec::raw("k")).unwrap();
        let flight_key = ("ns".to_string(), prepared.disk_id.clone());
        let flight = Arc::new(Flight::new(thread::current().id()));
        lock_unpoisoned(&cache.flights).insert(flight_key.clone(), flight.clone());

        let entry = Entry {
            meta: EntryMeta {
                content_type: "text/plain".to_string(),
                size_bytes: 5,
                created_at_ms: 1_000,
                fresh_until_ms: 61_000,
                stale_until_ms: None,
                version: "ab".repeat(16),
                checksum: sha256_hex(b"tok-0"),
                tags: Vec::new(),
                subjects: Vec::new(),
                provenance: Default::default(),
                persisted: false,
                namespace_generation: 0,
                tag_generations: BTreeMap::new(),
                subject_generations: BTreeMap::new(),
            },
            value: b"tok-0".to_vec(),
        };

        let cache = Arc::new(cache);
        let start = Arc::new(Barrier::new(9));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = cache.clone();
            let start = start.clone();
            handles.push(thread::spawn(move || {
                start.wait();
                cache.get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
                    panic!("waiter must not run its own loader")
                })
            }));
        }
        start.wait();
        // Give the 8 already-released threads time to pass lookup and attach.
        thread::sleep(Duration::from_millis(100));

        lock_unpoisoned(&flight.shared).outcome =
            Some(Ok(GetResult::hit(GetState::Fresh, entry.clone())));
        lock_unpoisoned(&flight.shared).done = true;
        flight.ready.notify_all();
        lock_unpoisoned(&cache.flights).remove(&flight_key);

        for handle in handles {
            let got = handle.join().unwrap().unwrap();
            assert_eq!(got.state, GetState::Fresh);
            let got_entry = got.entry.unwrap();
            assert_eq!(got_entry.value, b"tok-0");
            assert_eq!(got_entry.meta.version, entry.meta.version);
        }
        let stats = cache.stats().unwrap().core;
        assert_eq!(stats.load_attempts, 0);
        assert_eq!(stats.load_coalesced, 8);
        assert_eq!(stats.l1_entries, 0);
    }

    #[test]
    fn get_or_load_never_labels_already_expired_entry_fresh() {
        struct SlowSaveDisk {
            inner: MemDisk,
            clock: Arc<ManualClock>,
        }

        impl DiskStore for SlowSaveDisk {
            fn load(&self, ns: &str, id: &str) -> Result<Option<StoredEntry>, CacheError> {
                self.inner.load(ns, id)
            }
            fn save(&self, stored: &StoredEntry) -> Result<(), CacheError> {
                // Clock advances after entry timestamps are computed, while
                // the entry is being persisted.
                self.clock.now.store(20_000, Ordering::SeqCst);
                self.inner.save(stored)
            }
            fn delete(&self, ns: &str, id: &str) -> Result<bool, CacheError> {
                self.inner.delete(ns, id)
            }
            fn load_generations(&self) -> Result<Vec<GenerationRecord>, CacheError> {
                self.inner.load_generations()
            }
            fn save_generation(&self, r: &GenerationRecord) -> Result<(), CacheError> {
                self.inner.save_generation(r)
            }
            fn delete_subjects(&self, ns: &str, s: &[String]) -> Result<u64, CacheError> {
                self.inner.delete_subjects(ns, s)
            }
            fn delete_namespace(&self, ns: &str) -> Result<u64, CacheError> {
                self.inner.delete_namespace(ns)
            }
            fn prune_expired(&self, now: u64) -> Result<u64, CacheError> {
                self.inner.prune_expired(now)
            }
            fn flush(&self) -> Result<(), CacheError> {
                self.inner.flush()
            }
            fn stats(&self) -> Result<DiskStats, CacheError> {
                self.inner.stats()
            }
        }

        let clock = Arc::new(ManualClock {
            now: AtomicU64::new(10_000),
        });
        let cache = HybridCache::open(
            Arc::new(SlowSaveDisk {
                inner: MemDisk::default(),
                clock: clock.clone(),
            }),
            Policy::default(),
            clock,
        )
        .unwrap();

        let got = cache
            .get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
                Ok(SetRequest::new("ns", KeySpec::raw("k"), b"v".to_vec(), 50))
            })
            .unwrap();
        assert_eq!(got.state, GetState::Miss);
        assert!(got.entry.is_none());
        assert_eq!(
            cache
                .get(&GetRequest::new("ns", KeySpec::raw("k")))
                .unwrap()
                .state,
            GetState::Miss
        );
    }

    #[test]
    fn hung_leader_wait_times_out_for_waiters_without_poisoning_key() {
        let clock = Arc::new(ManualClock {
            now: AtomicU64::new(1_000),
        });
        let mut cache =
            HybridCache::open(Arc::new(MemDisk::default()), Policy::default(), clock).unwrap();
        cache.flight_wait_timeout = Duration::from_millis(60);
        let cache = Arc::new(cache);
        let disk_id = KeySpec::raw("slow")
            .resolve()
            .unwrap()
            .disk_id("ns")
            .unwrap();
        let flight_key = ("ns".to_string(), disk_id);

        let leader_cache = cache.clone();
        let leader = thread::spawn(move || {
            leader_cache.get_or_load(&GetRequest::new("ns", KeySpec::raw("slow")), || {
                thread::sleep(Duration::from_millis(300));
                Ok(SetRequest::new(
                    "ns",
                    KeySpec::raw("slow"),
                    b"eventually".to_vec(),
                    60_000,
                ))
            })
        });

        // Wait until the leader has registered its flight slot.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !lock_unpoisoned(&cache.flights).contains_key(&flight_key) {
            assert!(Instant::now() < deadline, "leader never registered flight");
            thread::sleep(Duration::from_millis(1));
        }

        let start = Instant::now();
        let err = cache
            .get_or_load(&GetRequest::new("ns", KeySpec::raw("slow")), || {
                Ok(SetRequest::new(
                    "ns",
                    KeySpec::raw("slow"),
                    b"other".to_vec(),
                    60_000,
                ))
            })
            .unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err.code(), "internal");
        assert!(err.message().contains("timed out"), "{err}");
        assert!(elapsed < Duration::from_millis(250), "took {elapsed:?}");

        // Leader eventually completes; the key is usable again afterwards.
        let leader_got = leader.join().unwrap().unwrap();
        assert_eq!(leader_got.entry.unwrap().value, b"eventually");
        let after = cache
            .get_or_load(&GetRequest::new("ns", KeySpec::raw("slow")), || {
                panic!("loader should not run after leader completed")
            })
            .unwrap();
        assert_eq!(after.entry.unwrap().value, b"eventually");
    }
}
