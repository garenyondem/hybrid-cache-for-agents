mod common;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use agentcache_core::{
    sha256_hex, CacheError, CoreStats, DeleteRequest, GetRequest, GetState, InvalidateRequest,
    KeySpec, Limits, Persistence, Policy, Provenance, Sensitivity, SetRequest, SystemClock, Trust,
};
use common::{disk_id_for, open_cache, FakeDisk, ManualClock};

fn raw(key: &str) -> KeySpec {
    KeySpec::raw(key)
}

#[test]
fn raw_set_and_get_roundtrip() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let mut req = SetRequest::new("tenant:acme", raw("greeting"), b"hello".to_vec(), 100);
    req.content_type = "text/plain".to_string();
    req.tags = vec![
        "b".to_string(),
        "a".to_string(),
        "b".to_string(),
        "a".to_string(),
    ];
    req.subjects = vec!["user:1".to_string(), "user:1".to_string()];
    req.provenance = Provenance {
        source: Some("unit-test".to_string()),
        producer: Some("agent".to_string()),
        uri: Some("https://example.test/value".to_string()),
        retrieved_at_ms: Some(900),
        trust: Trust::Trusted,
        sensitivity: Sensitivity::Internal,
    };

    let result = cache.set(&req).unwrap();
    assert!(result.stored);
    assert!(result.persisted);
    let meta = &result.entry;
    assert_eq!(meta.content_type, "text/plain");
    assert_eq!(meta.size_bytes, 5);
    assert_eq!(meta.created_at_ms, 1_000);
    assert_eq!(meta.fresh_until_ms, 1_100);
    assert_eq!(meta.stale_until_ms, None);
    assert_eq!(meta.version.len(), 32);
    assert!(meta.version.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(meta.checksum, sha256_hex(b"hello"));
    assert_eq!(meta.tags, vec!["b".to_string(), "a".to_string()]);
    assert_eq!(meta.subjects, vec!["user:1".to_string()]);
    assert_eq!(meta.provenance, req.provenance);
    assert!(meta.persisted);
    assert_eq!(meta.namespace_generation, 0);
    assert_eq!(meta.tag_generations.len(), 2);
    assert_eq!(meta.tag_generations.get("a"), Some(&0));
    assert_eq!(meta.tag_generations.get("b"), Some(&0));
    assert_eq!(meta.subject_generations.len(), 1);
    assert_eq!(meta.subject_generations.get("user:1"), Some(&0));

    // Stored on disk with routing metadata and plaintext value.
    let resolved = req.key.resolve().unwrap();
    let disk_id = resolved.disk_id(&req.namespace).unwrap();
    let stored = disk
        .stored(&req.namespace, &disk_id)
        .expect("entry is stored on disk");
    assert_eq!(stored.disk_id, disk_id);
    assert_eq!(stored.namespace, "tenant:acme");
    assert_eq!(stored.key_hash, resolved.key_hash);
    assert_eq!(stored.entry.value, b"hello");
    assert_eq!(stored.entry.meta, *meta);
    assert_eq!(disk.entry_count(), 1);

    // Fresh read returns the same entry.
    let got = cache
        .get(&GetRequest::new("tenant:acme", raw("greeting")))
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert!(got.is_hit());
    let entry = got.entry.expect("fresh hit has an entry");
    assert_eq!(entry.value, b"hello");
    assert_eq!(entry.meta, *meta);

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.gets, 1);
    assert_eq!(stats.core.fresh_hits, 1);
    assert_eq!(stats.core.stale_hits, 0);
    assert_eq!(stats.core.misses, 0);
    assert_eq!(stats.core.l1_hits, 1);
    assert_eq!(stats.core.disk_loads, 0);
    assert_eq!(stats.core.sets, 1);
    assert_eq!(stats.core.persisted_sets, 1);
    assert_eq!(stats.core.memory_only_sets, 0);
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(stats.core.l1_bytes, 5);
    assert_eq!(stats.disk.entries, 1);
    assert_eq!(stats.disk.bytes, 5);
    assert_eq!(stats.disk.engine, "sqlite");
}

#[test]
fn set_generates_a_new_version_each_time() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    let req = SetRequest::new("ns", raw("k"), b"one".to_vec(), 100);
    let first = cache.set(&req).unwrap();
    let second = cache.set(&req).unwrap();
    assert_ne!(first.entry.version, second.entry.version);
    assert_eq!(first.entry.version.len(), 32);
    assert_eq!(second.entry.version.len(), 32);
}

#[test]
fn canonical_keys_roundtrip_and_validate() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let spec = KeySpec::canonical(
        "prompt:v1",
        serde_json::json!({"model": "m", "input": "hi"}),
    );
    let set = SetRequest::new("ns", spec.clone(), b"answer".to_vec(), 100);
    let result = cache.set(&set).unwrap();
    assert!(result.persisted);

    // Same components in a different textual order resolve to the same key.
    let reordered = KeySpec::canonical(
        "prompt:v1",
        serde_json::json!({"input": "hi", "model": "m"}),
    );
    let got = cache.get(&GetRequest::new("ns", reordered)).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"answer");

    // Different components miss.
    let other = KeySpec::canonical(
        "prompt:v1",
        serde_json::json!({"model": "m", "input": "bye"}),
    );
    assert_eq!(
        cache.get(&GetRequest::new("ns", other)).unwrap().state,
        GetState::Miss
    );

    // A raw key that spells the resolved canonical key does not collide.
    let resolved = spec.resolve().unwrap();
    let spoof = cache
        .get(&GetRequest::new("ns", raw(&resolved.resolved_key)))
        .unwrap();
    assert_eq!(spoof.state, GetState::Miss);

    // Disk row uses the canonical resolved identity.
    let disk_id = resolved.disk_id("ns").unwrap();
    let stored = disk
        .stored("ns", &disk_id)
        .expect("stored under canonical disk id");
    assert_eq!(stored.key_hash, resolved.key_hash);
    assert_eq!(disk.entry_count(), 1);

    // Invalid request key and namespace are rejected before touching the cache.
    let bad = cache.get(&GetRequest::new("ns", raw(""))).unwrap_err();
    assert_eq!(bad.code(), "invalid_input");
    let bad = cache.get(&GetRequest::new("bad ns", raw("k"))).unwrap_err();
    assert_eq!(bad.code(), "invalid_input");
    let bad = cache
        .get(&GetRequest::new(
            "ns",
            KeySpec::canonical("bad schema", serde_json::json!(1)),
        ))
        .unwrap_err();
    assert_eq!(bad.code(), "invalid_input");
    let too_large_components =
        KeySpec::canonical("s", serde_json::Value::String("x".repeat(64 * 1024)));
    let bad = cache
        .get(&GetRequest::new("ns", too_large_components))
        .unwrap_err();
    assert_eq!(bad.code(), "too_large");
}

#[test]
fn fresh_stale_and_expiry_windows() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let mut req = SetRequest::new("ns", raw("k"), b"value".to_vec(), 100);
    req.stale_ms = 50;
    let meta = cache.set(&req).unwrap().entry;
    assert_eq!(meta.fresh_until_ms, 1_100);
    assert_eq!(meta.stale_until_ms, Some(1_150));

    clock.set(1_099);
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"value");

    // At fresh_until the entry is stale; a default get treats it as a miss.
    clock.set(1_100);
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Miss);
    assert!(got.entry.is_none());

    // allow_stale returns the stale entry.
    let got = cache
        .get(&GetRequest::new("ns", raw("k")).with_allow_stale(true))
        .unwrap();
    assert_eq!(got.state, GetState::Stale);
    assert_eq!(got.entry.unwrap().value, b"value");

    clock.set(1_149);
    let got = cache
        .get(&GetRequest::new("ns", raw("k")).with_allow_stale(true))
        .unwrap();
    assert_eq!(got.state, GetState::Stale);

    // At stale_until the entry is expired even when stale is allowed.
    clock.set(1_150);
    let got = cache
        .get(&GetRequest::new("ns", raw("k")).with_allow_stale(true))
        .unwrap();
    assert_eq!(got.state, GetState::Miss);

    // Reading through disk (L1 disabled) follows the same rules.
    let disk_only = open_cache(
        &disk,
        Policy {
            limits: Limits {
                max_memory_bytes: 0,
                ..Limits::default()
            },
            encryption_enabled: false,
        },
        &clock,
    );
    clock.set(1_000);
    disk_only.set(&req).unwrap();

    clock.set(1_099);
    assert_eq!(
        disk_only
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    clock.set(1_100);
    assert_eq!(
        disk_only
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .state,
        GetState::Miss
    );
    let got = disk_only
        .get(&GetRequest::new("ns", raw("k")).with_allow_stale(true))
        .unwrap();
    assert_eq!(got.state, GetState::Stale);
    clock.set(1_150);
    assert_eq!(
        disk_only
            .get(&GetRequest::new("ns", raw("k")).with_allow_stale(true))
            .unwrap()
            .state,
        GetState::Miss
    );
    let stats = disk_only.stats().unwrap();
    assert_eq!(stats.core.l1_entries, 0);
    assert_eq!(stats.core.l1_hits, 0);
    // Loads at 1_099 (fresh), 1_100 (stale not allowed), 1_100 (stale allowed), 1_150 (expired).
    assert_eq!(stats.core.disk_loads, 4);
    assert_eq!(stats.core.fresh_hits, 1);
    assert_eq!(stats.core.stale_hits, 1);
    assert_eq!(stats.core.misses, 2);
    assert_eq!(stats.core.gets, 4);
}

#[test]
fn entry_without_stale_window_cannot_be_served_stale() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    let meta = cache
        .set(&SetRequest::new("ns", raw("k"), b"v".to_vec(), 100))
        .unwrap()
        .entry;
    assert_eq!(meta.stale_until_ms, None);
    clock.set(1_100);
    let got = cache
        .get(&GetRequest::new("ns", raw("k")).with_allow_stale(true))
        .unwrap();
    assert_eq!(got.state, GetState::Miss);
}

fn small_policy() -> Policy {
    Policy {
        limits: Limits {
            max_entry_bytes: 8,
            max_ttl_ms: 1_000,
            max_stale_ms: 200,
            max_memory_bytes: 1_000,
            max_tags: 2,
            max_subjects: 2,
        },
        encryption_enabled: false,
    }
}

#[test]
fn ttl_stale_size_tags_subjects_and_provenance_validation() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let cache = open_cache(&disk, small_policy(), &clock);
    let base = || SetRequest::new("ns", raw("k"), b"12345678".to_vec(), 100);

    // TTL bounds.
    let mut req = base();
    req.ttl_ms = 0;
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.ttl_ms = 1_001;
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.ttl_ms = 1_000;
    assert!(cache.set(&req).unwrap().persisted);

    // Stale bounds.
    let mut req = base();
    req.ttl_ms = 1_000;
    req.stale_ms = 201;
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.stale_ms = 200;
    let result = cache.set(&req).unwrap();
    assert_eq!(result.entry.fresh_until_ms, 11_000);
    assert_eq!(result.entry.stale_until_ms, Some(11_200));

    // Value size.
    let mut req = base();
    req.value = vec![b'x'; 9];
    assert_eq!(cache.set(&req).unwrap_err().code(), "too_large");
    req.value = vec![b'x'; 8];
    assert!(cache.set(&req).is_ok());

    // Tags.
    let mut req = base();
    req.tags = vec!["a".into(), "b".into(), "c".into()];
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.tags = vec!["a".into(), "bad tag".into()];
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.tags = vec!["a".into(), "".into()];
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.tags = vec!["a".into(), "a".into()]; // duplicates dedup before limit issues
    let result = cache.set(&req).unwrap();
    assert_eq!(result.entry.tags, vec!["a".to_string()]);

    // Subjects.
    let mut req = base();
    req.subjects = vec!["a".into(), "b".into(), "c".into()];
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.subjects = vec!["ok".into(), "line\nbreak".into()];
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.subjects = vec!["ok".into(), "".into()];
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.subjects = vec!["ok".into(), "ok".into()];
    let result = cache.set(&req).unwrap();
    assert_eq!(result.entry.subjects, vec!["ok".to_string()]);

    // Provenance bounds.
    let mut req = base();
    req.provenance.source = Some("s".repeat(257));
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.provenance.source = Some("s".repeat(256));
    req.provenance.producer = Some("p".repeat(129));
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.provenance.producer = Some("p".repeat(128));
    req.provenance.uri = Some("u".repeat(513));
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    req.provenance.uri = Some("u".repeat(512));
    assert!(cache.set(&req).is_ok());

    // Content type and namespace.
    let mut req = base();
    req.content_type = String::new();
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");
    let mut req = base();
    req.namespace = "trailing/".into();
    assert_eq!(cache.set(&req).unwrap_err().code(), "invalid_input");

    // Failed validation never touched the cache.
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.sets, 6);
    assert_eq!(stats.core.persisted_sets, 6);
}

#[test]
fn timestamp_overflow_is_checked() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(u64::MAX - 5));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let mut req = SetRequest::new("ns", raw("k"), b"v".to_vec(), 10);
    let err = cache.set(&req).unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(err.message().contains("overflow"));

    // Fresh window fits, stale window overflows.
    clock.set(u64::MAX - 15);
    req.ttl_ms = 10;
    req.stale_ms = 10;
    let err = cache.set(&req).unwrap_err();
    assert_eq!(err.code(), "invalid_input");
    assert!(err.message().contains("overflow"));

    // Exactly reaching u64::MAX is allowed.
    req.stale_ms = 5;
    let result = cache.set(&req).unwrap();
    assert_eq!(result.entry.fresh_until_ms, u64::MAX - 5);
    assert_eq!(result.entry.stale_until_ms, Some(u64::MAX));
    assert_eq!(disk.entry_count(), 1);
}

#[test]
fn persistence_decision_auto_memory_disk_and_policy_error() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    // MemoryOnly never writes to disk.
    let mut req = SetRequest::new("ns", raw("mem"), b"m".to_vec(), 100);
    req.persistence = Persistence::MemoryOnly;
    let result = cache.set(&req).unwrap();
    assert!(!result.persisted);
    assert!(!result.entry.persisted);
    assert_eq!(disk.entry_count(), 0);
    let got = cache.get(&GetRequest::new("ns", raw("mem"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"m");

    // Auto with non-restricted sensitivity persists to disk.
    for sensitivity in [
        Sensitivity::Public,
        Sensitivity::Internal,
        Sensitivity::Confidential,
    ] {
        let mut req = SetRequest::new("ns", raw("auto"), b"a".to_vec(), 100);
        req.provenance.sensitivity = sensitivity;
        let result = cache.set(&req).unwrap();
        assert!(result.persisted, "sensitivity {sensitivity:?}");
        assert!(result.entry.persisted);
        assert_eq!(
            disk.stored("ns", &disk_id_for("ns", &raw("auto")))
                .unwrap()
                .entry
                .value,
            b"a"
        );
    }
    assert_eq!(disk.entry_count(), 1);

    // Auto + restricted + encryption disabled -> memory only.
    let mut req = SetRequest::new("ns", raw("restricted-auto"), b"r".to_vec(), 100);
    req.provenance.sensitivity = Sensitivity::Restricted;
    let result = cache.set(&req).unwrap();
    assert!(!result.persisted);
    assert!(!result.entry.persisted);
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("restricted-auto"))));
    let got = cache
        .get(&GetRequest::new("ns", raw("restricted-auto")))
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);

    // Disk + restricted + encryption disabled -> PolicyViolation, nothing stored.
    let mut req = SetRequest::new("ns", raw("restricted-disk"), b"r".to_vec(), 100);
    req.provenance.sensitivity = Sensitivity::Restricted;
    req.persistence = Persistence::Disk;
    let err = cache.set(&req).unwrap_err();
    assert_eq!(err.code(), "policy_violation");
    assert_eq!(
        cache
            .get(&GetRequest::new("ns", raw("restricted-disk")))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert_eq!(disk.entry_count(), 1);

    // Disk + confidential + encryption disabled -> disk.
    let mut req = SetRequest::new("ns", raw("confidential-disk"), b"c".to_vec(), 100);
    req.provenance.sensitivity = Sensitivity::Confidential;
    req.persistence = Persistence::Disk;
    assert!(cache.set(&req).unwrap().persisted);
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("confidential-disk"))));

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.persisted_sets, 4); // three Auto sensitivities + confidential Disk
    assert_eq!(stats.core.memory_only_sets, 2);
    assert_eq!(stats.core.sets, 6);

    // With encryption enabled, restricted entries persist for Auto and Disk.
    let disk2 = Arc::new(FakeDisk::new());
    let encrypted = Policy {
        limits: Limits::default(),
        encryption_enabled: true,
    };
    let cache2 = open_cache(&disk2, encrypted, &clock);
    for (key, persistence) in [
        ("restricted-auto-enc", Persistence::Auto),
        ("restricted-disk-enc", Persistence::Disk),
    ] {
        let mut req = SetRequest::new("ns", raw(key), b"r".to_vec(), 100);
        req.provenance.sensitivity = Sensitivity::Restricted;
        req.persistence = persistence;
        let result = cache2.set(&req).unwrap();
        assert!(result.persisted);
        assert!(result.entry.persisted);
    }
    assert_eq!(disk2.entry_count(), 2);
}

#[test]
fn memory_only_writes_never_write_to_a_failing_disk() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    disk.fail_save.store(true, Ordering::SeqCst);

    let mut req = SetRequest::new("ns", raw("mem"), b"m".to_vec(), 100);
    req.persistence = Persistence::MemoryOnly;
    let result = cache.set(&req).unwrap();
    assert!(!result.persisted);
    assert_eq!(disk.entry_count(), 0);

    // Auto + restricted is also memory only and succeeds while disk writes fail.
    let mut req = SetRequest::new("ns", raw("restricted"), b"r".to_vec(), 100);
    req.provenance.sensitivity = Sensitivity::Restricted;
    let result = cache.set(&req).unwrap();
    assert!(!result.persisted);
    assert_eq!(cache.stats().unwrap().core.disk_errors, 0);

    // A disk-persisted write fails and does not populate L1.
    let err = cache
        .set(&SetRequest::new("ns", raw("disk"), b"d".to_vec(), 100))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(
        cache
            .get(&GetRequest::new("ns", raw("disk")))
            .unwrap()
            .state,
        GetState::Miss
    );
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_errors, 1);
    assert_eq!(stats.core.sets, 2);

    // Memory-only entries are not visible to a new cache instance over the same disk.
    disk.clear_failures();
    clock.set(1_000);
    let other = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(
        other.get(&GetRequest::new("ns", raw("mem"))).unwrap().state,
        GetState::Miss
    );
}

#[test]
fn delete_without_expected_version() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    cache
        .set(&SetRequest::new("ns", raw("k1"), b"one".to_vec(), 100))
        .unwrap();
    cache
        .set(&SetRequest::new("ns", raw("k2"), b"two".to_vec(), 100))
        .unwrap();
    let mut mem = SetRequest::new("ns", raw("mem"), b"m".to_vec(), 100);
    mem.persistence = Persistence::MemoryOnly;
    cache.set(&mem).unwrap();

    // Persisted entry: removed from disk and L1.
    let result = cache.delete(&DeleteRequest::new("ns", raw("k1"))).unwrap();
    assert!(result.deleted);
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("k1"))).unwrap().state,
        GetState::Miss
    );
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("k1"))));
    // Second delete reports no deletion.
    assert!(
        !cache
            .delete(&DeleteRequest::new("ns", raw("k1")))
            .unwrap()
            .deleted
    );

    // Other entries are untouched.
    let got = cache.get(&GetRequest::new("ns", raw("k2"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"two");
    assert_eq!(disk.entry_count(), 1);

    // Memory-only entry exists only in L1, and delete still reports true.
    assert!(
        cache
            .delete(&DeleteRequest::new("ns", raw("mem")))
            .unwrap()
            .deleted
    );
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("mem"))).unwrap().state,
        GetState::Miss
    );
    assert!(
        !cache
            .delete(&DeleteRequest::new("ns", raw("mem")))
            .unwrap()
            .deleted
    );

    // Missing key and invalid namespace.
    assert!(
        !cache
            .delete(&DeleteRequest::new("ns", raw("missing")))
            .unwrap()
            .deleted
    );
    assert_eq!(
        cache
            .delete(&DeleteRequest::new("bad ns", raw("k2")))
            .unwrap_err()
            .code(),
        "invalid_input"
    );
    assert_eq!(cache.stats().unwrap().core.deletes, 2);
}

#[test]
fn delete_with_expected_version_never_deletes_a_newer_version() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let first = cache
        .set(&SetRequest::new("ns", raw("k"), b"v1".to_vec(), 100))
        .unwrap()
        .entry;
    let disk_id = disk_id_for("ns", &raw("k"));

    // Wrong expected version: nothing changes.
    let wrong = cache
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version("0".repeat(32)))
        .unwrap();
    assert!(!wrong.deleted);
    assert_eq!(
        disk.stored("ns", &disk_id).unwrap().entry.meta.version,
        first.version
    );
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().meta.version, first.version);

    // Matching expected version deletes.
    let right = cache
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(first.version.clone()))
        .unwrap();
    assert!(right.deleted);
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("k"))).unwrap().state,
        GetState::Miss
    );
    assert!(!disk.has_entry("ns", &disk_id));
    // Deleting again with the same version reports false (entry is absent).
    assert!(
        !cache
            .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(first.version))
            .unwrap()
            .deleted
    );

    // Overwrite creates a new version; the stale version must not delete it.
    let v1 = cache
        .set(&SetRequest::new("ns", raw("k"), b"v1".to_vec(), 100))
        .unwrap()
        .entry;
    let v2 = cache
        .set(&SetRequest::new("ns", raw("k"), b"v2".to_vec(), 100))
        .unwrap()
        .entry;
    assert_ne!(v1.version, v2.version);
    let stale_delete = cache
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(v1.version.clone()))
        .unwrap();
    assert!(!stale_delete.deleted);
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().meta.version, v2.version);
    assert_eq!(
        disk.stored("ns", &disk_id).unwrap().entry.meta.version,
        v2.version
    );
    let fresh_delete = cache
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(v2.version.clone()))
        .unwrap();
    assert!(fresh_delete.deleted);

    // Memory-only entry: versions are tracked in L1 only.
    let mut mem = SetRequest::new("ns", raw("mem"), b"m1".to_vec(), 100);
    mem.persistence = Persistence::MemoryOnly;
    let mem_entry = cache.set(&mem).unwrap().entry;
    assert_eq!(disk.entry_count(), 0);
    let wrong = cache
        .delete(&DeleteRequest::new("ns", raw("mem")).with_expected_version(v2.version.clone()))
        .unwrap();
    assert!(!wrong.deleted);
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("mem"))).unwrap().state,
        GetState::Fresh
    );
    let right = cache
        .delete(&DeleteRequest::new("ns", raw("mem")).with_expected_version(mem_entry.version))
        .unwrap();
    assert!(right.deleted);
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("mem"))).unwrap().state,
        GetState::Miss
    );

    // A missing entry never deletes with an expected version.
    let missing = cache
        .delete(&DeleteRequest::new("ns", raw("absent")).with_expected_version(v2.version))
        .unwrap();
    assert!(!missing.deleted);
}

#[test]
fn delete_with_expected_version_prefers_current_l1_over_disk() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache_a = open_cache(&disk, Policy::default(), &clock);
    let cache_b = open_cache(&disk, Policy::default(), &clock);

    // cache_b reads v1 into its L1.
    let mut req = SetRequest::new("ns", raw("k"), b"v1".to_vec(), 100);
    req.stale_ms = 50;
    let v1 = cache_a.set(&req).unwrap().entry;
    let got = cache_b.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);

    // cache_b's current L1 version takes precedence: a wrong expected version
    // returns deleted=false without deleting L1 or disk.
    let result = cache_b
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(v1.version.clone()))
        .unwrap();
    assert!(result.deleted, "v1 matches current L1");

    // Repopulate L1 on cache_b with a fresh entry that has a stale window.
    req.value = b"v2".to_vec();
    let v2 = cache_b.set(&req).unwrap().entry;
    // Put an older/different entry directly on disk (bypassing cache_b L1).
    let mut older_disk = disk.stored("ns", &disk_id_for("ns", &raw("k"))).unwrap();
    older_disk.entry.meta.version = "0".repeat(32);
    disk.insert_raw(older_disk);

    // Stale-but-within-window L1 entry still takes precedence over disk.
    clock.set(1_120);
    assert_eq!(
        cache_b.get(&GetRequest::new("ns", raw("k"))).unwrap().state,
        GetState::Miss,
        "stale without allow_stale is a miss"
    );
    assert!(
        !cache_b
            .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(v1.version.clone()))
            .unwrap()
            .deleted,
        "v1 is no longer the current L1 version"
    );
    let deleted_v2 = cache_b
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(v2.version.clone()))
        .unwrap();
    assert!(deleted_v2.deleted, "stale-within-window L1 version matches");
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("k"))));
    assert_eq!(
        cache_b
            .get(&GetRequest::new("ns", raw("k")).with_allow_stale(true))
            .unwrap()
            .state,
        GetState::Miss
    );
}

#[test]
fn read_errors_fail_open_but_serve_l1() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    cache
        .set(&SetRequest::new("ns", raw("k"), b"value".to_vec(), 100))
        .unwrap();

    // L1 still serves when disk reads fail, and the failed disk is not consulted.
    disk.fail_load.store(true, Ordering::SeqCst);
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"value");
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_errors, 0);
    assert_eq!(stats.core.l1_hits, 1);

    // With L1 disabled the disk read error becomes a miss and increments counters.
    let disk_only = open_cache(
        &disk,
        Policy {
            limits: Limits {
                max_memory_bytes: 0,
                ..Limits::default()
            },
            encryption_enabled: false,
        },
        &clock,
    );
    disk.clear_failures();
    disk.fail_load.store(true, Ordering::SeqCst);
    let got = disk_only.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Miss);
    let stats = disk_only.stats().unwrap();
    assert_eq!(stats.core.gets, 1);
    assert_eq!(stats.core.misses, 1);
    assert_eq!(stats.core.disk_errors, 1);
    assert_eq!(stats.core.l1_entries, 0);

    // Once the disk recovers the entry is readable again.
    disk.clear_failures();
    let got = disk_only.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
}

#[test]
fn structurally_mismatched_disk_records_are_deleted_and_missed() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    let set = SetRequest::new("ns", raw("k"), b"value".to_vec(), 100);
    let result = cache.set(&set).unwrap();
    let disk_id = disk_id_for("ns", &raw("k"));
    let base_stored = disk.stored("ns", &disk_id).unwrap();

    let cache_no_l1 = open_cache(
        &disk,
        Policy {
            limits: Limits {
                max_memory_bytes: 0,
                ..Limits::default()
            },
            encryption_enabled: false,
        },
        &clock,
    );

    // Misroute: a record under the requested disk id that claims another disk id.
    let mut wrong_id = base_stored.clone();
    wrong_id.disk_id = "f".repeat(64);
    disk.insert_under("ns", &disk_id, wrong_id);
    assert_eq!(
        cache_no_l1
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert_eq!(cache_no_l1.stats().unwrap().core.disk_errors, 1);
    assert!(
        !disk.has_entry("ns", &disk_id),
        "mismatched disk_id row must be deleted best-effort"
    );

    // Mismatched key hash is also rejected and removed.
    let mut wrong_hash = base_stored.clone();
    wrong_hash.key_hash = "0".repeat(64);
    disk.insert_raw(wrong_hash);
    assert_eq!(
        cache_no_l1
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert_eq!(cache_no_l1.stats().unwrap().core.disk_errors, 2);
    assert!(!disk.has_entry("ns", &disk_id), "bad key_hash row removed");

    // Mismatched namespace is also rejected and removed.
    let mut wrong_ns = base_stored.clone();
    wrong_ns.namespace = "other".to_string();
    disk.insert_under("ns", &disk_id, wrong_ns);
    assert_eq!(
        cache_no_l1
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert_eq!(cache_no_l1.stats().unwrap().core.disk_errors, 3);
    assert!(!disk.has_entry("ns", &disk_id), "bad namespace row removed");

    // Even when best-effort delete fails, get still returns a miss.
    disk.insert_raw(base_stored.clone());
    disk.fail_delete.store(true, Ordering::SeqCst);
    let mut bad_hash = base_stored.clone();
    bad_hash.key_hash = "e".repeat(64);
    disk.insert_raw(bad_hash);
    assert_eq!(
        cache_no_l1
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert!(disk.has_entry("ns", &disk_id));
    disk.clear_failures();

    // A later set and get work normally after mismatch removal.
    cache_no_l1.set(&set).unwrap();
    let got = cache_no_l1.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let got_entry = got.entry.unwrap();
    assert_eq!(got_entry.value, b"value");
    assert_ne!(result.entry.version, got_entry.meta.version);
}

#[test]
fn write_and_delete_errors_fail_closed_without_touching_l1() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let original = cache
        .set(&SetRequest::new("ns", raw("k"), b"old".to_vec(), 100))
        .unwrap()
        .entry;

    // Failing save on a new key: error, nothing in L1.
    disk.fail_save.store(true, Ordering::SeqCst);
    let err = cache
        .set(&SetRequest::new("ns", raw("new"), b"n".to_vec(), 100))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("new"))).unwrap().state,
        GetState::Miss
    );

    // Failing save on an existing key: error, old value remains in L1 and disk.
    let err = cache
        .set(&SetRequest::new("ns", raw("k"), b"newer".to_vec(), 100))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.unwrap();
    assert_eq!(entry.value, b"old");
    assert_eq!(entry.meta.version, original.version);
    assert_eq!(
        disk.stored("ns", &disk_id_for("ns", &raw("k")))
            .unwrap()
            .entry
            .value,
        b"old"
    );
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_errors, 2);
    assert_eq!(stats.core.sets, 1);
    assert_eq!(stats.core.l1_entries, 1);
    disk.clear_failures();

    // Failing delete: error and L1 unchanged.
    disk.fail_delete.store(true, Ordering::SeqCst);
    let err = cache
        .delete(&DeleteRequest::new("ns", raw("k")))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"old");
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("k"))));

    // Failing delete with expected_version: error, L1 unchanged.
    let err = cache
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(original.version.clone()))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    disk.clear_failures();

    // Failing load during expected_version check: consulted only when L1 has
    // no current entry. With L1 disabled, a load failure fails closed.
    let cache_no_l1 = open_cache(
        &disk,
        Policy {
            limits: Limits {
                max_memory_bytes: 0,
                ..Limits::default()
            },
            encryption_enabled: false,
        },
        &clock,
    );
    disk.fail_load.store(true, Ordering::SeqCst);
    let err = cache_no_l1
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(original.version.clone()))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("k"))));
    disk.clear_failures();

    // After recovery the delete succeeds and removes both L1 and disk.
    assert!(
        cache
            .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(original.version))
            .unwrap()
            .deleted
    );
    assert_eq!(cache.stats().unwrap().core.disk_errors, 4);
    assert_eq!(cache_no_l1.stats().unwrap().core.disk_errors, 1);
}

#[test]
fn l1_budget_promotion_and_oversized_entries() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let policy = Policy {
        limits: Limits {
            max_memory_bytes: 10,
            ..Limits::default()
        },
        encryption_enabled: false,
    };
    let cache = open_cache(&disk, policy.clone(), &clock);

    cache
        .set(&SetRequest::new("ns", raw("k1"), b"111111".to_vec(), 100))
        .unwrap();
    cache
        .set(&SetRequest::new("ns", raw("k2"), b"2222".to_vec(), 100))
        .unwrap();
    assert_eq!(cache.stats().unwrap().core.l1_bytes, 10);

    // Touch k1 so k2 becomes the least recently used entry.
    cache.get(&GetRequest::new("ns", raw("k1"))).unwrap();

    // k3 = 5 bytes: total would be 15, so k2 (4 bytes, LRU) is evicted; 6 + 5 = 11 > 10,
    // so k1 (6 bytes) is evicted next; only k3 remains.
    cache
        .set(&SetRequest::new("ns", raw("k3"), b"33333".to_vec(), 100))
        .unwrap();
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(stats.core.l1_bytes, 5);
    assert_eq!(stats.core.l1_evictions, 2);
    assert_eq!(disk.entry_count(), 3);

    // Getting k2 loads it from disk and promotes it. L1: k3 (5) + k2 (4) = 9.
    let got = cache.get(&GetRequest::new("ns", raw("k2"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"2222");
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_loads, 1);
    assert_eq!(stats.core.l1_entries, 2);
    assert_eq!(stats.core.l1_bytes, 9);
    assert_eq!(stats.core.l1_hits, 1); // only the k1 touch above

    // k3 is still cached, so reading it does not touch disk.
    let got = cache.get(&GetRequest::new("ns", raw("k3"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_loads, 1);
    assert_eq!(stats.core.l1_hits, 2);

    // An entry larger than the whole budget is written to disk but never admitted to L1.
    let big = vec![b'x'; 11];
    let result = cache
        .set(&SetRequest::new("ns", raw("big"), big.clone(), 100))
        .unwrap();
    assert!(result.persisted);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.l1_entries, 2);
    assert_eq!(stats.core.l1_bytes, 9);
    for expected_loads in [2, 3] {
        let got = cache.get(&GetRequest::new("ns", raw("big"))).unwrap();
        assert_eq!(got.state, GetState::Fresh);
        assert_eq!(got.entry.unwrap().value, big);
        let stats = cache.stats().unwrap();
        assert_eq!(stats.core.disk_loads, expected_loads);
        assert_eq!(stats.core.l1_entries, 2);
    }

    // An entry exactly equal to the budget is admitted (evicting everything else).
    let exact = vec![b'e'; 10];
    assert!(
        cache
            .set(&SetRequest::new("ns", raw("exact"), exact.clone(), 100))
            .unwrap()
            .persisted
    );
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(stats.core.l1_bytes, 10);
    let got = cache.get(&GetRequest::new("ns", raw("exact"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, exact);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_loads, 3); // exact was served from L1

    // A memory-only entry larger than the L1 budget is rejected with PolicyViolation.
    let mut mem_big = SetRequest::new("ns", raw("mem-big"), vec![b'm'; 11], 100);
    mem_big.persistence = Persistence::MemoryOnly;
    let err = cache.set(&mem_big).unwrap_err();
    assert_eq!(err.code(), "policy_violation");
    assert_eq!(
        cache
            .get(&GetRequest::new("ns", raw("mem-big")))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("mem-big"))));
    assert_eq!(cache.stats().unwrap().core.l1_entries, 1);
}

#[test]
fn replacing_an_entry_with_an_unadmitted_one_removes_the_old_l1_copy() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let policy = Policy {
        limits: Limits {
            max_memory_bytes: 10,
            ..Limits::default()
        },
        encryption_enabled: false,
    };
    let cache = open_cache(&disk, policy, &clock);

    // Small value is admitted to L1.
    let first = cache
        .set(&SetRequest::new("ns", raw("k"), b"small".to_vec(), 100))
        .unwrap()
        .entry;
    assert_eq!(cache.stats().unwrap().core.l1_entries, 1);

    // Overwrite with a value larger than the budget: disk gets the new value,
    // and the old L1 copy must be gone.
    let big = vec![b'B'; 11];
    let second = cache
        .set(&SetRequest::new("ns", raw("k"), big.clone(), 100))
        .unwrap()
        .entry;
    assert!(second.persisted);
    assert_ne!(first.version, second.version);
    assert_eq!(cache.stats().unwrap().core.l1_entries, 0);
    assert_eq!(
        disk.stored("ns", &disk_id_for("ns", &raw("k")))
            .unwrap()
            .entry
            .value,
        big
    );

    // Reads come from disk and return the new value, never the old L1 copy.
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.unwrap();
    assert_eq!(entry.value, big);
    assert_eq!(entry.meta.version, second.version);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_loads, 1);
    assert_eq!(stats.core.l1_entries, 0);

    // Oversized memory-only replacement fails with PolicyViolation and leaves L1 unchanged.
    let mut mem = SetRequest::new("ns", raw("mem"), b"tiny".to_vec(), 100);
    mem.persistence = Persistence::MemoryOnly;
    cache.set(&mem).unwrap();
    assert_eq!(cache.stats().unwrap().core.l1_entries, 1);
    mem.value = vec![b'M'; 11];
    let err = cache.set(&mem).unwrap_err();
    assert_eq!(err.code(), "policy_violation");
    assert_eq!(cache.stats().unwrap().core.l1_entries, 1);
    let still = cache.get(&GetRequest::new("ns", raw("mem"))).unwrap();
    assert_eq!(still.state, GetState::Fresh);
    assert_eq!(still.entry.unwrap().value, b"tiny");
}

#[test]
fn disabled_l1_reads_every_entry_from_disk() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let policy = Policy {
        limits: Limits {
            max_memory_bytes: 0,
            ..Limits::default()
        },
        encryption_enabled: false,
    };
    let cache = open_cache(&disk, policy, &clock);

    let result = cache
        .set(&SetRequest::new("ns", raw("k"), b"value".to_vec(), 100))
        .unwrap();
    assert!(result.persisted);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.l1_entries, 0);
    assert_eq!(stats.core.l1_bytes, 0);
    assert_eq!(stats.core.sets, 1);

    for expected_loads in [1, 2] {
        let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
        assert_eq!(got.state, GetState::Fresh);
        assert_eq!(got.entry.unwrap().value, b"value");
        let stats = cache.stats().unwrap();
        assert_eq!(stats.core.disk_loads, expected_loads);
        assert_eq!(stats.core.l1_hits, 0);
        assert_eq!(stats.core.l1_entries, 0);
        assert_eq!(stats.core.l1_bytes, 0);
    }

    // Memory-only writes are rejected with PolicyViolation when L1 is disabled.
    let mut mem = SetRequest::new("ns", raw("mem"), b"m".to_vec(), 100);
    mem.persistence = Persistence::MemoryOnly;
    let err = cache.set(&mem).unwrap_err();
    assert_eq!(err.code(), "policy_violation");
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("mem"))).unwrap().state,
        GetState::Miss
    );
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.memory_only_sets, 0);
    assert_eq!(stats.core.sets, 1);
    assert_eq!(stats.core.disk_errors, 0);
    assert_eq!(stats.disk.entries, 1);

    // Delete removes the disk row only.
    assert!(
        cache
            .delete(&DeleteRequest::new("ns", raw("k")))
            .unwrap()
            .deleted
    );
    assert_eq!(disk.entry_count(), 0);
}

#[test]
fn prune_removes_expired_and_invalid_entries_from_l1_and_disk() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    // Expires at 1_100.
    cache
        .set(&SetRequest::new("ns", raw("fresh"), b"f".to_vec(), 100))
        .unwrap();
    // Stale 1_100..1_200, expires at 1_200.
    let mut stale = SetRequest::new("ns", raw("stale"), b"s".to_vec(), 100);
    stale.stale_ms = 100;
    cache.set(&stale).unwrap();
    // Expires at 2_000 and tagged "t".
    let mut tagged = SetRequest::new("ns", raw("tagged"), b"t".to_vec(), 1_000);
    tagged.tags = vec!["t".to_string()];
    cache.set(&tagged).unwrap();
    // Expires at 2_000, untagged.
    cache
        .set(&SetRequest::new("ns", raw("long"), b"l".to_vec(), 1_000))
        .unwrap();
    // Memory-only entry that expires at 1_050.
    let mut memory_only = SetRequest::new("ns", raw("mem"), b"m".to_vec(), 50);
    memory_only.persistence = Persistence::MemoryOnly;
    cache.set(&memory_only).unwrap();
    assert_eq!(disk.entry_count(), 4);
    assert_eq!(cache.stats().unwrap().core.l1_entries, 5);

    // Invalidate tag "t" at 1_150, which purges the tagged entry from L1.
    clock.set(1_150);
    let invalidated = cache
        .invalidate_tags(&InvalidateRequest::new("ns", vec!["t".to_string()]))
        .unwrap();
    assert_eq!(invalidated.generations.get("t"), Some(&1));
    assert_eq!(cache.stats().unwrap().core.l1_entries, 4);

    let pruned = cache.prune().unwrap();
    // L1 removes "fresh" (expired) and "mem" (expired); "stale" is still in its
    // stale window and "long" is fresh. "tagged" was already purged.
    assert_eq!(pruned.memory_removed, 2);
    // Disk removes "fresh" only; "stale" is still valid, "tagged" is invalid
    // by generation but not expired by time, and "long" is fresh.
    assert_eq!(pruned.disk_removed, 1);
    assert_eq!(pruned.total_removed(), 3);
    assert_eq!(disk.entry_count(), 3);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.prunes, 1);
    assert_eq!(stats.core.l1_pruned, 2);
    assert_eq!(stats.core.l1_entries, 2);
    assert_eq!(stats.core.l1_bytes, 2);
    assert_eq!(disk.prune_calls(), 1);
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("tagged"))));
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("fresh"))));

    // Stale entry still readable with allow_stale before it expires.
    clock.set(1_199);
    let got = cache
        .get(&GetRequest::new("ns", raw("stale")).with_allow_stale(true))
        .unwrap();
    assert_eq!(got.state, GetState::Stale);
    assert_eq!(cache.prune().unwrap().memory_removed, 0);
    assert_eq!(cache.prune().unwrap().disk_removed, 0);

    // At 1_200 the stale entry expires.
    clock.set(1_200);
    let pruned = cache.prune().unwrap();
    assert_eq!(pruned.memory_removed, 1);
    assert_eq!(pruned.disk_removed, 1);
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("stale"))));

    // At 2_000 the long and tagged entries expire on disk; "long" is removed
    // from L1, while the invalid "tagged" row is removed from disk.
    clock.set(2_000);
    let pruned = cache.prune().unwrap();
    assert_eq!(pruned.memory_removed, 1);
    assert_eq!(pruned.disk_removed, 2);
    assert_eq!(disk.entry_count(), 0);
    assert_eq!(cache.stats().unwrap().core.l1_entries, 0);
    assert_eq!(cache.stats().unwrap().core.l1_bytes, 0);
}

#[test]
fn stats_snapshot_counts_operations() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let initial = cache.stats().unwrap();
    assert_eq!(initial.core, CoreStats::default());
    assert_eq!(initial.disk.entries, 0);
    assert_eq!(initial.disk.engine, "sqlite");

    cache
        .set(&SetRequest::new("ns", raw("k1"), b"aaa".to_vec(), 100))
        .unwrap();
    let mut mem = SetRequest::new("ns", raw("k2"), b"bb".to_vec(), 100);
    mem.persistence = Persistence::MemoryOnly;
    cache.set(&mem).unwrap();
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("k1"))).unwrap().state,
        GetState::Fresh
    );
    assert_eq!(
        cache
            .get(&GetRequest::new("ns", raw("missing")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // At 1_100 both entries are expired; reading k1 removes it from L1 and
    // then misses on the disk entry, which is also expired.
    clock.set(1_100);
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("k1"))).unwrap().state,
        GetState::Miss
    );
    cache
        .invalidate_tags(&InvalidateRequest::new("ns", vec!["t".to_string()]))
        .unwrap();
    cache.erase_subjects("ns", &["s".to_string()]).unwrap();
    let erased = cache.erase_namespace("ns").unwrap();
    assert_eq!(erased.erased_entries, 1);
    let pruned = cache.prune().unwrap();
    assert_eq!(pruned.memory_removed, 0);
    assert_eq!(pruned.disk_removed, 0);

    let stats = cache.stats().unwrap();
    let expected = CoreStats {
        gets: 3,
        fresh_hits: 1,
        stale_hits: 0,
        misses: 2,
        l1_hits: 1,
        disk_loads: 1,
        sets: 2,
        persisted_sets: 1,
        memory_only_sets: 1,
        deletes: 0,
        invalidates: 1,
        tags_invalidated: 1,
        subject_erasures: 1,
        subjects_erased: 1,
        namespace_erasures: 1,
        entries_erased: 1,
        prunes: 1,
        l1_pruned: 0,
        l1_evictions: 0,
        l1_entries: 0,
        l1_bytes: 0,
        disk_errors: 0,
        load_attempts: 0,
        load_coalesced: 0,
        load_errors: 0,
    };
    assert_eq!(stats.core, expected);
    assert_eq!(
        stats.core.gets,
        stats.core.fresh_hits + stats.core.stale_hits + stats.core.misses
    );
    assert_eq!(
        stats.core.sets,
        stats.core.persisted_sets + stats.core.memory_only_sets
    );
    assert_eq!(stats.disk.entries, 0);
    assert_eq!(stats.disk.bytes, 0);
    assert_eq!(stats.disk.reads, 1);
    assert_eq!(stats.disk.deletes, 1);
    assert_eq!(stats.disk.writes, 4); // k1 save + tag + subject + namespace generations

    // Stats failure is reported and counted.
    disk.fail_stats.store(true, Ordering::SeqCst);
    let err = cache.stats().unwrap_err();
    assert_eq!(err.code(), "storage_error");
    disk.clear_failures();
    assert_eq!(cache.stats().unwrap().core.disk_errors, 1);
}

#[test]
fn prune_and_stats_disk_failures_are_reported() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    cache
        .set(&SetRequest::new("ns", raw("k"), b"v".to_vec(), 100))
        .unwrap();
    clock.set(1_200);

    disk.fail_prune.store(true, Ordering::SeqCst);
    let err = cache.prune().unwrap_err();
    assert_eq!(err.code(), "storage_error");
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.prunes, 0);
    assert_eq!(stats.core.l1_pruned, 1); // L1 pruning was applied before the disk failure
    assert_eq!(stats.core.l1_entries, 0);
    assert_eq!(stats.core.disk_errors, 1);
    disk.clear_failures();

    let pruned = cache.prune().unwrap();
    assert_eq!(pruned.memory_removed, 0);
    assert_eq!(pruned.disk_removed, 1);
    assert_eq!(cache.stats().unwrap().core.prunes, 1);
}

#[test]
fn concurrent_memory_only_writes_keep_l1_within_budget() {
    use std::sync::Barrier;
    use std::thread;

    const THREADS: usize = 8;
    const PER_THREAD: usize = 200;
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let policy = Policy {
        limits: Limits {
            max_memory_bytes: 64,
            ..Limits::default()
        },
        encryption_enabled: false,
    };
    let cache = Arc::new(open_cache(&disk, policy, &clock));
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::new();
    for thread_index in 0..THREADS {
        let cache = cache.clone();
        let barrier = barrier.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            for index in 0..PER_THREAD {
                let len = 5 + (index + thread_index) % 9; // 5..=13 bytes
                let key = format!("k-{thread_index}-{index}");
                let mut req = SetRequest::new("ns", raw(&key), vec![b'v'; len], 10_000);
                req.persistence = Persistence::MemoryOnly;
                cache.set(&req).unwrap();

                // Reads exercise LRU updates and eviction concurrently.
                let previous = format!("k-{thread_index}-{}", index.saturating_sub(1));
                let _ = cache.get(&GetRequest::new("ns", raw(&previous)));
                if index % 17 == 0 {
                    let got = cache.get(&GetRequest::new("ns", raw(&key))).unwrap();
                    if let Some(entry) = got.entry {
                        assert_eq!(entry.value.len(), len);
                    }
                }
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread panicked");
    }

    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.sets, (THREADS * PER_THREAD) as u64);
    assert_eq!(stats.core.memory_only_sets, (THREADS * PER_THREAD) as u64);
    assert_eq!(stats.disk.entries, 0);
    assert!(stats.core.l1_evictions > 0);
    assert!(
        stats.core.l1_bytes <= 64,
        "l1 bytes {} exceeded the 64-byte budget",
        stats.core.l1_bytes
    );
    assert!(stats.core.l1_entries >= 1);
    assert!(stats.core.l1_bytes >= stats.core.l1_entries * 5);
    assert!(stats.core.l1_bytes <= stats.core.l1_entries * 13);
    assert_eq!(
        stats.core.gets,
        stats.core.fresh_hits + stats.core.stale_hits + stats.core.misses
    );
}

#[test]
fn works_with_system_clock() {
    let disk = Arc::new(FakeDisk::new());
    let cache =
        agentcache_core::HybridCache::open(disk.clone(), Policy::default(), Arc::new(SystemClock))
            .unwrap();
    let mut req = SetRequest::new("ns", raw("k"), b"v".to_vec(), 60_000);
    req.persistence = Persistence::MemoryOnly;
    cache.set(&req).unwrap();
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert!(got.entry.is_some());
    assert_eq!(got.entry.unwrap().value, b"v");
}

#[test]
fn cache_error_codes_and_display() {
    let cases = [
        (CacheError::InvalidInput("a".into()), "invalid_input"),
        (CacheError::PolicyViolation("b".into()), "policy_violation"),
        (CacheError::TooLarge("c".into()), "too_large"),
        (CacheError::QuotaExceeded("d".into()), "quota_exceeded"),
        (CacheError::Storage("e".into()), "storage_error"),
        (CacheError::Internal("f".into()), "internal"),
        (CacheError::Unauthorized("g".into()), "unauthorized"),
        (CacheError::Forbidden("h".into()), "forbidden"),
        (CacheError::NotFound("i".into()), "not_found"),
        (CacheError::LeaseInvalid("j".into()), "lease_invalid"),
    ];
    for (error, code) in cases {
        assert_eq!(error.code(), code);
        assert_eq!(error.message().len(), 1);
        assert_eq!(error.to_string(), format!("{code}: {}", error.message()));
        let dynamic: &dyn std::error::Error = &error;
        assert!(!dynamic.to_string().is_empty());
    }
    assert!(CacheError::Storage("x".into()).is_storage());
    assert!(CacheError::QuotaExceeded("x".into()).is_storage());
    assert!(!CacheError::InvalidInput("x".into()).is_storage());
    let json_err = serde_json::from_str::<serde_json::Value>("{bad").unwrap_err();
    let mapped: CacheError = json_err.into();
    assert_eq!(mapped.code(), "invalid_input");
    let io_err = std::io::Error::other("disk full");
    let mapped: CacheError = io_err.into();
    assert_eq!(mapped.code(), "storage_error");
    assert!(mapped.message().contains("disk full"));
}

#[test]
fn memory_only_set_deletes_older_disk_row_and_never_resurrects() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    // Persist v1 on disk and in L1.
    let v1 = cache
        .set(&SetRequest::new("ns", raw("k"), b"v1-disk".to_vec(), 1_000))
        .unwrap();
    assert!(v1.persisted);
    let key_id = disk_id_for("ns", &raw("k"));
    assert!(disk.has_entry("ns", &key_id));

    // Memory-only v2 removes the older disk row and returns persisted=false.
    let mut mem = SetRequest::new("ns", raw("k"), b"v2-mem".to_vec(), 100);
    mem.persistence = Persistence::MemoryOnly;
    let v2 = cache.set(&mem).unwrap();
    assert!(v2.stored);
    assert!(!v2.persisted);
    assert!(!v2.entry.persisted);
    assert!(!disk.has_entry("ns", &key_id));

    // get serves v2 from L1 while it is fresh.
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"v2-mem");

    // After L1 expiry there is no older disk row to resurface.
    clock.set(1_100);
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("k"))).unwrap().state,
        GetState::Miss
    );

    // Restart over the same disk (fresh cache instance) also sees nothing.
    clock.set(1_000);
    let reopened = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(
        reopened
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // Restricted-auto memory-only also removes any older disk row.
    clock.set(2_000);
    cache
        .set(&SetRequest::new("ns", raw("r"), b"pub".to_vec(), 60_000))
        .unwrap();
    let mut restricted = SetRequest::new("ns", raw("r"), b"restricted".to_vec(), 100);
    restricted.provenance.sensitivity = Sensitivity::Restricted;
    let r = cache.set(&restricted).unwrap();
    assert!(!r.persisted);
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("r"))));
    clock.set(2_100);
    assert_eq!(
        reopened
            .get(&GetRequest::new("ns", raw("r")))
            .unwrap()
            .state,
        GetState::Miss,
        "restricted auto memory-only must not resurrect older disk value"
    );
}

#[test]
fn memory_only_set_fails_closed_when_disk_delete_fails() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let original = cache
        .set(&SetRequest::new("ns", raw("k"), b"v1".to_vec(), 10_000))
        .unwrap()
        .entry;

    disk.fail_delete.store(true, Ordering::SeqCst);
    let mut mem = SetRequest::new("ns", raw("k"), b"v2-mem".to_vec(), 10_000);
    mem.persistence = Persistence::MemoryOnly;
    let err = cache.set(&mem).unwrap_err();
    assert_eq!(err.code(), "storage_error");

    // Neither L1 nor disk was partially mutated.
    let got = cache.get(&GetRequest::new("ns", raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().meta.version, original.version);
    assert_eq!(
        disk.stored("ns", &disk_id_for("ns", &raw("k")))
            .unwrap()
            .entry
            .meta
            .version,
        original.version
    );
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_errors, 1);
    assert_eq!(stats.core.memory_only_sets, 0);
    assert_eq!(stats.core.sets, 1);
}

#[test]
fn memory_only_set_without_l1_fit_rejected_before_touching_disk_or_l1() {
    // L1 disabled: persistence="memory" fails cleanly without deleting disk row.
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let writer = open_cache(&disk, Policy::default(), &clock);
    writer
        .set(&SetRequest::new(
            "ns",
            raw("k"),
            b"on-disk".to_vec(),
            60_000,
        ))
        .unwrap();
    let disk_id = disk_id_for("ns", &raw("k"));

    let mut no_l1_policy = Policy::default();
    no_l1_policy.limits.max_memory_bytes = 0;
    let no_l1 = open_cache(&disk, no_l1_policy.clone(), &clock);

    let mut mem = SetRequest::new("ns", raw("k"), b"mem-v2".to_vec(), 60_000);
    mem.persistence = Persistence::MemoryOnly;
    let err = no_l1.set(&mem).unwrap_err();
    assert_eq!(err.code(), "policy_violation");
    assert!(
        disk.has_entry("ns", &disk_id),
        "existing disk row preserved"
    );
    assert_eq!(no_l1.stats().unwrap().core.disk_errors, 0);
    assert_eq!(no_l1.stats().unwrap().core.memory_only_sets, 0);
    assert_eq!(no_l1.stats().unwrap().core.sets, 0);
    assert_eq!(
        no_l1
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .entry
            .unwrap()
            .value,
        b"on-disk"
    );

    // Restricted-auto memory-only also fails when L1 is disabled.
    let mut restricted = SetRequest::new("ns", raw("r"), b"secret".to_vec(), 60_000);
    restricted.provenance.sensitivity = Sensitivity::Restricted;
    let err = no_l1.set(&restricted).unwrap_err();
    assert_eq!(err.code(), "policy_violation");
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("r"))));

    // Value larger than L1 budget is rejected for both MemoryOnly and restricted Auto.
    let mut small_l1_policy = Policy::default();
    small_l1_policy.limits.max_memory_bytes = 10;
    let small_l1 = open_cache(&disk, small_l1_policy, &clock);
    mem.value = vec![b'x'; 11];
    assert_eq!(small_l1.set(&mem).unwrap_err().code(), "policy_violation");
    restricted.value = vec![b's'; 11];
    assert_eq!(
        small_l1.set(&restricted).unwrap_err().code(),
        "policy_violation"
    );
    assert_eq!(small_l1.stats().unwrap().core.sets, 0);
}

#[test]
fn delete_expected_version_memory_only_shadow_and_expired_l1() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    let disk_id = disk_id_for("ns", &raw("k"));

    // v1 persisted on disk, then v2 memory-only.
    let v1 = cache
        .set(&SetRequest::new("ns", raw("k"), b"v1".to_vec(), 60_000))
        .unwrap()
        .entry;
    let mut mem = SetRequest::new("ns", raw("k"), b"v2".to_vec(), 60_000);
    mem.persistence = Persistence::MemoryOnly;
    let v2 = cache.set(&mem).unwrap().entry;

    // Simulate an older/stale disk row still present alongside L1 v2.
    let resolved = KeySpec::raw("k").resolve().unwrap();
    let stale_disk_row = agentcache_core::StoredEntry {
        disk_id: disk_id.clone(),
        namespace: "ns".to_string(),
        key_hash: resolved.key_hash,
        entry: agentcache_core::Entry {
            meta: v1.clone(),
            value: b"v1".to_vec(),
        },
    };
    disk.insert_raw(stale_disk_row);

    // Deleting the older v1 version is rejected because L1 v2 is current.
    let d_old = cache
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(v1.version.clone()))
        .unwrap();
    assert!(!d_old.deleted);
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("k"))).unwrap().state,
        GetState::Fresh
    );
    assert_eq!(
        cache
            .get(&GetRequest::new("ns", raw("k")))
            .unwrap()
            .entry
            .unwrap()
            .value,
        b"v2"
    );

    // Deleting current v2 succeeds and removes both L1 and disk.
    let d_cur = cache
        .delete(&DeleteRequest::new("ns", raw("k")).with_expected_version(v2.version.clone()))
        .unwrap();
    assert!(d_cur.deleted);
    assert!(!disk.has_entry("ns", &disk_id));
    assert_eq!(
        cache.get(&GetRequest::new("ns", raw("k"))).unwrap().state,
        GetState::Miss
    );

    // Expired memory-only L1 version never matches expected_version.
    let mut short = SetRequest::new("ns", raw("exp-mem"), b"short".to_vec(), 50);
    short.persistence = Persistence::MemoryOnly;
    let short_meta = cache.set(&short).unwrap().entry;
    clock.set(1_050);
    assert_eq!(
        cache
            .get(&GetRequest::new("ns", raw("exp-mem")))
            .unwrap()
            .state,
        GetState::Miss
    );
    let expired_delete = cache
        .delete(&DeleteRequest::new("ns", raw("exp-mem")).with_expected_version(short_meta.version))
        .unwrap();
    assert!(!expired_delete.deleted);

    // Generation-invalid L1 entry that has not been purged from L1 yet also never
    // matches expected_version.
    clock.set(2_000);
    let mut tagged = SetRequest::new("ns", raw("inv-mem"), b"tagged".to_vec(), 10_000);
    tagged.persistence = Persistence::MemoryOnly;
    tagged.tags = vec!["tg".to_string()];
    let inv_meta = cache.set(&tagged).unwrap().entry;
    cache
        .generation_tracker()
        .bump_tag(disk.as_ref(), "ns", "tg")
        .unwrap();
    assert!(
        cache.stats().unwrap().core.l1_entries >= 1,
        "L1 still holds entries"
    );
    let inv_delete = cache
        .delete(&DeleteRequest::new("ns", raw("inv-mem")).with_expected_version(inv_meta.version))
        .unwrap();
    assert!(!inv_delete.deleted, "generation-invalid L1 never matches");
}
