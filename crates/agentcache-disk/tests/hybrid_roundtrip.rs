mod common;

use std::sync::Arc;

use agentcache_core::{
    DiskStore, GetRequest, GetState, HybridCache, KeySpec, Persistence, Policy, SetRequest,
    SystemClock,
};
use common::{pattern, TestDir};
use serde_json::json;

#[test]
fn hybrid_cache_persists_inline_and_blob_entries_across_reopen() {
    let dir = TestDir::new();
    let small = b"hybrid small value".to_vec();
    let big = pattern(120_000, 91);

    let first_store = Arc::new(dir.open());
    {
        let cache = HybridCache::open(
            first_store.clone(),
            Policy::default(),
            Arc::new(SystemClock),
        )
        .unwrap();

        let mut small_request =
            SetRequest::new("tenant:acme", KeySpec::raw("small"), small.clone(), 600_000);
        small_request.tags = vec!["greeting".to_string()];
        small_request.subjects = vec!["user:1".to_string()];
        let result = cache.set(&small_request).unwrap();
        assert!(result.stored);
        assert!(result.persisted);

        let mut big_request = SetRequest::new(
            "tenant:acme",
            KeySpec::canonical("doc:v1", json!({"b": 2, "a": {"y": 1, "x": 2}})),
            big.clone(),
            600_000,
        );
        big_request.subjects = vec!["user:2".to_string()];
        big_request.persistence = Persistence::Disk;
        let result = cache.set(&big_request).unwrap();
        assert!(result.persisted);
        assert_eq!(dir.blob_files().len(), 1);

        // Hits come from L1; a disk load happens after invalidating L1 via erase.
        let got = cache
            .get(&GetRequest::new("tenant:acme", KeySpec::raw("small")))
            .unwrap();
        assert_eq!(got.state, GetState::Fresh);
        assert_eq!(got.entry.unwrap().value, small);

        let erased = cache
            .erase_subjects("tenant:acme", &["user:1".to_string()])
            .unwrap();
        assert_eq!(erased.erased_entries, 1);
        assert_eq!(
            cache
                .get(&GetRequest::new("tenant:acme", KeySpec::raw("small")))
                .unwrap()
                .state,
            GetState::Miss
        );

        // The canonical entry is still fresh and is found from disk (L1 was
        // not populated for it by this call path only if evicted; force a
        // reopen below to prove durability).
        let canonical = cache
            .get(&GetRequest::new(
                "tenant:acme",
                KeySpec::canonical("doc:v1", json!({"a": {"x": 2, "y": 1}, "b": 2})),
            ))
            .unwrap();
        assert_eq!(canonical.state, GetState::Fresh);
        assert_eq!(canonical.entry.unwrap().value, big);

        let stats = cache.stats().unwrap();
        assert_eq!(stats.disk.entries, 1);
        assert_eq!(stats.disk.blob_files, 1);
        assert_eq!(stats.disk.blob_bytes, big.len() as u64);
    }
    first_store.flush().unwrap();
    drop(first_store);

    // Reopening rebuilds generations from disk; the subject generation survives.
    let second_store = Arc::new(dir.open());
    let generations = second_store.load_generations().unwrap();
    assert!(
        generations
            .iter()
            .any(|record| record.namespace == "tenant:acme"
                && record.kind == "subject"
                && record.name == "user:1"
                && record.value == 1),
        "expected persisted subject generation, got {generations:?}"
    );
    let cache = HybridCache::open(
        second_store.clone(),
        Policy::default(),
        Arc::new(SystemClock),
    )
    .unwrap();
    let got = cache
        .get(&GetRequest::new(
            "tenant:acme",
            KeySpec::canonical("doc:v1", json!({"b": 2, "a": {"x": 2, "y": 1}})),
        ))
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, big);
    assert_eq!(
        cache
            .get(&GetRequest::new("tenant:acme", KeySpec::raw("small")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // Namespace erase removes the disk entry and its blob file.
    let erased = cache.erase_namespace("tenant:acme").unwrap();
    assert_eq!(erased.erased_entries, 1);
    assert!(dir.blob_files().is_empty());
    let stats = cache.stats().unwrap();
    assert_eq!(stats.disk.entries, 0);
}

#[test]
fn hybrid_cache_with_encryption_and_restricted_entries() {
    use agentcache_core::Sensitivity;
    use agentcache_disk::{DiskConfig, KeyRing};
    use std::collections::BTreeMap;

    let dir = TestDir::new();
    let keys = BTreeMap::from([("k1".to_string(), "5a".repeat(32))]);
    let keyring = KeyRing::from_hex("k1", &keys).unwrap();
    let mut config: DiskConfig = dir.config();
    config.keyring = Some(keyring);
    let store = Arc::new(agentcache_disk::SqliteDiskStore::open(config).unwrap());
    let policy = Policy::new(Default::default(), true);
    let cache = HybridCache::open(store.clone(), policy, Arc::new(SystemClock)).unwrap();

    let marker = b"HYBRID-RESTRICTED-SECRET-MARKER";
    let mut request = SetRequest::new(
        "tenant:acme",
        KeySpec::raw("restricted"),
        marker.to_vec(),
        600_000,
    );
    request.persistence = Persistence::Disk;
    request.provenance.sensitivity = Sensitivity::Restricted;
    let result = cache.set(&request).unwrap();
    assert!(result.persisted);
    assert!(cache.stats().unwrap().disk.encryption_enabled);
    // No plaintext anywhere at rest.
    common::assert_no_plaintext(&dir.cache_dir(), &[marker.as_slice()]);

    // Reading back through the cache works.
    let got = cache
        .get(&GetRequest::new("tenant:acme", KeySpec::raw("restricted")))
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, marker);
}

#[test]
fn manual_clock_fresh_entry_survives_store_and_cache_reopen() {
    use agentcache_disk::SqliteDiskStore;
    use common::ManualClock;

    let dir = TestDir::new();
    let clock = Arc::new(ManualClock::new(10_000));

    {
        let store = Arc::new(SqliteDiskStore::open(dir.config()).unwrap());
        let cache = HybridCache::open(store.clone(), Policy::default(), clock.clone()).unwrap();
        let req = SetRequest::new("ns:mc", KeySpec::raw("k"), b"fresh-at-10s".to_vec(), 60_000);
        let result = cache.set(&req).unwrap();
        assert!(result.persisted);
        assert_eq!(result.entry.fresh_until_ms, 70_000);
        assert_eq!(
            cache
                .get(&GetRequest::new("ns:mc", KeySpec::raw("k")))
                .unwrap()
                .state,
            GetState::Fresh
        );
        store.flush().unwrap();
        drop(cache);
        drop(store);
    }

    let store = Arc::new(SqliteDiskStore::open(dir.config()).unwrap());
    let cache = HybridCache::open(store.clone(), Policy::default(), clock.clone()).unwrap();
    assert_eq!(
        cache
            .get(&GetRequest::new("ns:mc", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh,
        "reopen must not evict manual-clock fresh entries using wall time"
    );
    assert_eq!(
        cache
            .get(&GetRequest::new("ns:mc", KeySpec::raw("k")))
            .unwrap()
            .entry
            .unwrap()
            .value,
        b"fresh-at-10s"
    );

    // recover() also leaves expired rows and fresh rows alone.
    let report = store.recover().unwrap();
    assert_eq!(report.removed_expired_entries, 0);
}

#[test]
fn prune_above_i64_max_timestamps_keeps_fresh_and_stale_entries_on_disk() {
    use agentcache_disk::SqliteDiskStore;
    use common::ManualClock;

    let dir = TestDir::new();
    let clock = Arc::new(ManualClock::new(i64::MAX as u64 - 50));
    let mut policy = Policy::default();
    policy.limits.max_memory_bytes = 0; // force reads to go to SQLite
    policy.limits.max_ttl_ms = 10_000;

    let store = Arc::new(SqliteDiskStore::open(dir.config()).unwrap());
    let cache = HybridCache::open(store.clone(), policy, clock.clone()).unwrap();
    let mut req = SetRequest::new("ns:ts", KeySpec::raw("k"), b"payload".to_vec(), 1_000);
    req.persistence = Persistence::Disk;
    req.stale_ms = 500;
    let meta = cache.set(&req).unwrap().entry;
    assert_eq!(meta.fresh_until_ms, i64::MAX as u64 + 950);

    assert_eq!(
        cache
            .get(&GetRequest::new("ns:ts", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    let pruned = cache.prune().unwrap();
    assert_eq!(
        pruned.disk_removed, 0,
        "fresh entry past i64::MAX must not be pruned"
    );
    assert_eq!(
        cache
            .get(&GetRequest::new("ns:ts", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );

    // Move clock past fresh_until into stale window; still not pruned.
    clock.set(meta.fresh_until_ms + 1);
    let pruned = cache.prune().unwrap();
    assert_eq!(pruned.disk_removed, 0);
    assert_eq!(
        cache
            .get(&GetRequest::new("ns:ts", KeySpec::raw("k")).with_allow_stale(true))
            .unwrap()
            .state,
        GetState::Stale
    );

    // Also verify u64::MAX fresh_until survives large now_ms prunes.
    clock.set(u64::MAX - 100);
    let mut huge = SetRequest::new("ns:ts", KeySpec::raw("u64max"), b"max".to_vec(), 100);
    huge.persistence = Persistence::Disk;
    huge.stale_ms = 0;
    let hm = cache.set(&huge).unwrap().entry;
    assert_eq!(hm.fresh_until_ms, u64::MAX);
    clock.set(i64::MAX as u64 + 10_000);
    // "k" has fully expired by now (its stale window ended near i64::MAX);
    // "u64max" is still fresh until u64::MAX and must survive.
    assert_eq!(cache.prune().unwrap().disk_removed, 1);
    assert_eq!(
        cache
            .get(&GetRequest::new("ns:ts", KeySpec::raw("u64max")))
            .unwrap()
            .state,
        GetState::Fresh
    );

    // Advance to u64::MAX: the remaining u64max entry has now elapsed too.
    clock.set(u64::MAX);
    let pruned = cache.prune().unwrap();
    assert_eq!(pruned.disk_removed, 1);
}

#[test]
fn memory_only_overwrite_deletes_disk_row_so_restart_never_resurrects() {
    use agentcache_disk::SqliteDiskStore;
    use common::ManualClock;

    let dir = TestDir::new();
    let clock = Arc::new(ManualClock::new(10_000));

    {
        let store = Arc::new(SqliteDiskStore::open(dir.config()).unwrap());
        let cache = HybridCache::open(store.clone(), Policy::default(), clock.clone()).unwrap();
        cache
            .set(&SetRequest::new(
                "ns:mem",
                KeySpec::raw("k"),
                b"disk-v1".to_vec(),
                600_000,
            ))
            .unwrap();

        let mut mem = SetRequest::new("ns:mem", KeySpec::raw("k"), b"mem-v2".to_vec(), 5_000);
        mem.persistence = Persistence::MemoryOnly;
        let r = cache.set(&mem).unwrap();
        assert!(!r.persisted);
        assert_eq!(store.stats().unwrap().entries, 0);
        assert_eq!(
            cache
                .get(&GetRequest::new("ns:mem", KeySpec::raw("k")))
                .unwrap()
                .entry
                .unwrap()
                .value,
            b"mem-v2"
        );

        // Expire L1 entry while still open: nothing older on disk resurfaces.
        clock.set(15_000);
        assert_eq!(
            cache
                .get(&GetRequest::new("ns:mem", KeySpec::raw("k")))
                .unwrap()
                .state,
            GetState::Miss
        );
        drop(cache);
        drop(store);
    }

    // Restart with clock back inside the old disk entry's original window:
    // old disk-v1 must NOT have survived.
    clock.set(10_100);
    let store = Arc::new(SqliteDiskStore::open(dir.config()).unwrap());
    let cache = HybridCache::open(store, Policy::default(), clock).unwrap();
    assert_eq!(
        cache
            .get(&GetRequest::new("ns:mem", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Miss
    );
}
