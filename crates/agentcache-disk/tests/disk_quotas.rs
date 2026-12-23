mod common;

use std::collections::BTreeMap;

use agentcache_core::DiskStore;
use agentcache_disk::NamespaceQuota;
use common::{measure_charges, now_ms, pattern, EntryBuilder, TestDir};

fn quota(max_bytes: Option<u64>, max_entries: Option<u64>) -> NamespaceQuota {
    NamespaceQuota {
        max_bytes,
        max_entries,
    }
}

#[test]
fn global_quota_evicts_expired_first_then_oldest_live_entry() {
    let now = now_ms();
    let l1 = EntryBuilder::new("ns", "key1", &pattern(500, 1))
        .created(now + 100)
        .build();
    let l2 = EntryBuilder::new("ns", "key2", &pattern(500, 2))
        .created(now + 200)
        .build();
    let expired = EntryBuilder::new("ns", "key3", &pattern(500, 3))
        .created(now + 300)
        .fresh_until(now.saturating_sub(5_000))
        .build();
    let l3 = EntryBuilder::new("ns", "key4", &pattern(500, 4))
        .created(now + 400)
        .build();
    let l4 = EntryBuilder::new("ns", "key5", &pattern(500, 5))
        .created(now + 500)
        .build();

    let charges = measure_charges(&[l1.clone(), l2.clone(), expired.clone(), l3.clone()]);
    assert!(
        charges[2] + 2 >= charges[3],
        "test setup expects comparable charges (expired {} vs live {})",
        charges[2],
        charges[3]
    );
    let budget = charges[0] + charges[1] + charges[2] + 2;

    let dir = TestDir::new();
    let store = dir.open_with(|config| config.max_disk_bytes = budget);
    for entry in [&l1, &l2, &expired, &l3] {
        store.save(entry).unwrap();
    }
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions, stats.writes), (3, 1, 4));
    assert!(
        stats.bytes <= budget,
        "bytes {} exceed budget {}",
        stats.bytes,
        budget
    );
    assert_eq!(store.load("ns", &expired.disk_id).unwrap(), None);
    for entry in [&l1, &l2, &l3] {
        assert_eq!(
            store.load("ns", &entry.disk_id).unwrap(),
            Some(entry.clone()),
            "live entry {} must survive",
            entry.disk_id
        );
    }

    // The next save must evict the oldest remaining live entry (l1).
    store.save(&l4).unwrap();
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions), (3, 2));
    assert!(stats.bytes <= budget);
    assert_eq!(store.load("ns", &l1.disk_id).unwrap(), None);
    for entry in [&l2, &l3, &l4] {
        assert_eq!(
            store.load("ns", &entry.disk_id).unwrap(),
            Some(entry.clone())
        );
    }
}

#[test]
fn incoming_entry_larger_than_global_quota_fails_without_side_effects() {
    let now = now_ms();
    let a = EntryBuilder::new("ns", "a", &pattern(400, 1))
        .created(now - 20_000)
        .build();
    let b = EntryBuilder::new("ns", "b", &pattern(400, 2))
        .created(now - 10_000)
        .build();
    let charges = measure_charges(&[a.clone(), b.clone()]);
    let budget = charges[0] + charges[1] + 10;

    let dir = TestDir::new();
    let store = dir.open_with(|config| config.max_disk_bytes = budget);
    store.save(&a).unwrap();
    store.save(&b).unwrap();
    let before = store.stats().unwrap();
    assert_eq!(before.entries, 2);
    assert!(dir.blob_files().is_empty());

    // Inline payload that exceeds the whole budget.
    let huge_inline = EntryBuilder::new("ns", "huge-inline", &pattern(5_000, 3))
        .created(now - 30_000)
        .build();
    let error = store
        .save(&huge_inline)
        .expect_err("global quota must reject");
    assert_eq!(error.code(), "quota_exceeded");

    // Blob payload that exceeds the whole budget must not leave a blob or tmp file.
    let huge_blob = EntryBuilder::new("ns", "huge-blob", &pattern(200_000, 4))
        .created(now - 40_000)
        .build();
    let error = store
        .save(&huge_blob)
        .expect_err("global quota must reject");
    assert_eq!(error.code(), "quota_exceeded");

    let after = store.stats().unwrap();
    assert_eq!(
        (after.entries, after.bytes, after.evictions, after.writes),
        (
            before.entries,
            before.bytes,
            before.evictions,
            before.writes
        )
    );
    assert!(
        dir.blob_files().is_empty(),
        "no blob file may be left behind"
    );
    assert_eq!(store.load("ns", &a.disk_id).unwrap(), Some(a));
    assert_eq!(store.load("ns", &b.disk_id).unwrap(), Some(b));
}

#[test]
fn incoming_entry_is_never_evicted_to_make_room_for_itself() {
    let now = now_ms();
    let existing = EntryBuilder::new("ns", "existing", &pattern(400, 1))
        .created(now.saturating_sub(1_000))
        .build();
    let incoming = EntryBuilder::new("ns", "incoming", &pattern(300, 2))
        .created(0)
        .build();
    let charges = measure_charges(&[existing.clone(), incoming.clone()]);
    let budget = charges[0].max(charges[1]) + 5;

    let dir = TestDir::new();
    let store = dir.open_with(|config| config.max_disk_bytes = budget);
    store.save(&existing).unwrap();
    store.save(&incoming).unwrap();

    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions), (1, 1));
    assert_eq!(store.load("ns", &existing.disk_id).unwrap(), None);
    assert_eq!(
        store.load("ns", &incoming.disk_id).unwrap(),
        Some(incoming),
        "incoming entry must never be chosen as its own eviction victim"
    );
}

#[test]
fn equal_created_at_evicts_by_namespace_then_disk_id_tie_break() {
    let now = now_ms();
    let tie_a = EntryBuilder::new("ns", "tie-a", &pattern(400, 11))
        .created(now - 5_000)
        .build();
    let tie_b = EntryBuilder::new("ns", "tie-b", &pattern(400, 12))
        .created(now - 5_000)
        .build();
    let newest = EntryBuilder::new("ns", "newest", &pattern(400, 13))
        .created(now - 4_000)
        .build();
    let charges = measure_charges(&[tie_a.clone(), tie_b.clone(), newest.clone()]);
    let budget = charges[0] + charges[1] + charges[2] - 1;

    let (victim, survivor) = if tie_a.disk_id < tie_b.disk_id {
        (&tie_a, &tie_b)
    } else {
        (&tie_b, &tie_a)
    };

    let dir = TestDir::new();
    let store = dir.open_with(|config| config.max_disk_bytes = budget);
    store.save(&tie_a).unwrap();
    store.save(&tie_b).unwrap();
    store.save(&newest).unwrap();

    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions), (2, 1));
    assert_eq!(store.load("ns", &victim.disk_id).unwrap(), None);
    assert_eq!(
        store.load("ns", &survivor.disk_id).unwrap(),
        Some(survivor.clone())
    );
    assert_eq!(store.load("ns", &newest.disk_id).unwrap(), Some(newest));
}

#[test]
fn namespace_quota_evicts_only_within_that_namespace() {
    let now = now_ms();
    let other = EntryBuilder::new("other", "key1", &pattern(400, 1))
        .created(now - 5_000)
        .build();
    let a1 = EntryBuilder::new("tenant:acme", "key1", &pattern(400, 2))
        .created(now - 4_000)
        .build();
    let a2 = EntryBuilder::new("tenant:acme", "key2", &pattern(400, 3))
        .created(now - 3_000)
        .build();
    let a3 = EntryBuilder::new("tenant:acme", "key3", &pattern(400, 4))
        .created(now - 2_000)
        .build();
    let a4 = EntryBuilder::new("tenant:acme", "key4", &pattern(400, 5))
        .created(now - 1_000)
        .build();
    let charges = measure_charges(&[a1.clone(), a2.clone(), a3.clone()]);
    let namespace_budget = charges[0] + charges[1] + charges[2] + 2;

    let mut quotas = BTreeMap::new();
    quotas.insert(
        "tenant:acme".to_string(),
        quota(Some(namespace_budget), None),
    );
    let dir = TestDir::new();
    let store = dir.open_with(|config| config.namespace_quotas = quotas);
    store.save(&other).unwrap();
    for entry in [&a1, &a2, &a3, &a4] {
        store.save(entry).unwrap();
    }
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions), (4, 1));
    assert_eq!(
        store.load("other", &other.disk_id).unwrap(),
        Some(other.clone())
    );
    assert_eq!(store.load("tenant:acme", &a1.disk_id).unwrap(), None);
    for entry in [&a2, &a3, &a4] {
        assert_eq!(
            store.load("tenant:acme", &entry.disk_id).unwrap(),
            Some(entry.clone())
        );
    }

    // Unrelated namespaces are not constrained by the tenant quota.
    let other2 = EntryBuilder::new("other", "key2", &pattern(5_000, 6))
        .created(now)
        .build();
    store.save(&other2).unwrap();
    assert_eq!(store.load("other", &other2.disk_id).unwrap(), Some(other2));

    // A namespace entry larger than the namespace quota fails without
    // touching existing entries, even though the global budget has room.
    let before = store.stats().unwrap();
    let too_big = EntryBuilder::new("tenant:acme", "too-big", &pattern(20_000, 7))
        .created(now - 9_000)
        .build();
    let error = store
        .save(&too_big)
        .expect_err("namespace quota must reject");
    assert_eq!(error.code(), "quota_exceeded");
    let after = store.stats().unwrap();
    assert_eq!(
        (after.entries, after.bytes, after.evictions, after.writes),
        (
            before.entries,
            before.bytes,
            before.evictions,
            before.writes
        )
    );
    for entry in [&a2, &a3, &a4] {
        assert_eq!(
            store.load("tenant:acme", &entry.disk_id).unwrap(),
            Some(entry.clone())
        );
    }
}

#[test]
fn namespace_scope_pattern_quotas_use_minimum_matching_bounds() {
    let mut quotas = BTreeMap::new();
    quotas.insert("*".to_string(), quota(None, Some(10)));
    quotas.insert("tenant:acme/*".to_string(), quota(None, Some(2)));
    quotas.insert("tenant:acme/app".to_string(), quota(None, Some(3)));
    quotas.insert("tenant:acme/special".to_string(), quota(None, Some(1)));
    quotas.insert("tenant:acme/zero".to_string(), quota(None, Some(0)));

    let dir = TestDir::new();
    let store = dir.open_with(|config| config.namespace_quotas = quotas);

    // "tenant:acme/special": min(10, 2, 1) = 1 entry.
    for key in ["k1", "k2"] {
        store
            .save(&EntryBuilder::new("tenant:acme/special", key, b"value").build())
            .unwrap();
    }
    assert_eq!(
        store.stats().unwrap().entries,
        1,
        "only the newest entry in tenant:acme/special survives"
    );
    assert_eq!(store.stats().unwrap().evictions, 1);

    // "tenant:acme/app": min(10, 2, 3) = 2 entries.
    for key in ["k1", "k2", "k3"] {
        store
            .save(&EntryBuilder::new("tenant:acme/app", key, b"value").build())
            .unwrap();
    }
    assert_eq!(store.stats().unwrap().entries, 3);
    assert_eq!(store.stats().unwrap().evictions, 2);

    // "tenant:acme" does not match "tenant:acme/*": only "*" applies (10 entries).
    for index in 0..3 {
        store
            .save(&EntryBuilder::new("tenant:acme", &format!("k{index}"), b"value").build())
            .unwrap();
    }
    // "other" only matches "*" (10 entries).
    for index in 0..4 {
        store
            .save(&EntryBuilder::new("other", &format!("k{index}"), b"value").build())
            .unwrap();
    }
    assert_eq!(store.stats().unwrap().entries, 10);
    assert_eq!(store.stats().unwrap().evictions, 2);

    // "tenant:acme/special" now holds 1, "tenant:acme/app" holds 2.
    let conn = dir.db();
    for (namespace, expected) in [
        ("tenant:acme/special", 1i64),
        ("tenant:acme/app", 2i64),
        ("tenant:acme", 3),
        ("other", 4),
    ] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM entries WHERE namespace = ?1",
                [namespace],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, expected, "namespace {namespace}");
    }
    drop(conn);

    // A zero-entry quota rejects all writes to that namespace without evicting anything.
    let before = store.stats().unwrap();
    let error = store
        .save(&EntryBuilder::new("tenant:acme/zero", "k1", b"value").build())
        .expect_err("zero-entry quota must reject");
    assert_eq!(error.code(), "quota_exceeded");
    let after = store.stats().unwrap();
    assert_eq!(
        (after.entries, after.bytes, after.evictions, after.writes),
        (
            before.entries,
            before.bytes,
            before.evictions,
            before.writes
        )
    );
}

#[test]
fn namespace_pattern_byte_quota_evicts_and_cleans_orphaned_blobs() {
    let now = now_ms();
    let shared_value = pattern(100_000, 61);
    let other_blob = EntryBuilder::new("other", "other", &shared_value).build();
    let b1 = EntryBuilder::new("tenant:acme/app", "b1", &shared_value)
        .created(now.saturating_sub(2_000))
        .build();
    let b2 = EntryBuilder::new("tenant:acme/app", "b2", &pattern(110_000, 62))
        .created(now)
        .build();
    let charges = measure_charges(&[b1.clone(), b2.clone()]);
    // Room for one blob entry in a namespace matched by "tenant:acme/*".
    let budget = charges[0].max(charges[1]) + 2;

    let mut quotas = BTreeMap::new();
    quotas.insert("tenant:acme/*".to_string(), quota(Some(budget), None));
    let dir = TestDir::new();
    let store = dir.open_with(|config| config.namespace_quotas = quotas);
    store.save(&other_blob).unwrap();
    store.save(&b1).unwrap();
    assert_eq!(dir.blob_files().len(), 1, "b1 dedupes with other_blob");

    // Saving b2 in the same namespace exceeds the scope quota. The older b1
    // is evicted, but its blob file stays because other_blob still references it.
    store.save(&b2).unwrap();
    assert_eq!(
        store.load("tenant:acme/app", &b1.disk_id).unwrap(),
        None,
        "b1 was evicted"
    );
    assert_eq!(
        store.load("tenant:acme/app", &b2.disk_id).unwrap(),
        Some(b2.clone())
    );
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions), (2, 1));
    assert_eq!(
        dir.blob_files().len(),
        2,
        "shared blob stays; b2 blob added"
    );

    // Deleting other_blob frees the shared blob because nothing references it.
    assert!(store.delete("other", &other_blob.disk_id).unwrap());
    assert_eq!(dir.blob_files().len(), 1);
}

#[test]
fn replacing_a_key_does_not_count_its_old_bytes_against_the_quota() {
    let now = now_ms();
    let first = EntryBuilder::new("ns", "key", &pattern(500, 1))
        .created(now - 2_000)
        .build();
    let second = EntryBuilder::new("ns", "key", &pattern(500, 2))
        .created(now - 1_000)
        .build();
    let other = EntryBuilder::new("ns", "other", &pattern(500, 3))
        .created(now - 3_000)
        .build();
    let charges = measure_charges(&[first.clone(), second.clone(), other.clone()]);
    // Budget fits "other" plus one "key" version, not two.
    let budget = charges[2] + charges[0].max(charges[1]) + 4;

    let dir = TestDir::new();
    let store = dir.open_with(|config| config.max_disk_bytes = budget);
    store.save(&other).unwrap();
    store.save(&first).unwrap();
    // Replacing the same key must fit without evicting "other".
    store.save(&second).unwrap();
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions), (2, 0));
    assert!(stats.bytes <= budget);
    assert_eq!(store.load("ns", &first.disk_id).unwrap(), Some(second));
    assert_eq!(store.load("ns", &other.disk_id).unwrap(), Some(other));
}

#[test]
fn namespace_entry_quota_evicts_oldest_entries_in_that_namespace_only() {
    let now = now_ms();
    let other = EntryBuilder::new("other", "key", b"other value")
        .created(now - 10_000)
        .build();
    let entries: Vec<_> = (0..4)
        .map(|index| {
            EntryBuilder::new("team/alpha", &format!("key{index}"), b"value")
                .created(now - 4_000 + index * 100)
                .build()
        })
        .collect();
    let mut quotas = BTreeMap::new();
    quotas.insert("team/*".to_string(), quota(None, Some(2)));
    let dir = TestDir::new();
    let store = dir.open_with(|config| config.namespace_quotas = quotas);
    store.save(&other).unwrap();
    for entry in &entries {
        store.save(entry).unwrap();
    }
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.evictions), (3, 2));
    assert_eq!(store.load("other", &other.disk_id).unwrap(), Some(other));
    assert_eq!(store.load("team/alpha", &entries[0].disk_id).unwrap(), None);
    assert_eq!(store.load("team/alpha", &entries[1].disk_id).unwrap(), None);
    for entry in &entries[2..] {
        assert_eq!(
            store.load("team/alpha", &entry.disk_id).unwrap(),
            Some(entry.clone())
        );
    }
}

#[test]
fn namespace_quota_scope_patterns_are_validated_on_open() {
    use agentcache_disk::{DiskConfig, SqliteDiskStore};

    for bad_scope in ["tenant:acme*", "a b/*", "", "/*", "a/../*", "**", "-lead/*"] {
        let dir = TestDir::new();
        let mut config: DiskConfig = dir.config();
        config
            .namespace_quotas
            .insert(bad_scope.to_string(), quota(Some(100), Some(1)));
        let err = SqliteDiskStore::open(config)
            .err()
            .expect("invalid scope must fail open");
        assert_eq!(err.code(), "invalid_input", "scope {bad_scope:?}");
        assert!(
            !dir.cache_dir().exists(),
            "invalid scope must be rejected before creating cache files"
        );
    }

    let dir = TestDir::new();
    let mut config: DiskConfig = dir.config();
    for good in ["*", "tenant:acme", "tenant:acme/*"] {
        config
            .namespace_quotas
            .insert(good.to_string(), quota(None, Some(10)));
    }
    let store = SqliteDiskStore::open(config).unwrap();
    drop(store);
}
