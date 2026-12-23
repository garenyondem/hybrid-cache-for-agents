mod common;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use agentcache_core::{
    GenerationSnapshot, GetRequest, GetState, HybridCache, InvalidateRequest, KeySpec, Limits,
    Persistence, Policy, SetRequest,
};
use common::{disk_id_for, open_cache, FakeDisk, ManualClock};

fn raw(key: &str) -> KeySpec {
    KeySpec::raw(key)
}

fn get_state(cache: &HybridCache, namespace: &str, key: &str) -> GetState {
    cache
        .get(&GetRequest::new(namespace, raw(key)))
        .unwrap()
        .state
}

#[test]
fn tag_invalidation_barrier_survives_reopen_and_is_partial_by_tag() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let mut a = SetRequest::new("ns", raw("a"), b"a".to_vec(), 1_000);
    a.tags = vec!["alpha".to_string()];
    let mut b = SetRequest::new("ns", raw("b"), b"b".to_vec(), 1_000);
    b.tags = vec!["alpha".to_string(), "beta".to_string()];
    let mut c = SetRequest::new("ns", raw("c"), b"c".to_vec(), 1_000);
    c.tags = vec!["beta".to_string()];
    let d = SetRequest::new("ns", raw("d"), b"d".to_vec(), 1_000);
    let mut e = SetRequest::new("other", raw("e"), b"e".to_vec(), 1_000);
    e.tags = vec!["alpha".to_string()];
    cache.set(&a).unwrap();
    cache.set(&b).unwrap();
    cache.set(&c).unwrap();
    cache.set(&d).unwrap();
    cache.set(&e).unwrap();
    assert_eq!(disk.entry_count(), 5);
    assert_eq!(cache.stats().unwrap().core.l1_entries, 5);
    assert_eq!(cache.generation_tracker().epoch(), 0);

    // Duplicate tags are processed once; both unique tags get generation 1.
    let invalidated = cache
        .invalidate_tags(&InvalidateRequest::new(
            "ns",
            vec!["alpha".to_string(), "alpha".to_string(), "beta".to_string()],
        ))
        .unwrap();
    assert_eq!(
        invalidated.generations,
        BTreeMap::from([("alpha".to_string(), 1), ("beta".to_string(), 1)])
    );
    assert_eq!(disk.generation("ns", "tag", "alpha"), Some(1));
    assert_eq!(disk.generation("ns", "tag", "beta"), Some(1));
    assert_eq!(disk.generation("other", "tag", "alpha"), None);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.invalidates, 1);
    assert_eq!(stats.core.tags_invalidated, 2);
    assert_eq!(stats.core.disk_errors, 0);
    assert_eq!(cache.generation_tracker().epoch(), 2);

    // Entries carrying an invalidated tag are gone from L1 and unreadable.
    // The untagged entry and the other namespace keep their L1 entries.
    assert_eq!(cache.stats().unwrap().core.l1_entries, 2);
    assert_eq!(get_state(&cache, "ns", "a"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns", "b"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns", "c"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns", "d"), GetState::Fresh);
    assert_eq!(get_state(&cache, "other", "e"), GetState::Fresh);
    // Invalidation is a barrier, not a delete: the rows are still on disk.
    assert_eq!(disk.entry_count(), 5);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.misses, 3);
    assert_eq!(stats.core.disk_loads, 3);

    // New writes after the barrier snapshot the new generations.
    let mut a2 = SetRequest::new("ns", raw("a2"), b"a2".to_vec(), 1_000);
    a2.tags = vec!["alpha".to_string()];
    let a2_meta = cache.set(&a2).unwrap().entry;
    assert_eq!(
        a2_meta.tag_generations,
        BTreeMap::from([("alpha".to_string(), 1)])
    );
    assert_eq!(get_state(&cache, "ns", "a2"), GetState::Fresh);

    // Invalidating beta again does not affect a2 (which is not tagged beta),
    // but invalidates entries written with beta generation 1.
    let mut c2 = SetRequest::new("ns", raw("c2"), b"c2".to_vec(), 1_000);
    c2.tags = vec!["beta".to_string()];
    let c2_meta = cache.set(&c2).unwrap().entry;
    assert_eq!(
        c2_meta.tag_generations,
        BTreeMap::from([("beta".to_string(), 1)])
    );
    let invalidated = cache
        .invalidate_tags(&InvalidateRequest::new("ns", vec!["beta".to_string()]))
        .unwrap();
    assert_eq!(invalidated.generations.get("beta"), Some(&2));
    assert_eq!(get_state(&cache, "ns", "c2"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns", "a2"), GetState::Fresh);
    assert_eq!(get_state(&cache, "ns", "d"), GetState::Fresh);

    // Reopen: generations are loaded from disk and old disk rows stay invalid.
    let reopened = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(
        reopened.generation_tracker().tag_generation("ns", "alpha"),
        1
    );
    assert_eq!(
        reopened.generation_tracker().tag_generation("ns", "beta"),
        2
    );
    assert_eq!(reopened.generation_tracker().ns_generation("ns"), 0);
    assert_eq!(get_state(&reopened, "ns", "a"), GetState::Miss);
    assert_eq!(get_state(&reopened, "ns", "b"), GetState::Miss);
    assert_eq!(get_state(&reopened, "ns", "c"), GetState::Miss);
    assert_eq!(get_state(&reopened, "ns", "c2"), GetState::Miss);
    assert_eq!(get_state(&reopened, "ns", "a2"), GetState::Fresh);
    assert_eq!(get_state(&reopened, "ns", "d"), GetState::Fresh);
    // The other namespace was never invalidated, so its entry stays readable.
    assert_eq!(get_state(&reopened, "other", "e"), GetState::Fresh);
    let stats = reopened.stats().unwrap();
    assert_eq!(stats.core.disk_loads, 7); // every get above started with an empty L1
    assert_eq!(stats.core.fresh_hits, 3);
    assert_eq!(stats.core.misses, 4);

    // A third instance sees the persisted beta generation 2.
    let invalidated = reopened
        .invalidate_tags(&InvalidateRequest::new("ns", vec!["alpha".to_string()]))
        .unwrap();
    assert_eq!(invalidated.generations.get("alpha"), Some(&2));
    let third = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(third.generation_tracker().tag_generation("ns", "alpha"), 2);
    assert_eq!(get_state(&third, "ns", "a2"), GetState::Miss);
    let mut a3 = SetRequest::new("ns", raw("a3"), b"a3".to_vec(), 1_000);
    a3.tags = vec!["alpha".to_string()];
    let a3_meta = third.set(&a3).unwrap().entry;
    assert_eq!(
        a3_meta.tag_generations,
        BTreeMap::from([("alpha".to_string(), 2)])
    );
    assert_eq!(get_state(&third, "ns", "a3"), GetState::Fresh);
}

#[test]
fn invalidate_tags_validates_and_handles_empty_input() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let empty = cache
        .invalidate_tags(&InvalidateRequest::new("ns", Vec::new()))
        .unwrap();
    assert!(empty.generations.is_empty());
    assert!(disk.generation_records().is_empty());
    assert_eq!(cache.stats().unwrap().core.tags_invalidated, 0);
    assert_eq!(cache.stats().unwrap().core.invalidates, 1);

    // Tags that never existed still get a persisted generation.
    let fresh_tag = cache
        .invalidate_tags(&InvalidateRequest::new(
            "ns",
            vec!["never-used".to_string()],
        ))
        .unwrap();
    assert_eq!(fresh_tag.generations.get("never-used"), Some(&1));
    assert_eq!(disk.generation("ns", "tag", "never-used"), Some(1));

    // Invalid tag, too many tags, and invalid namespace are rejected without writes.
    let attempts_before = disk.save_generation_attempts();
    for request in [
        InvalidateRequest::new("ns", vec!["bad tag".to_string()]),
        InvalidateRequest::new("ns", vec!["".to_string()]),
        InvalidateRequest::new("ns", vec!["ok".to_string(), "bad*".to_string()]),
        InvalidateRequest::new("bad ns", vec!["ok".to_string()]),
    ] {
        let err = cache.invalidate_tags(&request).unwrap_err();
        assert_eq!(err.code(), "invalid_input", "request {request:?}");
    }
    let too_many: Vec<String> = (0..33).map(|index| format!("tag-{index}")).collect();
    assert_eq!(
        cache
            .invalidate_tags(&InvalidateRequest::new("ns", too_many))
            .unwrap_err()
            .code(),
        "invalid_input"
    );
    assert_eq!(disk.save_generation_attempts(), attempts_before);
    assert_eq!(cache.stats().unwrap().core.tags_invalidated, 1);
}

#[test]
fn erase_subjects_bumps_generations_deletes_rows_and_survives_reopen() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let mut a = SetRequest::new("ns", raw("a"), b"a".to_vec(), 1_000);
    a.subjects = vec!["user:1".to_string()];
    let mut b = SetRequest::new("ns", raw("b"), b"b".to_vec(), 1_000);
    b.subjects = vec!["user:2".to_string()];
    let mut c = SetRequest::new("ns", raw("c"), b"c".to_vec(), 1_000);
    c.subjects = vec!["user:1".to_string(), "user:2".to_string()];
    let d = SetRequest::new("ns", raw("d"), b"d".to_vec(), 1_000);
    let mut e = SetRequest::new("other", raw("e"), b"e".to_vec(), 1_000);
    e.subjects = vec!["user:1".to_string()];
    for request in [&a, &b, &c, &d, &e] {
        cache.set(request).unwrap();
    }
    assert_eq!(disk.entry_count(), 5);

    // Keep a copy of the old entry to simulate an old writer re-inserting it later.
    let old_a = disk
        .stored("ns", &disk_id_for("ns", &raw("a")))
        .expect("a is on disk");

    // Duplicate subjects are processed once.
    let erased = cache
        .erase_subjects("ns", &["user:1".to_string(), "user:1".to_string()])
        .unwrap();
    assert_eq!(erased.erased_entries, 2);
    assert_eq!(disk.generation("ns", "subject", "user:1"), Some(1));
    assert_eq!(disk.generation("ns", "subject", "user:2"), None);
    assert_eq!(disk.generation("other", "subject", "user:1"), None);
    assert_eq!(disk.delete_subject_calls(), 1);
    assert_eq!(disk.entry_count(), 3); // b, d, e remain
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("a"))));
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("c"))));
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("b"))));
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.subject_erasures, 1);
    assert_eq!(stats.core.subjects_erased, 1);
    assert_eq!(stats.core.entries_erased, 2);
    assert_eq!(stats.core.l1_entries, 3);

    assert_eq!(get_state(&cache, "ns", "a"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns", "c"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns", "b"), GetState::Fresh);
    assert_eq!(get_state(&cache, "ns", "d"), GetState::Fresh);
    assert_eq!(get_state(&cache, "other", "e"), GetState::Fresh);

    // Reopen and re-insert the old entry copied before the erasure: the
    // persisted subject generation makes it unreadable even though its
    // timestamps are still fresh.
    let reopened = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(
        reopened
            .generation_tracker()
            .subject_generation("ns", "user:1"),
        1
    );
    disk.insert_raw(old_a);
    assert_eq!(get_state(&reopened, "ns", "a"), GetState::Miss);
    assert_eq!(reopened.stats().unwrap().core.disk_loads, 1);

    // A new entry with the erased subject snapshots generation 1 and is readable.
    let mut a_new = SetRequest::new("ns", raw("a-new"), b"fresh".to_vec(), 1_000);
    a_new.subjects = vec!["user:1".to_string()];
    let meta = reopened.set(&a_new).unwrap().entry;
    assert_eq!(
        meta.subject_generations,
        BTreeMap::from([("user:1".to_string(), 1)])
    );
    assert_eq!(get_state(&reopened, "ns", "a-new"), GetState::Fresh);

    // The new entry survives another reopen.
    let third = open_cache(&disk, Policy::default(), &clock);
    let got = third.get(&GetRequest::new("ns", raw("a-new"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"fresh");

    // Erasing an unknown subject persists generation 1 and deletes nothing.
    let erased = reopened
        .erase_subjects("ns2", &["user:404".to_string()])
        .unwrap();
    assert_eq!(erased.erased_entries, 0);
    assert_eq!(disk.generation("ns2", "subject", "user:404"), Some(1));

    // Empty subject list is a successful no-op that does not call disk delete.
    let calls_before = disk.delete_subject_calls();
    let erased = reopened.erase_subjects("ns", &[]).unwrap();
    assert_eq!(erased.erased_entries, 0);
    assert_eq!(disk.delete_subject_calls(), calls_before);

    // Subject validation.
    for bad in [
        vec!["".to_string()],
        vec!["line\nbreak".to_string()],
        vec!["ok".to_string(), "tab\there".to_string()],
    ] {
        let err = reopened.erase_subjects("ns", &bad).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }
    let too_many: Vec<String> = (0..33).map(|index| format!("subject-{index}")).collect();
    assert_eq!(
        reopened.erase_subjects("ns", &too_many).unwrap_err().code(),
        "invalid_input"
    );
    assert_eq!(
        reopened
            .erase_subjects("bad ns", &["x".to_string()])
            .unwrap_err()
            .code(),
        "invalid_input"
    );
}

#[test]
fn erase_subjects_disk_delete_failure_keeps_barrier() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    let mut req = SetRequest::new("ns", raw("b"), b"b".to_vec(), 1_000);
    req.subjects = vec!["user:2".to_string()];
    cache.set(&req).unwrap();

    disk.fail_delete_subjects.store(true, Ordering::SeqCst);
    let err = cache
        .erase_subjects("ns", &["user:2".to_string()])
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    // The generation was persisted and memory updated before the delete failed.
    assert_eq!(disk.generation("ns", "subject", "user:2"), Some(1));
    assert_eq!(
        cache
            .generation_tracker()
            .subject_generation("ns", "user:2"),
        1
    );
    assert_eq!(cache.stats().unwrap().core.disk_errors, 1);
    assert_eq!(cache.stats().unwrap().core.entries_erased, 0);
    // L1 was purged, and the row is still physically on disk but unreadable.
    assert_eq!(cache.stats().unwrap().core.l1_entries, 0);
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("b"))));
    assert_eq!(get_state(&cache, "ns", "b"), GetState::Miss);
    disk.clear_failures();

    // Retrying bumps the generation again and removes the row.
    let erased = cache.erase_subjects("ns", &["user:2".to_string()]).unwrap();
    assert_eq!(erased.erased_entries, 1);
    assert_eq!(disk.generation("ns", "subject", "user:2"), Some(2));
    assert!(!disk.has_entry("ns", &disk_id_for("ns", &raw("b"))));
}

#[test]
fn erase_namespace_bumps_generation_deletes_rows_and_isolates_namespaces() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    cache
        .set(&SetRequest::new("ns1", raw("a"), b"a".to_vec(), 1_000))
        .unwrap();
    cache
        .set(&SetRequest::new("ns1", raw("b"), b"b".to_vec(), 1_000))
        .unwrap();
    cache
        .set(&SetRequest::new("ns2", raw("c"), b"c".to_vec(), 1_000))
        .unwrap();
    let old_a = disk
        .stored("ns1", &disk_id_for("ns1", &raw("a")))
        .expect("a is on disk");
    let disk_id_c = disk_id_for("ns2", &raw("c"));

    // Memory-only entry in ns1 must be purged from L1 as well.
    let mut mem = SetRequest::new("ns1", raw("mem"), b"m".to_vec(), 1_000);
    mem.persistence = Persistence::MemoryOnly;
    cache.set(&mem).unwrap();
    assert_eq!(cache.stats().unwrap().core.l1_entries, 4);

    let erased = cache.erase_namespace("ns1").unwrap();
    assert_eq!(erased.erased_entries, 2);
    assert_eq!(disk.generation("ns1", "ns", "*"), Some(1));
    assert_eq!(disk.generation("ns2", "ns", "*"), None);
    assert_eq!(disk.generation("ns1", "tag", "*"), None);
    assert_eq!(disk.delete_namespace_calls(), 1);
    assert_eq!(disk.entry_count(), 1);
    assert!(disk.has_entry("ns2", &disk_id_c));
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.namespace_erasures, 1);
    assert_eq!(stats.core.entries_erased, 2);
    assert_eq!(stats.core.l1_entries, 1);
    assert_eq!(stats.core.disk_errors, 0);

    assert_eq!(get_state(&cache, "ns1", "a"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns1", "b"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns1", "mem"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns2", "c"), GetState::Fresh);

    // Erasing an empty namespace still bumps its generation.
    let erased = cache.erase_namespace("ns1").unwrap();
    assert_eq!(erased.erased_entries, 0);
    assert_eq!(disk.generation("ns1", "ns", "*"), Some(2));

    // Reopen: generation 2 is loaded. An old entry with namespace snapshot 0
    // that reappears on disk must not be served.
    let reopened = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(reopened.generation_tracker().ns_generation("ns1"), 2);
    assert_eq!(reopened.generation_tracker().ns_generation("ns2"), 0);
    disk.insert_raw(old_a);
    assert_eq!(get_state(&reopened, "ns1", "a"), GetState::Miss);
    assert_eq!(reopened.stats().unwrap().core.disk_loads, 1);

    // New entries snapshot generation 2 and are readable, including after reopen.
    let meta = reopened
        .set(&SetRequest::new("ns1", raw("a2"), b"new".to_vec(), 1_000))
        .unwrap()
        .entry;
    assert_eq!(meta.namespace_generation, 2);
    assert_eq!(get_state(&reopened, "ns1", "a2"), GetState::Fresh);
    let third = open_cache(&disk, Policy::default(), &clock);
    let got = third.get(&GetRequest::new("ns1", raw("a2"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"new");

    // Invalid namespace.
    assert_eq!(
        third.erase_namespace("bad ns").unwrap_err().code(),
        "invalid_input"
    );
    assert_eq!(
        third.erase_namespace("").unwrap_err().code(),
        "invalid_input"
    );
}

#[test]
fn erase_namespace_disk_delete_failure_keeps_barrier() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);
    cache
        .set(&SetRequest::new("ns", raw("a"), b"a".to_vec(), 1_000))
        .unwrap();

    disk.fail_delete_namespace.store(true, Ordering::SeqCst);
    let err = cache.erase_namespace("ns").unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(disk.generation("ns", "ns", "*"), Some(1));
    assert_eq!(cache.generation_tracker().ns_generation("ns"), 1);
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("a"))));
    assert_eq!(cache.stats().unwrap().core.l1_entries, 0);
    assert_eq!(cache.stats().unwrap().core.namespace_erasures, 0);
    assert_eq!(cache.stats().unwrap().core.disk_errors, 1);
    // The old row is already unreadable because the generation moved.
    assert_eq!(get_state(&cache, "ns", "a"), GetState::Miss);
    // A new write is visible.
    cache
        .set(&SetRequest::new("ns", raw("a2"), b"a2".to_vec(), 1_000))
        .unwrap();
    assert_eq!(get_state(&cache, "ns", "a2"), GetState::Fresh);
    disk.clear_failures();

    // Retry removes the orphaned old row but not the new entry? The namespace
    // generation bumps again and removes every row in the namespace.
    let erased = cache.erase_namespace("ns").unwrap();
    assert_eq!(erased.erased_entries, 2);
    assert_eq!(disk.generation("ns", "ns", "*"), Some(2));
    assert_eq!(disk.entry_count(), 0);
    assert_eq!(get_state(&cache, "ns", "a2"), GetState::Miss);
}

#[test]
fn generation_persistence_failures_fail_closed() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    // Tag invalidation.
    let mut a = SetRequest::new("ns", raw("a"), b"a".to_vec(), 1_000);
    a.tags = vec!["t".to_string()];
    cache.set(&a).unwrap();
    disk.fail_save_generation.store(true, Ordering::SeqCst);
    let err = cache
        .invalidate_tags(&InvalidateRequest::new("ns", vec!["t".to_string()]))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(disk.generation("ns", "tag", "t"), None);
    assert_eq!(cache.generation_tracker().tag_generation("ns", "t"), 0);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.disk_errors, 1);
    assert_eq!(stats.core.tags_invalidated, 0);
    assert_eq!(stats.core.invalidates, 0);
    assert_eq!(get_state(&cache, "ns", "a"), GetState::Fresh);
    assert_eq!(cache.stats().unwrap().core.l1_entries, 1);
    disk.clear_failures();
    let result = cache
        .invalidate_tags(&InvalidateRequest::new("ns", vec!["t".to_string()]))
        .unwrap();
    assert_eq!(result.generations.get("t"), Some(&1));
    assert_eq!(get_state(&cache, "ns", "a"), GetState::Miss);

    // Subject erasure: the generation write fails before any delete call.
    let mut b = SetRequest::new("ns", raw("b"), b"b".to_vec(), 1_000);
    b.subjects = vec!["s".to_string()];
    cache.set(&b).unwrap();
    disk.fail_save_generation.store(true, Ordering::SeqCst);
    let err = cache.erase_subjects("ns", &["s".to_string()]).unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(disk.generation("ns", "subject", "s"), None);
    assert_eq!(cache.generation_tracker().subject_generation("ns", "s"), 0);
    assert_eq!(disk.delete_subject_calls(), 0);
    assert_eq!(get_state(&cache, "ns", "b"), GetState::Fresh);
    assert!(disk.has_entry("ns", &disk_id_for("ns", &raw("b"))));
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.subjects_erased, 0);
    assert_eq!(stats.core.subject_erasures, 0);
    disk.clear_failures();
    let erased = cache.erase_subjects("ns", &["s".to_string()]).unwrap();
    assert_eq!(erased.erased_entries, 1);
    assert_eq!(get_state(&cache, "ns", "b"), GetState::Miss);

    // Namespace erasure: the generation write fails before any delete call.
    cache
        .set(&SetRequest::new("ns", raw("c"), b"c".to_vec(), 1_000))
        .unwrap();
    disk.fail_save_generation.store(true, Ordering::SeqCst);
    let err = cache.erase_namespace("ns").unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(disk.generation("ns", "ns", "*"), None);
    assert_eq!(cache.generation_tracker().ns_generation("ns"), 0);
    assert_eq!(disk.delete_namespace_calls(), 0);
    assert_eq!(get_state(&cache, "ns", "c"), GetState::Fresh);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.namespace_erasures, 0);
    assert_eq!(stats.core.disk_errors, 3);
    disk.clear_failures();
    let erased = cache.erase_namespace("ns").unwrap();
    // Both the still-present invalidated row "a" and the live row "c" are removed.
    assert_eq!(erased.erased_entries, 2);
    assert_eq!(get_state(&cache, "ns", "c"), GetState::Miss);
    assert_eq!(disk.entry_count(), 0);
}

#[test]
fn partial_tag_invalidation_keeps_completed_bumps() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let cache = open_cache(&disk, Policy::default(), &clock);

    let mut x = SetRequest::new("ns", raw("x"), b"x".to_vec(), 1_000);
    x.tags = vec!["p".to_string(), "q".to_string()];
    cache.set(&x).unwrap();
    let mut y = SetRequest::new("ns", raw("y"), b"y".to_vec(), 1_000);
    y.tags = vec!["q".to_string()];
    cache.set(&y).unwrap();

    // Fail the second save_generation attempt of this invalidation ("q").
    let fail_at = disk.save_generation_attempts() + 2;
    disk.fail_save_generation_at
        .store(fail_at as usize, Ordering::SeqCst);
    let err = cache
        .invalidate_tags(&InvalidateRequest::new(
            "ns",
            vec!["p".to_string(), "q".to_string()],
        ))
        .unwrap_err();
    assert_eq!(err.code(), "storage_error");

    // "p" was persisted and applied; "q" was not.
    assert_eq!(disk.generation("ns", "tag", "p"), Some(1));
    assert_eq!(disk.generation("ns", "tag", "q"), None);
    assert_eq!(cache.generation_tracker().tag_generation("ns", "p"), 1);
    assert_eq!(cache.generation_tracker().tag_generation("ns", "q"), 0);
    let stats = cache.stats().unwrap();
    assert_eq!(stats.core.tags_invalidated, 1);
    assert_eq!(stats.core.invalidates, 0);
    // x carried "p" and is invalidated; y only carried "q" and is still fresh.
    assert_eq!(get_state(&cache, "ns", "x"), GetState::Miss);
    assert_eq!(get_state(&cache, "ns", "y"), GetState::Fresh);

    // A retry of just "q" completes the invalidation.
    disk.clear_failures();
    let result = cache
        .invalidate_tags(&InvalidateRequest::new("ns", vec!["q".to_string()]))
        .unwrap();
    assert_eq!(result.generations.get("q"), Some(&1));
    assert_eq!(get_state(&cache, "ns", "y"), GetState::Miss);
    assert_eq!(cache.stats().unwrap().core.tags_invalidated, 2);
}

#[test]
fn open_loads_generations_and_snapshots_them_into_entries() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(1_000));
    disk.seed_generation("ns", "ns", "*", 3);
    disk.seed_generation("ns", "tag", "t", 2);
    disk.seed_generation("ns", "subject", "u", 1);
    disk.seed_generation("other", "ns", "*", 5);

    let cache = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(disk.load_generation_calls(), 1);
    let tracker = cache.generation_tracker();
    assert_eq!(tracker.ns_generation("ns"), 3);
    assert_eq!(tracker.tag_generation("ns", "t"), 2);
    assert_eq!(tracker.tag_generation("ns", "missing"), 0);
    assert_eq!(tracker.subject_generation("ns", "u"), 1);
    assert_eq!(
        tracker.namespace_snapshot("ns"),
        GenerationSnapshot {
            namespace_generation: 3,
            tag_generations: BTreeMap::from([("t".to_string(), 2)]),
            subject_generations: BTreeMap::from([("u".to_string(), 1)]),
        }
    );
    assert_eq!(tracker.ns_generation("other"), 5);

    let mut req = SetRequest::new("ns", raw("k"), b"v".to_vec(), 1_000);
    req.tags = vec!["t".to_string(), "fresh".to_string()];
    req.subjects = vec!["u".to_string(), "new-subject".to_string()];
    let meta = cache.set(&req).unwrap().entry;
    assert_eq!(meta.namespace_generation, 3);
    assert_eq!(
        meta.tag_generations,
        BTreeMap::from([("fresh".to_string(), 0), ("t".to_string(), 2)])
    );
    assert_eq!(
        meta.subject_generations,
        BTreeMap::from([("new-subject".to_string(), 0), ("u".to_string(), 1)])
    );
    assert_eq!(get_state(&cache, "ns", "k"), GetState::Fresh);

    // Inject an old copy whose namespace snapshot is behind the loaded generation.
    let mut old = disk.stored("ns", &disk_id_for("ns", &raw("k"))).unwrap();
    old.entry.meta.namespace_generation = 2;
    disk.insert_raw(old);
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
    assert_eq!(get_state(&disk_only, "ns", "k"), GetState::Miss);
    let stats = disk_only.stats().unwrap();
    assert_eq!(stats.core.disk_loads, 1);
    assert_eq!(stats.core.misses, 1);

    // Injecting an entry with a matching namespace snapshot but a stale tag or
    // subject snapshot is also rejected.
    let mut stale_tag = disk.stored("ns", &disk_id_for("ns", &raw("k"))).unwrap();
    stale_tag.entry.meta.namespace_generation = 3;
    stale_tag
        .entry
        .meta
        .tag_generations
        .insert("t".to_string(), 1);
    disk.insert_raw(stale_tag);
    assert_eq!(get_state(&disk_only, "ns", "k"), GetState::Miss);
    let mut stale_subject = disk.stored("ns", &disk_id_for("ns", &raw("k"))).unwrap();
    stale_subject.entry.meta.namespace_generation = 3;
    stale_subject
        .entry
        .meta
        .subject_generations
        .insert("u".to_string(), 0);
    disk.insert_raw(stale_subject);
    assert_eq!(get_state(&disk_only, "ns", "k"), GetState::Miss);
}

#[test]
fn open_fails_closed_when_generations_cannot_be_loaded() {
    let disk = Arc::new(FakeDisk::new());
    let clock = Arc::new(ManualClock::new(0));
    disk.fail_load_generations.store(true, Ordering::SeqCst);
    let err = HybridCache::open(disk.clone(), Policy::default(), clock.clone()).unwrap_err();
    assert_eq!(err.code(), "storage_error");
    disk.clear_failures();
    let cache = open_cache(&disk, Policy::default(), &clock);
    assert_eq!(
        cache.generation_tracker().namespace_snapshot("ns"),
        GenerationSnapshot::default()
    );
}

#[test]
fn l1_hits_do_not_block_on_slow_generation_disk_writes() {
    use agentcache_core::{CacheError, DiskStats, DiskStore, StoredEntry};
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    struct SlowGenDisk {
        inner: Arc<FakeDisk>,
        entered: AtomicBool,
        delay: Duration,
    }

    impl DiskStore for SlowGenDisk {
        fn load(&self, ns: &str, id: &str) -> Result<Option<StoredEntry>, CacheError> {
            self.inner.load(ns, id)
        }
        fn save(&self, s: &StoredEntry) -> Result<(), CacheError> {
            self.inner.save(s)
        }
        fn delete(&self, ns: &str, id: &str) -> Result<bool, CacheError> {
            self.inner.delete(ns, id)
        }
        fn load_generations(&self) -> Result<Vec<agentcache_core::GenerationRecord>, CacheError> {
            self.inner.load_generations()
        }
        fn save_generation(&self, r: &agentcache_core::GenerationRecord) -> Result<(), CacheError> {
            self.entered
                .store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(self.delay);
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

    let inner = Arc::new(FakeDisk::new());
    let slow = Arc::new(SlowGenDisk {
        inner: inner.clone(),
        entered: AtomicBool::new(false),
        delay: Duration::from_millis(250),
    });
    let clock = Arc::new(ManualClock::new(1_000));
    let cache =
        Arc::new(HybridCache::open(slow.clone(), Policy::default(), clock).expect("open cache"));

    // Populate an L1 hot entry in an unrelated namespace.
    cache
        .set(&SetRequest::new(
            "other",
            raw("hot"),
            b"hot-value".to_vec(),
            60_000,
        ))
        .unwrap();
    assert_eq!(get_state(&cache, "other", "hot"), GetState::Fresh);
    let l1_hits_before = cache.stats().unwrap().core.l1_hits;

    let invalidator_cache = cache.clone();
    let handle = std::thread::spawn(move || {
        invalidator_cache.invalidate_tags(&InvalidateRequest::new("ns-a", vec!["t".to_string()]))
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while !slow.entered.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "save_generation never started");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Well inside the 250 ms disk write.
    std::thread::sleep(Duration::from_millis(20));

    let start = Instant::now();
    let got = cache.get(&GetRequest::new("other", raw("hot"))).unwrap();
    let elapsed = start.elapsed();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().value, b"hot-value");
    assert!(
        elapsed < Duration::from_millis(50),
        "unrelated L1 hit took {elapsed:?} during a 250 ms save_generation"
    );

    handle.join().unwrap().unwrap();
    assert_eq!(cache.stats().unwrap().core.l1_hits, l1_hits_before + 1);
}

#[test]
fn concurrent_tag_bumps_serialize_without_lost_updates() {
    use agentcache_core::GenerationTracker;
    use std::sync::Barrier;

    let disk = Arc::new(FakeDisk::new());
    let tracker = Arc::new(GenerationTracker::default());
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let disk = disk.clone();
        let tracker = tracker.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..25 {
                tracker.bump_tag(disk.as_ref(), "ns", "shared-tag").unwrap();
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(tracker.tag_generation("ns", "shared-tag"), 100);
    assert_eq!(disk.generation("ns", "tag", "shared-tag"), Some(100));
}
