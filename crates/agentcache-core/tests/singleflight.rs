mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use agentcache_core::{
    CacheError, GetRequest, GetState, KeySpec, Persistence, Policy, Sensitivity, SetRequest,
};
use common::{open_cache, wait_until, FakeDisk, ManualClock};

const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn existing_hits_never_call_the_loader() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let mut req = SetRequest::new("ns", KeySpec::raw("k"), b"cached".to_vec(), 100);
    req.stale_ms = 50;
    let meta = cache.set(&req).unwrap().entry;

    // Fresh hit: the loader is not invoked.
    let calls = AtomicUsize::new(0);
    let got = cache
        .get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Err(CacheError::Internal("loader must not run".to_string()))
        })
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().meta.version, meta.version);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Stale hit with allow_stale: the loader is not invoked.
    clock.set(1_100);
    let got = cache
        .get_or_load(
            &GetRequest::new("ns", KeySpec::raw("k")).with_allow_stale(true),
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(CacheError::Internal("loader must not run".to_string()))
            },
        )
        .unwrap();
    assert_eq!(got.state, GetState::Stale);
    assert_eq!(got.entry.unwrap().meta.version, meta.version);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Stale hit without allow_stale: this is a miss, so the loader runs.
    let got = cache
        .get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(SetRequest::new(
                "ns",
                KeySpec::raw("k"),
                b"reloaded".to_vec(),
                100,
            ))
        })
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.unwrap();
    assert_eq!(entry.value, b"reloaded");
    assert_ne!(entry.meta.version, meta.version);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 1);
    assert_eq!(stats.core.load_coalesced, 0);
    assert_eq!(stats.core.load_errors, 0);
    assert_eq!(stats.core.sets, 2);
    // Three lookups happened: one fresh hit served from L1, one stale hit
    // served from L1, and two misses for the stale-not-allowed call (the
    // initial lookup and the leader's double-check) before the loader ran.
    assert_eq!(stats.core.gets, 4);
    assert_eq!(stats.core.fresh_hits, 1);
    assert_eq!(stats.core.stale_hits, 1);
    assert_eq!(stats.core.misses, 2);
    assert_eq!(
        stats.core.gets,
        stats.core.fresh_hits + stats.core.stale_hits + stats.core.misses
    );
}

#[test]
fn loader_result_is_stored_and_returned_as_fresh() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let key = KeySpec::canonical("prompt:v1", serde_json::json!({"q": 1}));
    let loader_key = key.clone();
    let got = cache
        .get_or_load(&GetRequest::new("tenant:acme", key.clone()), move || {
            let mut req = SetRequest::new("tenant:acme", loader_key, b"loaded".to_vec(), 120);
            req.tags = vec!["t".to_string()];
            Ok(req)
        })
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.expect("fresh result carries the entry");
    assert_eq!(entry.value, b"loaded");
    assert_eq!(entry.meta.version.len(), 32);
    assert!(entry.meta.persisted);
    assert_eq!(entry.meta.tags, vec!["t".to_string()]);
    assert_eq!(entry.meta.fresh_until_ms, 1_120);
    assert_eq!(entry.meta.tag_generations.get("t"), Some(&0));
    assert_eq!(entry.meta.checksum, agentcache_core::sha256_hex(b"loaded"));

    // Stored in L1 and on disk; a later get returns the same version.
    let again = cache.get(&GetRequest::new("tenant:acme", key)).unwrap();
    assert_eq!(again.state, GetState::Fresh);
    assert_eq!(again.entry.unwrap().meta.version, entry.meta.version);
    assert_eq!(disk.entry_count(), 1);

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 1);
    assert_eq!(stats.core.load_coalesced, 0);
    assert_eq!(stats.core.load_errors, 0);
    assert_eq!(stats.core.sets, 1);
    assert_eq!(stats.core.persisted_sets, 1);
    // Initial lookup miss + leader double-check miss + the later get hit.
    assert_eq!(stats.core.gets, 3);
    assert_eq!(stats.core.misses, 2);
    assert_eq!(stats.core.fresh_hits, 1);
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(stats.core.l1_bytes, 6);
}

#[test]
fn loader_namespace_or_key_mismatch_is_invalid_input() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    // Different namespace.
    let err = cache
        .get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
            Ok(SetRequest::new(
                "other",
                KeySpec::raw("k"),
                b"v".to_vec(),
                100,
            ))
        })
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // Different raw key.
    let err = cache
        .get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
            Ok(SetRequest::new(
                "ns",
                KeySpec::raw("other"),
                b"v".to_vec(),
                100,
            ))
        })
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // Different canonical components.
    let err = cache
        .get_or_load(
            &GetRequest::new("ns", KeySpec::canonical("s", serde_json::json!({"a": 1}))),
            || {
                Ok(SetRequest::new(
                    "ns",
                    KeySpec::canonical("s", serde_json::json!({"a": 2})),
                    b"v".to_vec(),
                    100,
                ))
            },
        )
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // Nothing was stored anywhere, and every failed attempt was counted.
    assert_eq!(disk.entry_count(), 0);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 3);
    assert_eq!(stats.core.load_errors, 3);
    assert_eq!(stats.core.sets, 0);
    assert_eq!(stats.core.l1_entries, 0);

    // The flight slot is released: a valid call succeeds.
    let got = cache
        .get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
            Ok(SetRequest::new(
                "ns",
                KeySpec::raw("k"),
                b"ok".to_vec(),
                100,
            ))
        })
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"ok");
    assert_eq!(disk.entry_count(), 1);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 4);
    assert_eq!(stats.core.load_errors, 3);
    assert_eq!(stats.core.sets, 1);
}

#[test]
fn loader_and_set_errors_propagate_and_release_the_slot() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    let request = GetRequest::new("ns", KeySpec::raw("k"));

    // Loader error propagates verbatim.
    let err = cache
        .get_or_load(&request, || {
            Err(CacheError::Internal("loader boom".to_string()))
        })
        .unwrap_err();
    assert_eq!(err.code(), "internal");
    assert_eq!(err.message(), "loader boom");
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 1);
    assert_eq!(stats.core.load_errors, 1);
    assert_eq!(disk.entry_count(), 0);

    // Invalid SetRequest from the loader (ttl 0).
    let mut bad_ttl = SetRequest::new("ns", KeySpec::raw("k"), b"v".to_vec(), 0);
    bad_ttl.ttl_ms = 0;
    let err = cache
        .get_or_load(&request, move || Ok(bad_ttl))
        .unwrap_err();
    assert_eq!(err.code(), "invalid_input");

    // Policy violation from the loader's SetRequest.
    let err = cache
        .get_or_load(&request, || {
            let mut req = SetRequest::new("ns", KeySpec::raw("k"), b"v".to_vec(), 100);
            req.persistence = Persistence::Disk;
            req.provenance.sensitivity = Sensitivity::Restricted;
            Ok(req)
        })
        .unwrap_err();
    assert_eq!(err.code(), "policy_violation");

    // Storage failure from the loader's SetRequest.
    disk.fail_save.store(true, Ordering::SeqCst);
    let err = cache
        .get_or_load(&request, || {
            Ok(SetRequest::new("ns", KeySpec::raw("k"), b"v".to_vec(), 100))
        })
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(cache.get(&request).unwrap().state, GetState::Miss);
    disk.clear_failures();
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 4);
    assert_eq!(stats.core.load_errors, 4);
    assert_eq!(stats.core.sets, 0);
    assert_eq!(stats.core.l1_entries, 0);
    assert_eq!(stats.core.disk_errors, 1);

    // The slot is free and a valid loader succeeds.
    let got = cache
        .get_or_load(&request, || {
            Ok(SetRequest::new(
                "ns",
                KeySpec::raw("k"),
                b"ok".to_vec(),
                100,
            ))
        })
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"ok");
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 5);
    assert_eq!(stats.core.load_errors, 4);
    assert_eq!(stats.core.sets, 1);
}

#[test]
fn concurrent_callers_on_the_same_key_coalesce_into_one_load() {
    const THREADS: usize = 8;
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = Arc::new(open_cache(&disk, Policy::default(), &clock));
    let start = Arc::new(Barrier::new(THREADS));
    let invocations = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let cache = cache.clone();
        let start = start.clone();
        let invocations = invocations.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            let request = GetRequest::new("tenant:acme", KeySpec::raw("expensive"));
            cache.get_or_load(&request, move || {
                let invocation = invocations.fetch_add(1, Ordering::SeqCst);
                if invocation == 0 {
                    // Hold the flight open so every other caller attaches first.
                    thread::sleep(Duration::from_millis(100));
                    Ok(SetRequest::new(
                        "tenant:acme",
                        KeySpec::raw("expensive"),
                        b"computed".to_vec(),
                        60_000,
                    ))
                } else {
                    // Must never run: only one loader invocation is allowed.
                    Ok(SetRequest::new(
                        "tenant:acme",
                        KeySpec::raw("expensive"),
                        b"duplicate".to_vec(),
                        60_000,
                    ))
                }
            })
        }));
    }

    let mut versions = HashSet::new();
    let mut values = HashSet::new();
    for handle in handles {
        let got = handle
            .join()
            .expect("worker thread panicked")
            .expect("get_or_load succeeded");
        assert_eq!(got.state, GetState::Fresh);
        let entry = got.entry.expect("fresh entry");
        versions.insert(entry.meta.version);
        values.insert(entry.value);
    }

    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert_eq!(values, HashSet::from([b"computed".to_vec()]));
    assert_eq!(versions.len(), 1, "all callers observe the same version");

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 1);
    assert_eq!(stats.core.load_coalesced, THREADS as u64 - 1);
    assert_eq!(stats.core.load_errors, 0);
    assert_eq!(stats.core.sets, 1);
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(stats.core.l1_bytes, 8);
    assert_eq!(disk.entry_count(), 1);
    assert_eq!(
        disk.stored(
            "tenant:acme",
            &common::disk_id_for("tenant:acme", &KeySpec::raw("expensive"))
        )
        .unwrap()
        .entry
        .value,
        b"computed"
    );
}

#[test]
fn different_keys_run_loaders_independently() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = Arc::new(open_cache(&disk, Policy::default(), &clock));
    let start = Arc::new(Barrier::new(2));
    let entered = Arc::new(AtomicUsize::new(0));
    let invocations = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for key in ["a", "b"] {
        let cache = cache.clone();
        let start = start.clone();
        let entered = entered.clone();
        let invocations = invocations.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            let request = GetRequest::new("ns", KeySpec::raw(key));
            cache.get_or_load(&request, move || {
                invocations.fetch_add(1, Ordering::SeqCst);
                entered.fetch_add(1, Ordering::SeqCst);
                // Both loaders must be running at the same time; a shared
                // single-flight slot for different keys would deadlock here
                // until the timeout.
                let overlap = wait_until(WAIT_TIMEOUT, || entered.load(Ordering::SeqCst) == 2);
                assert!(
                    overlap,
                    "loaders for different keys should not block each other"
                );
                Ok(SetRequest::new(
                    "ns",
                    KeySpec::raw(key),
                    key.as_bytes().to_vec(),
                    1_000,
                ))
            })
        }));
    }

    let mut values = HashSet::new();
    for handle in handles {
        let got = handle
            .join()
            .expect("worker thread panicked")
            .expect("get_or_load succeeded");
        assert_eq!(got.state, GetState::Fresh);
        values.insert(got.entry.unwrap().value);
    }
    assert_eq!(values, HashSet::from([b"a".to_vec(), b"b".to_vec()]));
    assert_eq!(invocations.load(Ordering::SeqCst), 2);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 2);
    assert_eq!(stats.core.load_coalesced, 0);
    assert_eq!(stats.core.load_errors, 0);
    assert_eq!(stats.core.sets, 2);
    assert_eq!(disk.entry_count(), 2);
}

#[test]
fn same_key_in_different_namespaces_does_not_coalesce() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = Arc::new(open_cache(&disk, Policy::default(), &clock));
    let start = Arc::new(Barrier::new(2));
    let entered = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for namespace in ["ns-a", "ns-b"] {
        let cache = cache.clone();
        let start = start.clone();
        let entered = entered.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            let request = GetRequest::new(namespace, KeySpec::raw("same-key"));
            cache.get_or_load(&request, move || {
                entered.fetch_add(1, Ordering::SeqCst);
                assert!(wait_until(WAIT_TIMEOUT, || entered.load(Ordering::SeqCst) == 2));
                Ok(SetRequest::new(
                    namespace,
                    KeySpec::raw("same-key"),
                    namespace.as_bytes().to_vec(),
                    1_000,
                ))
            })
        }));
    }
    for handle in handles {
        let got = handle.join().expect("worker thread").expect("get_or_load");
        assert_eq!(got.state, GetState::Fresh);
    }
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 2);
    assert_eq!(stats.core.load_coalesced, 0);
    assert_eq!(stats.core.sets, 2);
    assert_eq!(disk.entry_count(), 2);
}

#[test]
fn loader_error_wakes_waiters_that_retry_and_succeed() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = Arc::new(open_cache(&disk, Policy::default(), &clock));
    let start = Arc::new(Barrier::new(2));
    let invocations = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..2 {
        let cache = cache.clone();
        let start = start.clone();
        let invocations = invocations.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            let request = GetRequest::new("ns", KeySpec::raw("k"));
            cache.get_or_load(&request, move || {
                let invocation = invocations.fetch_add(1, Ordering::SeqCst);
                if invocation == 0 {
                    thread::sleep(Duration::from_millis(100));
                    Err(CacheError::Internal("loader boom".to_string()))
                } else {
                    Ok(SetRequest::new(
                        "ns",
                        KeySpec::raw("k"),
                        b"recovered".to_vec(),
                        1_000,
                    ))
                }
            })
        }));
    }

    let mut errors = 0;
    let mut hits = 0;
    for handle in handles {
        match handle.join().expect("worker thread panicked") {
            Ok(got) => {
                assert_eq!(got.state, GetState::Fresh);
                assert_eq!(got.entry.unwrap().value, b"recovered");
                hits += 1;
            }
            Err(err) => {
                assert_eq!(err.code(), "internal");
                assert_eq!(err.message(), "loader boom");
                errors += 1;
            }
        }
    }
    assert_eq!(hits, 1, "the waiter retries and succeeds");
    assert_eq!(errors, 1, "the leader receives the loader error");
    assert_eq!(invocations.load(Ordering::SeqCst), 2);

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 2);
    // Both callers returned outcomes from their own loader invocations.
    assert_eq!(stats.core.load_coalesced, 0);
    assert_eq!(stats.core.load_errors, 1);
    assert_eq!(stats.core.sets, 1);
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(disk.entry_count(), 1);
}

#[test]
fn panicking_loader_releases_waiters_and_the_flight_slot() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = Arc::new(open_cache(&disk, Policy::default(), &clock));
    let start = Arc::new(Barrier::new(2));
    let invocations = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..2 {
        let cache = cache.clone();
        let start = start.clone();
        let invocations = invocations.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            let request = GetRequest::new("ns", KeySpec::raw("k"));
            cache.get_or_load(&request, move || {
                let invocation = invocations.fetch_add(1, Ordering::SeqCst);
                if invocation == 0 {
                    thread::sleep(Duration::from_millis(100));
                    panic!("loader exploded");
                }
                Ok(SetRequest::new(
                    "ns",
                    KeySpec::raw("k"),
                    b"after panic".to_vec(),
                    1_000,
                ))
            })
        }));
    }

    let mut panics = 0;
    let mut successes = 0;
    for handle in handles {
        match handle.join() {
            Ok(Ok(got)) => {
                assert_eq!(got.state, GetState::Fresh);
                assert_eq!(got.entry.unwrap().value, b"after panic");
                successes += 1;
            }
            Ok(Err(err)) => panic!("unexpected error result: {err}"),
            Err(_) => panics += 1,
        }
    }
    assert_eq!(panics, 1, "the leader thread panics");
    assert_eq!(successes, 1, "the waiter is released and loads the value");
    assert_eq!(invocations.load(Ordering::SeqCst), 2);

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 2);
    assert_eq!(stats.core.load_coalesced, 0); // waiter ran its own loader on retry
    assert_eq!(stats.core.load_errors, 0); // a panic is not a returned error
    assert_eq!(stats.core.sets, 1);
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(disk.entry_count(), 1);

    // The slot was cleaned up: a new call hits the cached value and does not
    // invoke its loader.
    let got = cache
        .get_or_load(&GetRequest::new("ns", KeySpec::raw("k")), || {
            panic!("loader must not run when the cache already has the value")
        })
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"after panic");
}

#[test]
fn waiter_retry_after_error_can_surface_its_own_error() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = Arc::new(open_cache(&disk, Policy::default(), &clock));
    let start = Arc::new(Barrier::new(2));
    let invocations = Arc::new(AtomicUsize::new(0));

    // Every loader fails: the leader gets its error, the woken waiter retries,
    // becomes a leader itself, and gets the error from its own loader.
    let mut handles = Vec::new();
    for index in 0..2 {
        let cache = cache.clone();
        let start = start.clone();
        let invocations = invocations.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            let request = GetRequest::new("ns", KeySpec::raw("k"));
            let result = cache.get_or_load(&request, move || {
                let invocation = invocations.fetch_add(1, Ordering::SeqCst);
                if invocation == 0 {
                    thread::sleep(Duration::from_millis(100));
                }
                Err(CacheError::Internal(format!("failure from loader {index}")))
            });
            let err = result.expect_err("every loader fails");
            assert_eq!(err.code(), "internal");
            err.message().to_string()
        }));
    }

    let mut messages = HashSet::new();
    for handle in handles {
        messages.insert(handle.join().expect("worker thread"));
    }
    assert_eq!(messages.len(), 2, "both callers see their own loader error");
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.load_attempts, 2);
    assert_eq!(stats.core.load_coalesced, 0);
    assert_eq!(stats.core.load_errors, 2);
    assert_eq!(stats.core.sets, 0);
    assert_eq!(disk.entry_count(), 0);
}

struct CountingDisk {
    inner: Arc<FakeDisk>,
    loads: AtomicUsize,
}

impl agentcache_core::DiskStore for CountingDisk {
    fn load(&self, ns: &str, id: &str) -> Result<Option<agentcache_core::StoredEntry>, CacheError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        self.inner.load(ns, id)
    }
    fn save(&self, s: &agentcache_core::StoredEntry) -> Result<(), CacheError> {
        self.inner.save(s)
    }
    fn delete(&self, ns: &str, id: &str) -> Result<bool, CacheError> {
        self.inner.delete(ns, id)
    }
    fn load_generations(&self) -> Result<Vec<agentcache_core::GenerationRecord>, CacheError> {
        self.inner.load_generations()
    }
    fn save_generation(&self, r: &agentcache_core::GenerationRecord) -> Result<(), CacheError> {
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
    fn stats(&self) -> Result<agentcache_core::DiskStats, CacheError> {
        self.inner.stats()
    }
}

#[test]
fn sixteen_concurrent_failing_loaders_bound_attempts_loads_and_wall_time() {
    const CALLERS: usize = 16;
    let inner = Arc::new(FakeDisk::new());
    let counting = Arc::new(CountingDisk {
        inner,
        loads: AtomicUsize::new(0),
    });
    let clock = Arc::new(ManualClock::new(1_000));
    let mut policy = Policy::default();
    policy.limits.max_memory_bytes = 0; // force every lookup to consult disk
    let cache =
        Arc::new(agentcache_core::HybridCache::open(counting.clone(), policy, clock).unwrap());
    let start = Arc::new(Barrier::new(CALLERS));
    let invocations = Arc::new(AtomicUsize::new(0));

    let begin = std::time::Instant::now();
    let mut handles = Vec::new();
    for _ in 0..CALLERS {
        let cache = cache.clone();
        let start = start.clone();
        let invocations = invocations.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            cache.get_or_load(&GetRequest::new("ns", KeySpec::raw("outage")), move || {
                invocations.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(30));
                Err(CacheError::Storage("origin unavailable".to_string()))
            })
        }));
    }

    for handle in handles {
        let err = handle
            .join()
            .expect("worker did not panic")
            .expect_err("every loader fails");
        assert_eq!(err.code(), "storage_error");
        assert_eq!(err.message(), "origin unavailable");
    }
    let wall = begin.elapsed();

    let stats = cache.stats().unwrap();
    assert!(
        stats.core.load_attempts <= 4,
        "expected at most 4 loader invocations, got {}",
        stats.core.load_attempts
    );
    assert_eq!(
        invocations.load(Ordering::SeqCst) as u64,
        stats.core.load_attempts
    );
    assert_eq!(stats.core.load_errors, stats.core.load_attempts);
    assert_eq!(stats.core.load_coalesced, 0);
    let disk_loads = counting.loads.load(Ordering::SeqCst);
    assert!(
        disk_loads <= 4 * CALLERS,
        "disk loads {disk_loads} should be O(N) (<= {})",
        4 * CALLERS
    );
    assert!(
        wall < Duration::from_secs(3),
        "wall time {wall:?} exceeded bounded budget"
    );
}

#[test]
fn eight_concurrent_memory_only_loaders_share_one_value_and_version() {
    const CALLERS: usize = 8;
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let mut policy = Policy::default();
    policy.limits.max_memory_bytes = 64; // small L1 budget; 16-byte value fits
    let cache = Arc::new(open_cache(&disk, policy, &clock));
    let start = Arc::new(Barrier::new(CALLERS));
    let invocations = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for _ in 0..CALLERS {
        let cache = cache.clone();
        let start = start.clone();
        let invocations = invocations.clone();
        handles.push(thread::spawn(move || {
            start.wait();
            cache.get_or_load(&GetRequest::new("ns", KeySpec::raw("tok")), move || {
                let n = invocations.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(100));
                let mut req = SetRequest::new(
                    "ns",
                    KeySpec::raw("tok"),
                    format!("token-{n}").into_bytes(),
                    60_000,
                );
                req.persistence = Persistence::MemoryOnly;
                Ok(req)
            })
        }));
    }

    let mut values = HashSet::new();
    let mut versions = HashSet::new();
    for handle in handles {
        let got = handle.join().unwrap().unwrap();
        assert_eq!(got.state, GetState::Fresh);
        let entry = got.entry.unwrap();
        values.insert(entry.value);
        versions.insert(entry.meta.version);
    }
    assert_eq!(values.len(), 1);
    assert_eq!(versions.len(), 1);
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    assert_eq!(disk.entry_count(), 0);

    let stats = cache.stats().unwrap().core;
    assert_eq!(stats.load_attempts, 1);
    assert_eq!(stats.load_coalesced, (CALLERS - 1) as u64);
    assert_eq!(stats.load_errors, 0);
    assert_eq!(stats.memory_only_sets, 1);
}

#[test]
fn reentrant_same_thread_get_or_load_fails_fast_and_key_stays_usable() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    let req = GetRequest::new("ns", KeySpec::raw("reentrant"));

    // Propagating inner re-entrant error returns InvalidInput immediately.
    let start = std::time::Instant::now();
    let err = cache
        .get_or_load(&req, || {
            let inner = cache.get_or_load(&req, || {
                Ok(SetRequest::new(
                    "ns",
                    KeySpec::raw("reentrant"),
                    b"inner".to_vec(),
                    1_000,
                ))
            })?;
            let value = inner.entry.unwrap().value;
            Ok(SetRequest::new(
                "ns",
                KeySpec::raw("reentrant"),
                value,
                1_000,
            ))
        })
        .unwrap_err();
    let elapsed = start.elapsed();
    assert_eq!(err.code(), "invalid_input");
    assert!(
        elapsed < Duration::from_millis(500),
        "re-entrant failure took {elapsed:?}"
    );

    // Key is not permanently wedged: a later normal call succeeds.
    let got = cache
        .get_or_load(&req, || {
            Ok(SetRequest::new(
                "ns",
                KeySpec::raw("reentrant"),
                b"after-reentrant".to_vec(),
                1_000,
            ))
        })
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"after-reentrant");

    // A loader that catches the inner re-entrant error can also complete.
    let other_req = GetRequest::new("ns", KeySpec::raw("recover-in-loader"));
    let got2 = cache
        .get_or_load(&other_req, || {
            let inner = cache.get_or_load(&other_req, || {
                Ok(SetRequest::new(
                    "ns",
                    KeySpec::raw("recover-in-loader"),
                    b"never".to_vec(),
                    1_000,
                ))
            });
            assert_eq!(inner.unwrap_err().code(), "invalid_input");
            Ok(SetRequest::new(
                "ns",
                KeySpec::raw("recover-in-loader"),
                b"outer-value".to_vec(),
                1_000,
            ))
        })
        .unwrap();
    assert_eq!(got2.entry.unwrap().value, b"outer-value");
}
