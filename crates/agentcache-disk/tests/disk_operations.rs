mod common;

use std::fs;

use agentcache_core::{DiskStore, GenerationRecord};
use common::{now_ms, pattern, EntryBuilder, TestDir};

fn generation(namespace: &str, kind: &str, name: &str, value: u64) -> GenerationRecord {
    GenerationRecord {
        namespace: namespace.to_string(),
        kind: kind.to_string(),
        name: name.to_string(),
        value,
    }
}

#[test]
fn generation_records_persist_across_reopen_and_upsert() {
    let dir = TestDir::new();
    let records = vec![
        generation("ns:a", "ns", "*", 3),
        generation("ns:a", "tag", "prompt:v1", 7),
        generation("ns:a", "subject", "user:42", 2),
        generation("ns:b", "tag", "prompt:v1", 9),
        generation("ns:b", "subject", "user:big", u64::MAX - 5),
    ];
    {
        let store = dir.open();
        for record in &records {
            store.save_generation(record).unwrap();
        }
        assert_eq!(store.stats().unwrap().writes, records.len() as u64);
        store
            .save_generation(&generation("ns:a", "tag", "prompt:v1", 8))
            .unwrap();
        store
            .save_generation(&generation("ns:a", "ns", "*", 4))
            .unwrap();
        store.flush().unwrap();
    }
    let store = dir.open();
    let expected = vec![
        generation("ns:a", "ns", "*", 4),
        generation("ns:a", "subject", "user:42", 2),
        generation("ns:a", "tag", "prompt:v1", 8),
        generation("ns:b", "subject", "user:big", u64::MAX - 5),
        generation("ns:b", "tag", "prompt:v1", 9),
    ];
    assert_eq!(store.load_generations().unwrap(), expected);
    // Generation reads are not entry reads.
    let stats = store.stats().unwrap();
    assert_eq!((stats.reads, stats.writes), (0, 0));
}

#[test]
fn save_generation_validates_kind_namespace_and_name() {
    let dir = TestDir::new();
    let store = dir.open();
    for bad in [
        generation("bad namespace", "tag", "t", 1),
        generation("ns", "unknown", "x", 1),
        generation("ns", "ns", "not-star", 1),
        generation("ns", "ns", "*extra", 1),
        generation("ns", "tag", "bad tag", 1),
        generation("ns", "subject", "", 1),
    ] {
        let error = store.save_generation(&bad).unwrap_err();
        assert_eq!(error.code(), "invalid_input", "record {bad:?}");
    }
    assert!(store.load_generations().unwrap().is_empty());
    assert_eq!(store.stats().unwrap().writes, 0);
}

#[test]
fn delete_subjects_removes_matching_entries_and_cleans_blobs() {
    let dir = TestDir::new();
    let shared_value = pattern(120_000, 31);
    let both = EntryBuilder::new("ns", "both", &shared_value)
        .subjects(&["user:1", "user:2"])
        .build();
    let s2 = EntryBuilder::new("ns", "s2", b"second")
        .subjects(&["user:2"])
        .build();
    let s2_blob = EntryBuilder::new("ns", "s2-blob", &pattern(130_000, 32))
        .subjects(&["user:2"])
        .build();
    let s3 = EntryBuilder::new("ns", "s3", b"third")
        .subjects(&["user:3"])
        .build();
    let other_ns = EntryBuilder::new("ns:other", "both", &shared_value)
        .subjects(&["user:2"])
        .build();

    let store = dir.open();
    for entry in [&both, &s2, &s2_blob, &s3, &other_ns] {
        store.save(entry).unwrap();
    }
    assert_eq!(dir.blob_files().len(), 2, "shared blob plus s2-blob");

    let removed = store
        .delete_subjects("ns", &["user:2".to_string()])
        .unwrap();
    assert_eq!(removed, 3);
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.deletes), (2, 3));
    assert_eq!(dir.blob_files().len(), 1, "only the shared blob remains");
    let remaining_blob = dir.blob_files()[0].clone();
    assert_eq!(
        remaining_blob.file_name().unwrap().to_string_lossy(),
        format!("{}.blob", both.entry.meta.checksum)
    );

    // Another namespace's entry with the same subject and shared blob is untouched.
    assert_eq!(
        store.load("ns:other", &other_ns.disk_id).unwrap(),
        Some(other_ns.clone())
    );
    assert_eq!(store.load("ns", &s3.disk_id).unwrap(), Some(s3.clone()));
    assert_eq!(store.load("ns", &s2.disk_id).unwrap(), None);
    assert_eq!(store.load("ns", &s2_blob.disk_id).unwrap(), None);
    assert_eq!(store.load("ns", &both.disk_id).unwrap(), None);

    // Subject index was cleaned: repeating the erase removes nothing.
    assert_eq!(
        store
            .delete_subjects("ns", &["user:2".to_string()])
            .unwrap(),
        0
    );
    assert_eq!(store.delete_subjects("ns", &[]).unwrap(), 0);
    assert_eq!(
        store
            .delete_subjects("ns", &["user:3".to_string()])
            .unwrap(),
        1
    );
    assert_eq!(store.stats().unwrap().entries, 1);
    assert_eq!(store.stats().unwrap().deletes, 4);

    // Deleting the last reference to the shared blob removes its file.
    assert!(store.delete("ns:other", &other_ns.disk_id).unwrap());
    assert!(dir.blob_files().is_empty());
}

#[test]
fn delete_subjects_removes_subject_index_rows() {
    let dir = TestDir::new();
    let store = dir.open();
    let entry = EntryBuilder::new("ns", "key", b"value")
        .subjects(&["user:1"])
        .build();
    store.save(&entry).unwrap();
    {
        let conn = dir.db();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM subjects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }
    // Overwriting with an entry without subjects clears the old index rows.
    let replacement = EntryBuilder::new("ns", "key", b"new value").build();
    store.save(&replacement).unwrap();
    {
        let conn = dir.db();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM subjects", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
    assert_eq!(
        store
            .delete_subjects("ns", &["user:1".to_string()])
            .unwrap(),
        0
    );
    assert_eq!(
        store.load("ns", &replacement.disk_id).unwrap(),
        Some(replacement)
    );
}

#[test]
fn delete_namespace_removes_entries_but_keeps_generations_and_other_namespaces() {
    let dir = TestDir::new();
    let shared_value = pattern(90_000, 41);
    let a1 = EntryBuilder::new("ns:a", "k1", &shared_value)
        .subjects(&["user:1"])
        .build();
    let a2 = EntryBuilder::new("ns:a", "k2", b"small a2").build();
    let b1 = EntryBuilder::new("ns:b", "k1", &shared_value)
        .subjects(&["user:1"])
        .build();
    let ns_generation = generation("ns:a", "ns", "*", 5);
    let subject_generation = generation("ns:a", "subject", "user:1", 2);
    {
        let store = dir.open();
        store.save_generation(&ns_generation).unwrap();
        store.save_generation(&subject_generation).unwrap();
        for entry in [&a1, &a2, &b1] {
            store.save(entry).unwrap();
        }
        assert_eq!(dir.blob_files().len(), 1);

        assert_eq!(store.delete_namespace("ns:a").unwrap(), 2);
        let stats = store.stats().unwrap();
        assert_eq!((stats.entries, stats.blob_files, stats.deletes), (1, 1, 2));
        assert_eq!(store.delete_namespace("ns:a").unwrap(), 0);
        assert_eq!(store.delete_namespace("missing").unwrap(), 0);
        assert_eq!(
            store.load_generations().unwrap(),
            vec![ns_generation.clone(), subject_generation.clone()]
        );
        assert_eq!(store.load("ns:a", &a1.disk_id).unwrap(), None);
        assert_eq!(store.load("ns:a", &a2.disk_id).unwrap(), None);
        assert_eq!(
            store.load("ns:b", &b1.disk_id).unwrap(),
            Some(b1.clone()),
            "other namespace sharing the content-addressed blob still loads"
        );
        store.flush().unwrap();
    }

    let reopened = dir.open();
    assert_eq!(
        reopened.load_generations().unwrap(),
        vec![ns_generation, subject_generation]
    );
    assert_eq!(
        reopened.load("ns:b", &b1.disk_id).unwrap(),
        Some(b1.clone())
    );
    assert_eq!(reopened.load("ns:a", &a1.disk_id).unwrap(), None);
    assert_eq!(dir.blob_files().len(), 1);

    // Removing the last namespace that references the shared blob removes the file.
    assert_eq!(reopened.delete_namespace("ns:b").unwrap(), 1);
    assert!(dir.blob_files().is_empty());
    assert_eq!(reopened.load_generations().unwrap().len(), 2);
}

#[test]
fn prune_expired_respects_fresh_and_stale_boundaries_and_ignores_tags() {
    let dir = TestDir::new();
    let store = dir.open();
    let now = now_ms();
    let cutoff = now + 1_000;

    // Expired: stale window exists and has elapsed.
    let e1 = EntryBuilder::new("ns", "e1", b"expired-1")
        .created(cutoff - 5_000)
        .fresh_until(cutoff - 4_000)
        .stale_until(Some(cutoff - 3_000))
        .subjects(&["user:9"])
        .build();
    // Expired: no stale window and fresh window elapsed (blob payload).
    let e2 = EntryBuilder::new("ns", "e2", &pattern(100_000, 51))
        .created(cutoff - 5_000)
        .fresh_until(cutoff - 4_000)
        .build();
    // Boundary: now == stale_until is expired.
    let e3 = EntryBuilder::new("ns", "e3", b"expired-boundary")
        .created(cutoff - 5_000)
        .fresh_until(cutoff - 4_000)
        .stale_until(Some(cutoff))
        .build();
    // Boundary: now == fresh_until with no stale window is expired.
    let e4 = EntryBuilder::new("ns", "e4", b"expired-fresh-boundary")
        .created(cutoff - 5_000)
        .fresh_until(cutoff)
        .build();
    // Still stale at the cutoff (stale_until is exclusive).
    let stale = EntryBuilder::new("ns", "stale", b"stale-but-valid")
        .created(cutoff - 5_000)
        .fresh_until(cutoff - 1_000)
        .stale_until(Some(cutoff + 1))
        .build();
    // Fresh at the cutoff; tags must not cause removal.
    let fresh = EntryBuilder::new("ns", "fresh", b"fresh")
        .created(cutoff - 5_000)
        .fresh_until(cutoff + 1_000)
        .tags(&["tag:a", "tag:b"])
        .build();
    // Future freshness with an inconsistent past stale window is still fresh
    // under core classification and must not be removed.
    let inconsistent = EntryBuilder::new("ns", "inconsistent", b"future-fresh")
        .created(cutoff - 5_000)
        .fresh_until(cutoff + 1_000)
        .stale_until(Some(cutoff - 500))
        .tags(&["tag:a"])
        .build();

    let ns_generation = generation("ns", "ns", "*", 12);
    store.save_generation(&ns_generation).unwrap();
    for entry in [&e1, &e2, &e3, &e4, &stale, &fresh, &inconsistent] {
        store.save(entry).unwrap();
    }
    assert_eq!(store.stats().unwrap().entries, 7);
    assert_eq!(dir.blob_files().len(), 1);

    let removed = store.prune_expired(cutoff).unwrap();
    assert_eq!(removed, 4);
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.deletes, stats.blob_files), (3, 4, 0));
    assert!(dir.blob_files().is_empty());
    for expired in [&e1, &e2, &e3, &e4] {
        assert_eq!(store.load("ns", &expired.disk_id).unwrap(), None);
    }
    for kept in [&stale, &fresh, &inconsistent] {
        assert_eq!(
            store.load("ns", &kept.disk_id).unwrap(),
            Some(kept.clone()),
            "entry {} must survive prune at the cutoff",
            kept.disk_id
        );
    }
    // The subject index row for the expired entry is gone.
    assert_eq!(
        store
            .delete_subjects("ns", &["user:9".to_string()])
            .unwrap(),
        0
    );
    // Generations are never removed by prune.
    assert_eq!(
        store.load_generations().unwrap(),
        vec![ns_generation.clone()]
    );

    // At u64::MAX every remaining entry has expired.
    assert_eq!(store.prune_expired(u64::MAX).unwrap(), 3);
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.deletes), (0, 7));
    assert!(store.load_generations().unwrap().len() == 1);
    store.flush().unwrap();
    drop(store);

    // Reopen keeps the pruned state and generation records.
    let reopened = dir.open();
    assert_eq!(reopened.stats().unwrap().entries, 0);
    assert_eq!(reopened.load_generations().unwrap(), vec![ns_generation]);
}

#[test]
fn prune_expired_before_stale_window_keeps_entries() {
    let dir = TestDir::new();
    let store = dir.open();
    let now = now_ms();
    let cutoff = now + 100_000;
    let entry = EntryBuilder::new("ns", "key", b"value")
        .created(cutoff - 10_000)
        .fresh_until(cutoff + 1_000)
        .stale_until(Some(cutoff + 5_000))
        .build();
    store.save(&entry).unwrap();
    assert_eq!(store.prune_expired(cutoff).unwrap(), 0);
    assert_eq!(
        store.load("ns", &entry.disk_id).unwrap(),
        Some(entry.clone())
    );
    // Once the stale window elapses the entry is removed.
    assert_eq!(store.prune_expired(cutoff + 5_000).unwrap(), 1);
    assert_eq!(store.load("ns", &entry.disk_id).unwrap(), None);
    assert_eq!(store.stats().unwrap().deletes, 1);
}

#[test]
fn delete_blob_entry_removes_its_file_but_inline_entries_have_none() {
    let dir = TestDir::new();
    let store = dir.open();
    let inline = EntryBuilder::new("ns", "inline", b"small").build();
    let blob = EntryBuilder::new("ns", "blob", &pattern(80_000, 71)).build();
    store.save(&inline).unwrap();
    store.save(&blob).unwrap();
    assert_eq!(dir.blob_files().len(), 1);
    assert!(store.delete("ns", &inline.disk_id).unwrap());
    assert_eq!(dir.blob_files().len(), 1);
    assert!(store.delete("ns", &blob.disk_id).unwrap());
    assert!(dir.blob_files().is_empty());
    assert_eq!(store.stats().unwrap().deletes, 2);
    let conn = dir.db();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
    // Cache directories and db file exist as documented.
    assert!(dir.cache_dir().join("cache.db").is_file());
    assert!(dir.cache_dir().join("cache.lock").is_file());
    assert!(dir.blobs_dir().is_dir());
    assert!(dir.quarantine_dir().is_dir());
    assert!(fs::metadata(dir.cache_dir().join("cache.lock")).is_ok());
}

#[test]
fn timestamps_saturate_in_sqlite_and_prune_uses_exact_u64_metadata() {
    let dir = TestDir::new();
    let store = dir.open();

    let above_i64 = i64::MAX as u64 + 50_000;
    let e_u64max = EntryBuilder::new("ns", "u64max", b"u64max")
        .created(u64::MAX)
        .fresh_until(u64::MAX)
        .build();
    let e_stale_u64max = EntryBuilder::new("ns", "stale-u64max", b"stale-u64max")
        .created(1_000)
        .fresh_until(5_000)
        .stale_until(Some(u64::MAX))
        .build();
    let e_above_i64 = EntryBuilder::new("ns", "above-i64", b"above-i64")
        .created(above_i64)
        .fresh_until(above_i64)
        .build();
    let e_expired = EntryBuilder::new("ns", "expired", b"expired")
        .created(1_000)
        .fresh_until(5_000)
        .stale_until(Some(8_000))
        .build();

    for entry in [&e_u64max, &e_stale_u64max, &e_above_i64, &e_expired] {
        store.save(entry).unwrap();
    }

    // SQLite index columns saturate at i64::MAX and never wrap negative.
    {
        let conn = dir.db();
        let cols: (i64, i64, Option<i64>) = conn
            .query_row(
                "SELECT created_at_ms, fresh_until_ms, stale_until_ms FROM entries
                 WHERE namespace = 'ns' AND disk_id = ?1",
                [&e_u64max.disk_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(cols, (i64::MAX, i64::MAX, None));
        let stale_col: Option<i64> = conn
            .query_row(
                "SELECT stale_until_ms FROM entries WHERE namespace = 'ns' AND disk_id = ?1",
                [&e_stale_u64max.disk_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_col, Some(i64::MAX));

        // meta_json keeps exact u64 timestamps.
        let loaded = store.load("ns", &e_u64max.disk_id).unwrap().unwrap();
        assert_eq!(loaded.entry.meta.fresh_until_ms, u64::MAX);
        assert_eq!(loaded.entry.meta.created_at_ms, u64::MAX);
    }

    // At now=10_000 only e_expired has both windows elapsed.
    assert_eq!(store.prune_expired(10_000).unwrap(), 1);
    assert!(store.load("ns", &e_expired.disk_id).unwrap().is_none());
    assert!(store.load("ns", &e_stale_u64max.disk_id).unwrap().is_some());

    // At now=i64::MAX + 100, e_above_i64 (fresh until i64::MAX + 50_000) is still fresh.
    let near_max = i64::MAX as u64 + 100;
    assert_eq!(store.prune_expired(near_max).unwrap(), 0);
    assert!(store.load("ns", &e_above_i64.disk_id).unwrap().is_some());

    // Past e_above_i64 freshness, but still before u64::MAX.
    assert_eq!(store.prune_expired(above_i64).unwrap(), 1);
    assert!(store.load("ns", &e_above_i64.disk_id).unwrap().is_none());
    assert_eq!(store.prune_expired(i64::MAX as u64 + 1_000_000).unwrap(), 0);

    // u64::MAX is the exact exclusive boundary for the u64::MAX entries.
    assert_eq!(store.prune_expired(u64::MAX - 1).unwrap(), 0);
    assert_eq!(store.prune_expired(u64::MAX).unwrap(), 2);
    assert_eq!(store.stats().unwrap().entries, 0);
}
