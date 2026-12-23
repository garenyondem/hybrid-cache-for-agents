mod common;

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use agentcache_core::{DiskStats, DiskStore, GenerationRecord};
use agentcache_disk::{
    DiskConfig, SqliteDiskStore, DEFAULT_BLOB_THRESHOLD_BYTES, DEFAULT_MAX_DISK_BYTES,
};
use common::{now_ms, pattern, EntryBuilder, TestDir};

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn store_is_send_sync_and_usable_as_trait_object() {
    assert_send_sync::<SqliteDiskStore>();
    let dir = TestDir::new();
    let store: Arc<dyn DiskStore> = Arc::new(dir.open());
    let stored = EntryBuilder::new("ns", "key", b"value").build();
    store.save(&stored).unwrap();
    let loaded = store.load("ns", &stored.disk_id).unwrap().unwrap();
    assert_eq!(loaded.entry.value, b"value");
    assert_eq!(store.stats().unwrap().entries, 1);
}

#[test]
fn default_config_values_match_documentation() {
    let config = DiskConfig::new("cache-root");
    assert_eq!(config.max_disk_bytes, DEFAULT_MAX_DISK_BYTES);
    assert_eq!(config.max_disk_bytes, 1024 * 1024 * 1024);
    assert_eq!(config.blob_threshold_bytes, DEFAULT_BLOB_THRESHOLD_BYTES);
    assert_eq!(config.blob_threshold_bytes, 64 * 1024);
    assert!(config.namespace_quotas.is_empty());
    assert!(config.keyring.is_none());
}

#[test]
fn open_reopen_persists_inline_and_blob_entries() {
    let dir = TestDir::new();
    let small_value = pattern(1024, 3);
    let large_value = pattern(200_000, 7);
    let small = EntryBuilder::new("ns:one", "small", &small_value).build();
    let large = EntryBuilder::new("ns:two", "large", &large_value)
        .tags(&["tag:a", "tag:b"])
        .subjects(&["user:1"])
        .build();

    {
        let store = dir.open();
        assert_eq!(store.cache_dir(), dir.cache_dir());
        store.save(&small).unwrap();
        store.save(&large).unwrap();
        assert_eq!(dir.blob_files().len(), 1);

        let conn = dir.db();
        let inline: (i64, Option<String>, Vec<u8>) = conn
            .query_row(
                "SELECT storage_kind, blob_name, payload FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                rusqlite::params![&small.namespace, &small.disk_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(inline.0, 0);
        assert!(inline.1.is_none());
        assert_eq!(inline.2, small_value);

        let stats = store.stats().unwrap();
        assert_eq!(stats.engine, "sqlite");
        assert!(!stats.sqlite_version.is_empty());
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.blob_files, 1);
        assert_eq!(stats.blob_bytes, large_value.len() as u64);
        assert!(
            stats.bytes > (small_value.len() + large_value.len()) as u64,
            "accounted bytes must include metadata overhead"
        );
        assert_eq!(stats.writes, 2);
        assert_eq!(stats.reads, 0);
        assert_eq!(stats.deletes, 0);
        assert_eq!(stats.evictions, 0);
        assert_eq!(stats.corruptions, 0);
        assert_eq!(stats.quarantined, 0);
        assert!(!stats.encryption_enabled);
        store.flush().unwrap();
    }

    let reopened = dir.open();
    assert_eq!(
        reopened.load("ns:one", &small.disk_id).unwrap(),
        Some(small.clone())
    );
    assert_eq!(
        reopened.load("ns:two", &large.disk_id).unwrap(),
        Some(large.clone())
    );
    assert_eq!(reopened.load("ns:two", "missing-disk-id").unwrap(), None);
    let stats = reopened.stats().unwrap();
    assert_eq!(stats.entries, 2);
    assert_eq!(stats.reads, 2);
    assert_eq!(stats.blob_files, 1);
    assert_eq!(stats.blob_bytes, large_value.len() as u64);
    // Counters are per-open, so writes start at zero after reopening.
    assert_eq!(stats.writes, 0);
    assert_eq!(stats.deletes, 0);
}

#[test]
fn threshold_boundary_is_inline_at_threshold_and_blob_above() {
    let dir = TestDir::new();
    let store = dir.open_with(|config| config.blob_threshold_bytes = 64);
    let at = EntryBuilder::new("ns", "at", &pattern(64, 1)).build();
    let below = EntryBuilder::new("ns", "below", &pattern(63, 2)).build();
    let above = EntryBuilder::new("ns", "above", &pattern(65, 3)).build();
    store.save(&at).unwrap();
    store.save(&below).unwrap();
    store.save(&above).unwrap();

    assert_eq!(dir.blob_files().len(), 1);
    let conn = dir.db();
    for entry in [&at, &below] {
        let row: (i64, Option<String>, i64, i64) = conn
            .query_row(
                "SELECT storage_kind, blob_name, LENGTH(payload), blob_size FROM entries WHERE disk_id = ?1",
                [&entry.disk_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, (0, None, entry.entry.value.len() as i64, 0));
    }
    let blob_row: (i64, Option<String>, Option<Vec<u8>>, i64) = conn
        .query_row(
            "SELECT storage_kind, blob_name, payload, blob_size FROM entries WHERE disk_id = ?1",
            [&above.disk_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(blob_row.0, 1);
    let blob_name = blob_row.1.expect("blob name");
    assert!(blob_name.ends_with(".blob"));
    assert!(blob_row.2.is_none());
    assert_eq!(blob_row.3, 65);
    assert_eq!(
        fs::read(dir.blobs_dir().join(&blob_name)).unwrap(),
        above.entry.value
    );
    drop(conn);

    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.entries, stats.blob_files, stats.blob_bytes),
        (3, 1, 65)
    );
    store.flush().unwrap();
    drop(store);

    let reopened = dir.open_with(|config| config.blob_threshold_bytes = 64);
    for entry in [&at, &below, &above] {
        assert_eq!(
            reopened.load("ns", &entry.disk_id).unwrap(),
            Some(entry.clone())
        );
    }
}

#[test]
fn zero_threshold_keeps_empty_payload_inline_and_blobs_non_empty() {
    let dir = TestDir::new();
    let store = dir.open_with(|config| config.blob_threshold_bytes = 0);
    let empty = EntryBuilder::new("ns", "empty", b"").build();
    let non_empty = EntryBuilder::new("ns", "nonempty", b"x").build();
    store.save(&empty).unwrap();
    store.save(&non_empty).unwrap();
    assert_eq!(dir.blob_files().len(), 1);
    assert_eq!(
        store.load("ns", &empty.disk_id).unwrap(),
        Some(empty.clone())
    );
    assert_eq!(
        store.load("ns", &non_empty.disk_id).unwrap(),
        Some(non_empty)
    );
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.entries, stats.blob_files, stats.blob_bytes),
        (2, 1, 1)
    );
}

#[test]
fn second_open_fails_while_lock_is_held() {
    let dir = TestDir::new();
    let store = dir.open();
    let error = SqliteDiskStore::open(dir.config())
        .err()
        .expect("second open must fail while the lock is held");
    assert!(error.is_storage());
    assert_eq!(error.code(), "storage_error");
    assert!(
        error.message().contains("lock") && error.message().contains("already held"),
        "unexpected lock error message: {}",
        error.message()
    );
    assert!(dir.cache_dir().join("cache.lock").is_file());
    drop(store);

    // The lock is released when the first store is dropped.
    let reopened = dir.open();
    drop(reopened);
    let reopened_again = dir.open();
    drop(reopened_again);
}

#[test]
fn newer_schema_version_is_rejected() {
    let dir = TestDir::new();
    {
        let store = dir.open();
        store
            .save(&EntryBuilder::new("ns", "key", b"value").build())
            .unwrap();
        store.flush().unwrap();
    }
    {
        let conn = rusqlite::Connection::open(dir.db_path()).unwrap();
        conn.execute(
            "UPDATE meta SET value = '2' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    }
    let error = SqliteDiskStore::open(dir.config())
        .err()
        .expect("newer schema version must be rejected");
    assert!(error.is_storage());
    assert!(
        error.message().contains("newer") && error.message().contains("2"),
        "unexpected schema error message: {}",
        error.message()
    );
    let conn = dir.db();
    let version: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(version, "2", "rejected open must not modify the database");
}

#[test]
fn malformed_schema_version_and_unrecognized_schema_are_rejected() {
    let dir = TestDir::new();
    {
        let store = dir.open();
        store.flush().unwrap();
    }
    {
        let conn = rusqlite::Connection::open(dir.db_path()).unwrap();
        conn.execute(
            "UPDATE meta SET value = 'not-a-version' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    }
    let error = SqliteDiskStore::open(dir.config())
        .err()
        .expect("malformed schema version must be rejected");
    assert!(error.is_storage());
    assert!(error.message().contains("schema version"));

    // A database with user tables but no meta table is not a cache database.
    let foreign = TestDir::new();
    fs::create_dir_all(foreign.cache_dir()).unwrap();
    {
        let conn = rusqlite::Connection::open(foreign.db_path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE mystery (id INTEGER PRIMARY KEY); INSERT INTO mystery VALUES (1);",
        )
        .unwrap();
    }
    let error = SqliteDiskStore::open(foreign.config())
        .err()
        .expect("unrecognized schema must be rejected");
    assert!(error.is_storage());
    assert!(error.message().contains("unrecognized"));
}

#[test]
fn counters_follow_documented_semantics() {
    let dir = TestDir::new();
    let store = dir.open();
    let alpha = EntryBuilder::new("ns", "alpha", b"alpha").build();
    let beta = EntryBuilder::new("ns", "beta", b"beta").build();

    let initial = store.stats().unwrap();
    assert_eq!(initial.entries, 0);
    assert_eq!(initial.bytes, 0);
    assert_eq!(initial.blob_files, 0);
    assert_eq!(initial.blob_bytes, 0);
    assert_eq!(initial.sqlite_version, rusqlite::version());
    assert_eq!(
        initial,
        DiskStats {
            sqlite_version: rusqlite::version().to_string(),
            ..DiskStats::default()
        }
    );

    // Misses do not increment reads.
    assert_eq!(store.load("ns", &alpha.disk_id).unwrap(), None);
    assert_eq!(store.stats().unwrap().reads, 0);

    // Entry saves and generation saves both increment writes.
    store.save(&alpha).unwrap();
    store
        .save_generation(&GenerationRecord {
            namespace: "ns".to_string(),
            kind: "ns".to_string(),
            name: "*".to_string(),
            value: 1,
        })
        .unwrap();
    let stats = store.stats().unwrap();
    assert_eq!((stats.writes, stats.reads, stats.deletes), (2, 0, 0));

    // Successful loads increment reads; generation reads do not.
    assert!(store.load("ns", &alpha.disk_id).unwrap().is_some());
    assert_eq!(store.load_generations().unwrap().len(), 1);
    let stats = store.stats().unwrap();
    assert_eq!((stats.reads, stats.entries), (1, 1));

    // Deleting an existing entry increments deletes; deleting a missing entry does not.
    assert!(store.delete("ns", &alpha.disk_id).unwrap());
    assert!(!store.delete("ns", &alpha.disk_id).unwrap());
    let stats = store.stats().unwrap();
    assert_eq!((stats.deletes, stats.entries), (1, 0));

    // Replacing an existing entry is a write, not a delete or eviction.
    store.save(&beta).unwrap();
    store.save(&beta).unwrap();
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.entries, stats.writes, stats.deletes, stats.evictions),
        (1, 4, 1, 0)
    );
    assert_eq!(stats.reads, 1);
}

#[test]
fn identical_blobs_are_deduplicated_and_removed_only_when_unreferenced() {
    let dir = TestDir::new();
    let store = dir.open();
    let large = pattern(100_000, 11);
    let first = EntryBuilder::new("ns:a", "k1", &large)
        .created(now_ms())
        .build();
    let second = EntryBuilder::new("ns:b", "k2", &large)
        .created(now_ms() + 1)
        .build();
    store.save(&first).unwrap();
    store.save(&second).unwrap();
    assert_eq!(dir.blob_files().len(), 1);
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.entries, stats.blob_files, stats.blob_bytes),
        (2, 1, large.len() as u64)
    );
    // Accounted bytes charge the payload for each referencing entry.
    assert!(stats.bytes >= 2 * large.len() as u64);

    assert!(store.delete("ns:a", &first.disk_id).unwrap());
    assert_eq!(
        dir.blob_files().len(),
        1,
        "blob is still referenced by ns:b"
    );

    // Replacing the remaining entry with the same value keeps the shared blob.
    let replacement = EntryBuilder::new("ns:b", "k2", &large).build();
    store.save(&replacement).unwrap();
    assert_eq!(dir.blob_files().len(), 1);
    assert!(replacement.entry.meta.version != second.entry.meta.version);
    let loaded = store.load("ns:b", &second.disk_id).unwrap().unwrap();
    assert_eq!(loaded.entry.meta.version, replacement.entry.meta.version);

    assert!(store.delete("ns:b", &second.disk_id).unwrap());
    assert!(dir.blob_files().is_empty());
    let stats = store.stats().unwrap();
    assert_eq!(
        (
            stats.entries,
            stats.blob_files,
            stats.blob_bytes,
            stats.bytes
        ),
        (0, 0, 0, 0)
    );
}

#[test]
fn flush_checkpoints_wal_and_preserves_data() {
    let dir = TestDir::new();
    let stored = EntryBuilder::new("ns", "key", &pattern(150_000, 5)).build();
    {
        let store = dir.open();
        store.save(&stored).unwrap();
        store.flush().unwrap();
        let wal = dir.cache_dir().join("cache.db-wal");
        if let Ok(metadata) = fs::metadata(&wal) {
            assert_eq!(metadata.len(), 0, "flush must truncate the WAL");
        }
        // Reads still work after the checkpoint.
        assert_eq!(
            store.load("ns", &stored.disk_id).unwrap(),
            Some(stored.clone())
        );
        store.flush().unwrap();
    }
    let reopened = dir.open();
    assert_eq!(reopened.load("ns", &stored.disk_id).unwrap(), Some(stored));
}

#[test]
fn save_rejects_inconsistent_checksum_or_size_metadata() {
    let dir = TestDir::new();
    let store = dir.open();
    let mut bad_checksum = EntryBuilder::new("ns", "bad-checksum", b"value").build();
    bad_checksum.entry.meta.checksum = "0".repeat(64);
    let error = store.save(&bad_checksum).unwrap_err();
    assert_eq!(error.code(), "invalid_input");

    let mut bad_size = EntryBuilder::new("ns", "bad-size", b"value").build();
    bad_size.entry.meta.size_bytes = 99;
    let error = store.save(&bad_size).unwrap_err();
    assert_eq!(error.code(), "invalid_input");

    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.writes), (0, 0));
    assert!(dir.blob_files().is_empty());
}

#[test]
fn concurrent_load_save_and_delete_stress() {
    let dir = TestDir::new();
    let store = Arc::new(dir.open_with(|config| {
        config.max_disk_bytes = 64 * 1024 * 1024;
        config.blob_threshold_bytes = 4096;
    }));
    let disk: Arc<dyn DiskStore> = store.clone();
    let threads = 8u8;
    let iterations = 25u32;
    let mut handles = Vec::new();
    for thread_id in 0..threads {
        let disk = Arc::clone(&disk);
        handles.push(std::thread::spawn(move || {
            let namespace = format!("worker:{thread_id}");
            for iteration in 0..iterations {
                let key = format!("k{}", (u32::from(thread_id) * 5 + iteration) % 10);
                let size = if iteration % 2 == 0 { 256 } else { 8192 };
                let mut value = vec![thread_id; size];
                value[0] = iteration as u8;
                let stored = EntryBuilder::new(&namespace, &key, &value).build();
                disk.save(&stored).expect("save");
                let loaded = disk
                    .load(&namespace, &stored.disk_id)
                    .expect("load")
                    .expect("just-saved entry must load");
                assert_eq!(loaded.entry.value, value);
                if iteration % 7 == 6 {
                    assert!(disk.delete(&namespace, &stored.disk_id).expect("delete"));
                }
                if iteration % 5 == 0 {
                    disk.save_generation(&GenerationRecord {
                        namespace: namespace.clone(),
                        kind: "tag".to_string(),
                        name: format!("t{}", iteration % 3),
                        value: u64::from(iteration),
                    })
                    .expect("save generation");
                }
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }

    let stats = store.stats().unwrap();
    let conn = dir.db();
    let db_entries: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .unwrap();
    let db_bytes: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(accounted_bytes), 0) FROM entries",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stats.entries, db_entries as u64);
    assert_eq!(stats.bytes, db_bytes as u64);
    assert_eq!(
        stats.writes,
        u64::from(threads) * u64::from(iterations) + u64::from(threads) * 5
    );
    assert_eq!(stats.reads, u64::from(threads) * u64::from(iterations));
    assert_eq!(stats.deletes, u64::from(threads) * 3);
    assert_eq!(stats.evictions, 0);
    assert_eq!(stats.corruptions, 0);

    // The blobs directory contains exactly the live referenced blobs.
    let blob_files = dir.blob_files();
    assert_eq!(blob_files.len() as u64, stats.blob_files);
    assert!(stats.blob_files > 0);
    drop(conn);
    for path in &blob_files {
        let name = path.file_name().unwrap().to_string_lossy();
        let referenced: i64 = dir
            .db()
            .query_row(
                "SELECT COUNT(*) FROM entries WHERE blob_name = ?1",
                [name.as_ref()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            referenced > 0,
            "orphan blob {name} left after concurrent saves"
        );
    }

    // All remaining entries load cleanly after reopening.
    drop(disk);
    drop(store);
    let reopened = dir.open();
    let content: BTreeMap<String, u64> = reopened
        .load_generations()
        .unwrap()
        .into_iter()
        .map(|record| {
            (
                format!("{}:{}", record.namespace, record.name),
                record.value,
            )
        })
        .collect();
    assert_eq!(content.len(), threads as usize * 3);
}

#[test]
fn concurrent_dedup_blob_writes_do_not_lose_committed_blobs() {
    let dir = TestDir::new();
    let store = Arc::new(dir.open_with(|config| {
        config.blob_threshold_bytes = 1024;
        config.max_disk_bytes = 1024 * 1024 * 1024;
    }));

    // Four shared content-addressed values (64 KiB each).
    let shared: Vec<Vec<u8>> = (0..4u8)
        .map(|t| pattern(64 * 1024, t.wrapping_mul(53).wrapping_add(7)))
        .collect();
    for (t, value) in shared.iter().enumerate() {
        store
            .save(&EntryBuilder::new("ns:holders", &format!("holder-{t}"), value).build())
            .unwrap();
    }

    let mut handles = Vec::new();
    // Holder threads churn delete+save on shared blobs to stress reference counts.
    for (t, value) in shared.iter().enumerate() {
        let store = store.clone();
        let value = value.clone();
        handles.push(std::thread::spawn(move || {
            for _ in 0..60 {
                let entry = EntryBuilder::new("ns:holders", &format!("holder-{t}"), &value).build();
                store.delete("ns:holders", &entry.disk_id).unwrap();
                store.save(&entry).unwrap();
            }
        }));
    }
    // Writers own private keys with the shared values: after each save, an
    // immediate load on that private key MUST return the committed value.
    for (t, shared_value) in shared.iter().enumerate() {
        for w in 0..3usize {
            let store = store.clone();
            let value = shared_value.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..40 {
                    let key = format!("own-{t}-{w}");
                    let entry = EntryBuilder::new("ns:writers", &key, &value).build();
                    store.save(&entry).unwrap();
                    let loaded = store
                        .load("ns:writers", &entry.disk_id)
                        .unwrap()
                        .expect("just-saved private row must load");
                    assert_eq!(loaded.entry.value, value);
                    // Also periodically re-save the same value without deleting.
                    if i % 5 == 0 {
                        store.save(&entry).unwrap();
                    }
                }
            }));
        }
    }
    for handle in handles {
        handle.join().unwrap();
    }

    let stats = store.stats().unwrap();
    assert_eq!(stats.corruptions, 0, "no lost/corrupt blobs");
    assert_eq!(stats.evictions, 0, "budget forbids evictions");
}

#[test]
fn concurrent_save_and_recover_do_not_race_on_blob_files() {
    let dir = TestDir::new();
    let store = Arc::new(dir.open_with(|config| {
        config.blob_threshold_bytes = 4096;
        config.max_disk_bytes = 1024 * 1024 * 1024;
    }));

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut handles = Vec::new();
    for t in 0..4u8 {
        let store = store.clone();
        handles.push(std::thread::spawn(move || {
            for i in 0..40 {
                let value = pattern(128 * 1024, t.wrapping_mul(37).wrapping_add(i as u8));
                let entry =
                    EntryBuilder::new("ns:recover-race", &format!("k-{t}-{i}"), &value).build();
                store.save(&entry).unwrap();
                let loaded = store
                    .load("ns:recover-race", &entry.disk_id)
                    .unwrap()
                    .unwrap();
                assert_eq!(loaded.entry.value, value);
            }
        }));
    }
    let recoverer = {
        let store = store.clone();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut runs = 0;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) && runs < 60 {
                store.recover().unwrap();
                runs += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        })
    };

    for handle in handles {
        handle.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    recoverer.join().unwrap();

    assert_eq!(store.stats().unwrap().corruptions, 0);
}

#[test]
fn failed_save_blob_cleanup_removes_only_unreferenced_blobs() {
    let dir = TestDir::new();
    let store = dir.open_with(|config| {
        config.blob_threshold_bytes = 1024;
        config.max_disk_bytes = 1024 * 1024 * 1024;
    });

    let shared_value = pattern(50_000, 12);
    let holder = EntryBuilder::new("ns:a", "holder", &shared_value).build();
    store.save(&holder).unwrap();
    assert_eq!(dir.blob_files().len(), 1);
    let shared_blob_path = dir.blob_files()[0].clone();

    // Install a trigger that aborts INSERTs for specific disk_ids inside the
    // DB transaction (after the blob file has already been written).
    let doomed_shared = EntryBuilder::new("ns:b", "doomed-shared", &shared_value).build();
    let unique_value = pattern(60_000, 99);
    let doomed_unique = EntryBuilder::new("ns:b", "doomed-unique", &unique_value).build();
    {
        let conn = dir.db();
        for doomed in [&doomed_shared, &doomed_unique] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER fail_{} BEFORE INSERT ON entries
                 WHEN NEW.disk_id = '{}'
                 BEGIN SELECT RAISE(ABORT, 'injected insert failure'); END;",
                &doomed.disk_id[..8],
                doomed.disk_id
            ))
            .unwrap();
        }
    }

    // Shared blob: save fails, cleanup must NOT unlink the blob still
    // referenced by committed row `holder`.
    let err = store.save(&doomed_shared).unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert!(shared_blob_path.exists(), "referenced blob kept");
    assert_eq!(
        store.load("ns:a", &holder.disk_id).unwrap(),
        Some(holder.clone())
    );
    assert_eq!(store.load("ns:b", &doomed_shared.disk_id).unwrap(), None);

    // Unique blob: save fails, cleanup removes the new blob since zero committed
    // rows reference it.
    let err = store.save(&doomed_unique).unwrap_err();
    assert_eq!(err.code(), "storage_error");
    assert_eq!(dir.blob_files(), vec![shared_blob_path]);
    assert_eq!(store.stats().unwrap().entries, 1);
    assert_eq!(store.stats().unwrap().corruptions, 0);
}

#[cfg(unix)]
mod unix_permission_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(path: &std::path::Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn unix_directories_and_files_have_private_permissions() {
        let dir = TestDir::new();
        // Pre-create directories with permissive modes to prove open tightens them.
        fs::create_dir_all(dir.blobs_dir()).unwrap();
        fs::create_dir_all(dir.quarantine_dir()).unwrap();
        fs::set_permissions(dir.cache_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(dir.blobs_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(dir.quarantine_dir(), fs::Permissions::from_mode(0o755)).unwrap();

        let store = dir.open_with(|config| config.blob_threshold_bytes = 64);
        assert_eq!(mode_of(&dir.cache_dir()), 0o700);
        assert_eq!(mode_of(&dir.blobs_dir()), 0o700);
        assert_eq!(mode_of(&dir.quarantine_dir()), 0o700);
        assert_eq!(mode_of(&dir.cache_dir().join("cache.lock")), 0o600);
        assert_eq!(mode_of(&dir.db_path()), 0o600);

        let blob_entry = EntryBuilder::new("ns:perm", "blob", &pattern(2048, 5)).build();
        store.save(&blob_entry).unwrap();

        // Trigger inline and blob quarantine records.
        let inline = EntryBuilder::new("ns:perm", "inline", b"inline-permission").build();
        store.save(&inline).unwrap();
        {
            let conn = dir.db();
            conn.execute(
                "UPDATE entries SET payload = ?1 WHERE disk_id = ?2",
                rusqlite::params![b"tampered".to_vec(), &inline.disk_id],
            )
            .unwrap();
        }
        assert!(store.load("ns:perm", &inline.disk_id).unwrap().is_none());
        // Corrupt the blob file and load it too.
        for blob_path in dir.blob_files() {
            let mut bytes = fs::read(&blob_path).unwrap();
            bytes[0] ^= 0xff;
            fs::write(&blob_path, &bytes).unwrap();
        }
        assert!(store
            .load("ns:perm", &blob_entry.disk_id)
            .unwrap()
            .is_none());

        store.flush().unwrap();

        // Loosen db and check that flush/open best-effort restores 0600.
        fs::set_permissions(dir.db_path(), fs::Permissions::from_mode(0o644)).unwrap();
        store.flush().unwrap();
        assert_eq!(mode_of(&dir.db_path()), 0o600);
        drop(store);

        // Reopen tightens any loosened directory permissions again.
        fs::set_permissions(dir.blobs_dir(), fs::Permissions::from_mode(0o755)).unwrap();
        let reopened = dir.open_with(|config| config.blob_threshold_bytes = 64);
        assert_eq!(mode_of(&dir.blobs_dir()), 0o700);
        assert_eq!(mode_of(&dir.db_path()), 0o600);
        for suffix in ["cache.db-wal", "cache.db-shm"] {
            let p = dir.cache_dir().join(suffix);
            if p.exists() {
                assert_eq!(mode_of(&p), 0o600, "{suffix} mode");
            }
        }
        for path in dir.quarantine_files() {
            assert_eq!(
                mode_of(&path),
                0o600,
                "quarantine file {} mode",
                path.display()
            );
        }

        // A fresh blob written by the reopened store is born 0600.
        let fresh_blob = EntryBuilder::new("ns:perm", "fresh-blob", &pattern(2048, 9)).build();
        reopened.save(&fresh_blob).unwrap();
        for path in dir.blob_files() {
            assert_eq!(mode_of(&path), 0o600, "blob {} mode", path.display());
        }
    }
}
