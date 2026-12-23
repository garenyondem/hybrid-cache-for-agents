mod common;

use std::fs;
use std::path::PathBuf;

use agentcache_core::{DiskStore, GenerationRecord};
use agentcache_disk::{SqliteDiskStore, MAX_QUARANTINE_FILES};
use common::{now_ms, pattern, EntryBuilder, TestDir};

fn quarantine_records(dir: &TestDir) -> Vec<(PathBuf, serde_json::Value)> {
    dir.quarantine_files()
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .map(|path| {
            let bytes = fs::read(&path).expect("read quarantine record");
            let json: serde_json::Value = serde_json::from_slice(&bytes).expect("quarantine JSON");
            (path, json)
        })
        .collect()
}

#[test]
fn corrupt_inline_payload_is_quarantined_and_removed() {
    let dir = TestDir::new();
    let victim = EntryBuilder::new(
        "ns:recover",
        "victim",
        b"INLINE-PAYLOAD-SENTINEL-0123456789",
    )
    .build();
    let other = EntryBuilder::new("ns:recover", "other", b"other-value").build();
    {
        let store = dir.open();
        store.save(&victim).unwrap();
        store.save(&other).unwrap();
        store.flush().unwrap();
    }
    {
        let conn = rusqlite::Connection::open(dir.db_path()).unwrap();
        let mut payload: Vec<u8> = conn
            .query_row(
                "SELECT payload FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                rusqlite::params![&victim.namespace, &victim.disk_id],
                |row| row.get(0),
            )
            .unwrap();
        payload[0] ^= 0xff;
        conn.execute(
            "UPDATE entries SET payload = ?1 WHERE namespace = ?2 AND disk_id = ?3",
            rusqlite::params![payload, &victim.namespace, &victim.disk_id],
        )
        .unwrap();
    }

    let store = dir.open();
    // Startup recovery does not scan payloads, so corruption is counted lazily.
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.corruptions, stats.quarantined, stats.entries),
        (0, 0, 2)
    );

    assert_eq!(store.load("ns:recover", &victim.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(
        (
            stats.corruptions,
            stats.quarantined,
            stats.entries,
            stats.reads
        ),
        (1, 1, 1, 0)
    );
    let records = quarantine_records(&dir);
    assert_eq!(records.len(), 1);
    let (_, record) = &records[0];
    assert_eq!(record["namespace"], "ns:recover");
    assert_eq!(record["disk_id"], victim.disk_id.as_str());
    assert_eq!(record["reason"], "checksum mismatch");
    assert_eq!(record["storage_kind"], 0);
    assert!(record["payload_hex"].is_string());
    assert!(record["blob_copy"].is_null());

    // The corrupt row is gone: a second load is a plain miss without new counts.
    assert_eq!(store.load("ns:recover", &victim.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.corruptions, stats.quarantined, stats.entries),
        (1, 1, 1)
    );
    assert_eq!(dir.quarantine_files().len(), 1);

    // Other entries keep working.
    assert_eq!(
        store.load("ns:recover", &other.disk_id).unwrap(),
        Some(other.clone())
    );
    let stats = store.stats().unwrap();
    assert_eq!((stats.reads, stats.corruptions), (1, 1));
}

#[test]
fn corrupt_blob_file_is_quarantined_and_removed() {
    let dir = TestDir::new();
    let large_value = pattern(150_000, 21);
    let victim = EntryBuilder::new("ns:recover", "victim", &large_value).build();
    let other = EntryBuilder::new("ns:recover", "other", b"other small value").build();
    {
        let store = dir.open();
        store.save(&victim).unwrap();
        store.save(&other).unwrap();
        store.flush().unwrap();
    }
    assert_eq!(dir.blob_files().len(), 1);
    let blob_path = dir.blob_files()[0].clone();
    let mut bytes = fs::read(&blob_path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::write(&blob_path, bytes).unwrap();

    let store = dir.open();
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.corruptions, stats.quarantined, stats.blob_files),
        (0, 0, 1)
    );
    assert_eq!(store.load("ns:recover", &victim.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(
        (
            stats.corruptions,
            stats.quarantined,
            stats.entries,
            stats.blob_files,
            stats.blob_bytes
        ),
        (1, 1, 1, 0, 0)
    );
    assert!(
        dir.blob_files().is_empty(),
        "orphaned corrupt blob must be removed"
    );

    let files = dir.quarantine_files();
    assert_eq!(files.len(), 2, "expected a JSON record and a blob copy");
    let records = quarantine_records(&dir);
    assert_eq!(records.len(), 1);
    let (_, record) = &records[0];
    assert_eq!(record["reason"], "checksum mismatch");
    assert_eq!(record["storage_kind"], 1);
    assert_eq!(record["blob_size"], large_value.len() as i64);
    let copy_name = record["blob_copy"].as_str().expect("blob copy name");
    let copy = fs::read(dir.quarantine_dir().join(copy_name)).unwrap();
    assert_eq!(copy.len(), large_value.len());

    // Second load does not recount; the other entry still loads.
    assert_eq!(store.load("ns:recover", &victim.disk_id).unwrap(), None);
    assert_eq!(store.stats().unwrap().corruptions, 1);
    assert_eq!(
        store.load("ns:recover", &other.disk_id).unwrap(),
        Some(other)
    );
}

#[test]
fn truncated_blob_is_detected_as_corruption() {
    let dir = TestDir::new();
    let value = pattern(160_000, 23);
    let victim = EntryBuilder::new("ns:trunc", "victim", &value).build();
    {
        let store = dir.open();
        store.save(&victim).unwrap();
        store.flush().unwrap();
    }
    let blob_path = dir.blob_files()[0].clone();
    let bytes = fs::read(&blob_path).unwrap();
    fs::write(&blob_path, &bytes[..bytes.len() / 2]).unwrap();

    let store = dir.open();
    // Recovery must keep the referenced (now truncated) blob file.
    assert!(blob_path.exists());
    assert_eq!(store.load("ns:trunc", &victim.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(
        (
            stats.corruptions,
            stats.quarantined,
            stats.entries,
            stats.blob_files
        ),
        (1, 1, 0, 0)
    );
    assert!(
        !blob_path.exists(),
        "corrupt blob is removed after entry removal"
    );
    let records = quarantine_records(&dir);
    assert_eq!(records.len(), 1);
    assert!(
        records[0].1["reason"].as_str().unwrap().contains("bytes"),
        "expected size mismatch reason, got {}",
        records[0].1["reason"]
    );
    let copy_name = records[0].1["blob_copy"].as_str().expect("blob copy");
    assert_eq!(
        fs::metadata(dir.quarantine_dir().join(copy_name))
            .unwrap()
            .len(),
        (bytes.len() / 2) as u64
    );
}

#[test]
fn missing_blob_file_is_treated_as_corruption() {
    let dir = TestDir::new();
    let value = pattern(120_000, 29);
    let victim = EntryBuilder::new("ns:missing", "victim", &value).build();
    {
        let store = dir.open();
        store.save(&victim).unwrap();
        store.flush().unwrap();
    }
    let blob_path = dir.blob_files()[0].clone();
    fs::remove_file(&blob_path).unwrap();

    let store = dir.open();
    assert_eq!(store.load("ns:missing", &victim.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(
        (
            stats.corruptions,
            stats.quarantined,
            stats.entries,
            stats.blob_files
        ),
        (1, 1, 0, 0)
    );
    let records = quarantine_records(&dir);
    assert_eq!(records.len(), 1);
    assert!(
        records[0].1["reason"].as_str().unwrap().contains("missing"),
        "unexpected reason: {}",
        records[0].1["reason"]
    );
    assert!(records[0].1["blob_copy"].is_null());
    assert_eq!(dir.quarantine_files().len(), 1);
    // A second load is a quiet miss.
    assert_eq!(store.load("ns:missing", &victim.disk_id).unwrap(), None);
    assert_eq!(store.stats().unwrap().corruptions, 1);
}

#[test]
fn malformed_metadata_is_quarantined_and_removed() {
    let dir = TestDir::new();
    let victim = EntryBuilder::new("ns:meta", "victim", b"value").build();
    {
        let store = dir.open();
        store.save(&victim).unwrap();
        store.flush().unwrap();
    }
    {
        let conn = rusqlite::Connection::open(dir.db_path()).unwrap();
        conn.execute(
            "UPDATE entries SET meta_json = '{not valid json' WHERE disk_id = ?1",
            [&victim.disk_id],
        )
        .unwrap();
    }
    let store = dir.open();
    assert_eq!(store.load("ns:meta", &victim.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.corruptions, stats.quarantined, stats.entries),
        (1, 1, 0)
    );
    let records = quarantine_records(&dir);
    assert_eq!(records.len(), 1);
    assert!(records[0].1["reason"]
        .as_str()
        .unwrap()
        .contains("malformed"));
    assert_eq!(store.load("ns:meta", &victim.disk_id).unwrap(), None);
    assert_eq!(store.stats().unwrap().corruptions, 1);
}

#[test]
fn recover_removes_tmp_files_and_orphan_blobs_but_keeps_referenced_blobs() {
    let dir = TestDir::new();
    let live_value = pattern(100_000, 31);
    let live = EntryBuilder::new("ns:cleanup", "live", &live_value).build();
    {
        let store = dir.open();
        store.save(&live).unwrap();
        store.flush().unwrap();
    }
    let blob_path = dir.blob_files()[0].clone();
    let blobs_dir = dir.blobs_dir();
    let cache_tmp = dir.cache_dir().join("suite_b_orphan_cache.tmp");
    let blob_tmp = blobs_dir.join("suite_b_orphan_blob.tmp");
    let orphan_blob = blobs_dir.join("suite_b_orphan_blob.blob");
    let quarantine_tmp = dir.quarantine_dir().join("suite_b_orphan.tmp");
    fs::write(&cache_tmp, b"stale temp data").unwrap();
    fs::write(&blob_tmp, b"stale temp data").unwrap();
    fs::write(&orphan_blob, b"unreferenced blob data").unwrap();
    fs::write(&quarantine_tmp, b"stale quarantine temp").unwrap();

    // open() calls recover() automatically.
    let store = dir.open();
    assert!(!cache_tmp.exists());
    assert!(!blob_tmp.exists());
    assert!(!orphan_blob.exists());
    assert!(!quarantine_tmp.exists());
    assert!(blob_path.exists(), "referenced blob must never be deleted");
    assert_eq!(dir.blob_files(), vec![blob_path.clone()]);
    assert_eq!(
        store.load("ns:cleanup", &live.disk_id).unwrap(),
        Some(live.clone())
    );

    // Explicit recover() reports the counts for new junk.
    let second_tmp = blobs_dir.join("second.tmp");
    let second_orphan = blobs_dir.join("second_orphan.blob");
    fs::write(&second_tmp, b"tmp").unwrap();
    fs::write(&second_orphan, b"orphan").unwrap();
    let report = store.recover().unwrap();
    assert_eq!(report.removed_temp_files, 1);
    assert_eq!(report.removed_orphan_blobs, 1);
    assert_eq!(report.removed_expired_entries, 0);
    assert_eq!(report.removed_quarantine_files, 0);
    assert_eq!(report.quarantined_entries, 0);
    assert!(!second_tmp.exists());
    assert!(!second_orphan.exists());
    assert!(blob_path.exists());
    assert_eq!(store.load("ns:cleanup", &live.disk_id).unwrap(), Some(live));

    // Nothing left to clean.
    let report = store.recover().unwrap();
    assert_eq!(report, agentcache_disk::RecoveryReport::default());
}

#[test]
fn recover_prunes_quarantine_to_cap_and_removes_tmp_files() {
    let dir = TestDir::new();
    let store = dir.open();
    let quarantine_dir = dir.quarantine_dir();
    let total = MAX_QUARANTINE_FILES + 5;
    for index in 0..total {
        let numeric = 1_000u64 + index as u64;
        let stem = format!("{numeric:016}-{index:016x}");
        fs::write(quarantine_dir.join(format!("{stem}.json")), b"{}").unwrap();
        fs::write(quarantine_dir.join(format!("{stem}.blob.bin")), b"x").unwrap();
    }
    fs::write(quarantine_dir.join("leftover.tmp"), b"tmp").unwrap();
    let report = store.recover().unwrap();
    assert_eq!(report.removed_temp_files, 1);
    assert_eq!(report.removed_quarantine_files, 5);
    let records = quarantine_records(&dir);
    assert_eq!(records.len(), MAX_QUARANTINE_FILES);
    let oldest = format!("{:016}-{:016x}.json", 1_000u64, 0u32);
    let newest_stem = format!("{:016}-{:016x}", 1_000u64 + (total - 1) as u64, total - 1);
    assert!(!quarantine_dir.join(oldest).exists());
    assert!(!quarantine_dir
        .join(format!("{:016}-{:016x}.blob.bin", 1_000u64, 0u32))
        .exists());
    assert!(quarantine_dir.join(format!("{newest_stem}.json")).exists());
    assert!(quarantine_dir
        .join(format!("{newest_stem}.blob.bin"))
        .exists());
}

#[test]
fn recover_keeps_expired_entries_and_prune_removes_them() {
    let dir = TestDir::new();
    let now = now_ms();
    let expired_plain = EntryBuilder::new("ns:expire", "expired-plain", b"old")
        .fresh_until(now.saturating_sub(10_000))
        .build();
    let expired_blob = EntryBuilder::new("ns:expire", "expired-blob", &pattern(100_000, 37))
        .fresh_until(now.saturating_sub(10_000))
        .stale_until(Some(now.saturating_sub(5_000)))
        .subjects(&["user:9"])
        .build();
    let live_stale = EntryBuilder::new("ns:expire", "live-stale", b"stale but valid")
        .fresh_until(now.saturating_sub(1_000))
        .stale_until(Some(now + 600_000))
        .build();
    let live_fresh = EntryBuilder::new("ns:expire", "live-fresh", b"fresh").build();
    let generation = GenerationRecord {
        namespace: "ns:expire".to_string(),
        kind: "ns".to_string(),
        name: "*".to_string(),
        value: 4,
    };
    {
        let store = dir.open();
        store.save_generation(&generation).unwrap();
        store.save(&expired_plain).unwrap();
        store.save(&expired_blob).unwrap();
        store.save(&live_stale).unwrap();
        store.save(&live_fresh).unwrap();
        store.flush().unwrap();
    }
    assert_eq!(dir.blob_files().len(), 1);

    // open() runs recover(), which never deletes expired rows (uses no clock).
    let store = dir.open();
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.blob_files), (4, 1));
    assert_eq!(store.load_generations().unwrap(), vec![generation.clone()]);
    assert_eq!(
        store.load("ns:expire", &expired_plain.disk_id).unwrap(),
        Some(expired_plain.clone())
    );
    assert_eq!(
        store.load("ns:expire", &expired_blob.disk_id).unwrap(),
        Some(expired_blob.clone())
    );
    assert_eq!(
        store.load("ns:expire", &live_stale.disk_id).unwrap(),
        Some(live_stale.clone())
    );
    assert_eq!(
        store.load("ns:expire", &live_fresh.disk_id).unwrap(),
        Some(live_fresh.clone())
    );

    // Explicit prune_expired removes expired rows and their unreferenced blobs.
    assert_eq!(store.prune_expired(now_ms()).unwrap(), 2);
    let stats = store.stats().unwrap();
    assert_eq!((stats.entries, stats.blob_files), (2, 0));
    assert!(dir.blob_files().is_empty());
    assert_eq!(
        store.load("ns:expire", &expired_plain.disk_id).unwrap(),
        None
    );
    assert_eq!(
        store.load("ns:expire", &expired_blob.disk_id).unwrap(),
        None
    );
    assert_eq!(
        store.load("ns:expire", &live_stale.disk_id).unwrap(),
        Some(live_stale)
    );
    assert_eq!(
        store.load("ns:expire", &live_fresh.disk_id).unwrap(),
        Some(live_fresh)
    );
    assert_eq!(store.load_generations().unwrap(), vec![generation]);
    // Subjects of pruned expired entries were removed with their entries.
    assert_eq!(
        store
            .delete_subjects("ns:expire", &["user:9".to_string()])
            .unwrap(),
        0
    );
}

#[test]
fn reopen_keeps_database_consistent_when_recovery_runs_twice() {
    let dir = TestDir::new();
    let stored = EntryBuilder::new("ns", "key", b"value").build();
    {
        let store = dir.open();
        store.save(&stored).unwrap();
        let first = store.recover().unwrap();
        assert_eq!(first.removed_expired_entries, 0);
        let second = store.recover().unwrap();
        assert_eq!(second.removed_expired_entries, 0);
    }
    {
        let store = SqliteDiskStore::open(dir.config()).unwrap();
        assert_eq!(store.load("ns", &stored.disk_id).unwrap(), Some(stored));
    }
}

#[test]
fn runtime_quarantine_cap_is_enforced_without_reopen() {
    let dir = TestDir::new();
    let store = dir.open_with(|config| config.blob_threshold_bytes = 1024);

    const TOTAL: usize = 150;
    let mut entries = Vec::with_capacity(TOTAL);
    for index in 0..TOTAL {
        let value = pattern(2048, index as u8);
        let entry = EntryBuilder::new("ns:cap", &format!("blob-{index}"), &value).build();
        store.save(&entry).unwrap();
        entries.push(entry);
    }
    assert_eq!(dir.blob_files().len(), TOTAL);

    // Corrupt every blob file in place, then load each on the SAME open store
    // (no drop, reopen, or recover() call).
    let blob_paths: Vec<std::path::PathBuf> = {
        let conn = dir.db();
        let mut statement = conn
            .prepare("SELECT blob_name FROM entries WHERE namespace = 'ns:cap'")
            .unwrap();
        let mapped = statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap();
        let mut paths = Vec::new();
        for name in mapped {
            paths.push(dir.blobs_dir().join(name.unwrap()));
        }
        paths
    };
    for path in &blob_paths {
        let mut bytes = fs::read(path).unwrap();
        bytes[0] ^= 0xff;
        fs::write(path, bytes).unwrap();
    }
    for entry in &entries {
        assert_eq!(store.load("ns:cap", &entry.disk_id).unwrap(), None);
    }

    let stats = store.stats().unwrap();
    assert_eq!(stats.corruptions, TOTAL as u64);
    assert_eq!(stats.quarantined, TOTAL as u64);

    let files = dir.quarantine_files();
    let json_count = files
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .count();
    let bin_files: Vec<_> = files
        .iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "bin"))
        .collect();
    assert!(
        json_count <= MAX_QUARANTINE_FILES,
        "expected <= {MAX_QUARANTINE_FILES} quarantine records at runtime, got {json_count}"
    );
    assert_eq!(json_count, MAX_QUARANTINE_FILES);
    assert!(bin_files.len() <= MAX_QUARANTINE_FILES);
    assert_eq!(
        bin_files.len(),
        json_count,
        "every remaining .blob.bin should belong to a retained .json"
    );
}

#[test]
fn recover_removes_unpaired_quarantine_blob_copies() {
    let dir = TestDir::new();
    {
        let _store = dir.open();
    }
    let quarantine_dir = dir.quarantine_dir();
    let paired_stem = "0000000000001234-aaaaaaaaaaaaaaaa";
    fs::write(
        quarantine_dir.join(format!("{paired_stem}.json")),
        b"{\"namespace\":\"ns\"}",
    )
    .unwrap();
    fs::write(
        quarantine_dir.join(format!("{paired_stem}.blob.bin")),
        b"paired-copy",
    )
    .unwrap();
    let orphan_one = quarantine_dir.join("0000000000001000-bbbbbbbbbbbbbbbb.blob.bin");
    let orphan_two = quarantine_dir.join("orphan-crash-leftover.blob.bin");
    fs::write(&orphan_one, b"orphan").unwrap();
    fs::write(&orphan_two, b"orphan").unwrap();

    let store = dir.open();
    assert!(!orphan_one.exists(), "open()->recover() removed orphan 1");
    assert!(!orphan_two.exists(), "open()->recover() removed orphan 2");
    assert!(quarantine_dir.join(format!("{paired_stem}.json")).exists());
    assert!(quarantine_dir
        .join(format!("{paired_stem}.blob.bin"))
        .exists());

    // Explicit recover removes later unpaired .blob.bin files too.
    let late_orphan = quarantine_dir.join("late-orphan.blob.bin");
    fs::write(&late_orphan, b"orphan").unwrap();
    let report = store.recover().unwrap();
    assert!(!late_orphan.exists());
    assert_eq!(report.removed_quarantine_files, 1);
    assert_eq!(report.removed_expired_entries, 0);
}

#[test]
fn quarantined_counter_only_counts_successful_quarantine_writes() {
    let dir = TestDir::new();
    let victim = EntryBuilder::new("ns:qfail", "victim", b"secret-value").build();
    let store = dir.open();
    store.save(&victim).unwrap();

    // Replace quarantine/ directory with a regular file so quarantine write fails.
    fs::remove_dir_all(dir.quarantine_dir()).unwrap();
    fs::write(dir.quarantine_dir(), b"not a directory").unwrap();

    {
        let conn = dir.db();
        conn.execute(
            "UPDATE entries SET payload = ?1 WHERE namespace = ?2 AND disk_id = ?3",
            rusqlite::params![b"corrupted".to_vec(), &victim.namespace, &victim.disk_id],
        )
        .unwrap();
    }

    assert_eq!(store.load("ns:qfail", &victim.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(stats.corruptions, 1);
    assert_eq!(stats.quarantined, 0, "no quarantine copy was written");
    assert_eq!(stats.entries, 0, "corrupt row still removed");
}

#[test]
fn delete_and_erase_purge_matching_quarantine_records() {
    let dir = TestDir::new();
    let store = dir.open_with(|config| config.blob_threshold_bytes = 1024);

    let q1 = EntryBuilder::new("ns:q", "k1", b"q1-inline-value")
        .subjects(&["subj-a"])
        .build();
    let q2 = EntryBuilder::new("ns:q", "k2", &pattern(100_000, 11))
        .subjects(&["subj-b"])
        .build();
    let q3 = EntryBuilder::new("ns:q", "k3", b"q3-inline-value")
        .subjects(&["subj-b", "subj-c"])
        .build();
    let q4 = EntryBuilder::new("ns:other", "k1", b"q4-inline-value")
        .subjects(&["subj-a"])
        .build();
    let q5 = EntryBuilder::new("ns:other", "k2", b"q5-inline-value")
        .subjects(&["subj-b"])
        .build();

    // Save and quarantine all five by corrupting checksums in meta_json (keeps
    // payload intact, and corrupt blob file for q2 to exercise .blob.bin).
    for entry in [&q1, &q2, &q3, &q4, &q5] {
        store.save(entry).unwrap();
    }
    {
        let conn = dir.db();
        for entry in [&q1, &q3, &q4, &q5] {
            let meta_json: String = conn
                .query_row(
                    "SELECT meta_json FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                    rusqlite::params![&entry.namespace, &entry.disk_id],
                    |row| row.get(0),
                )
                .unwrap();
            let mut meta: serde_json::Value = serde_json::from_str(&meta_json).unwrap();
            meta["checksum"] = serde_json::Value::String("0".repeat(64));
            let updated = serde_json::to_string(&meta).unwrap();
            conn.execute(
                "UPDATE entries SET meta_json = ?1 WHERE namespace = ?2 AND disk_id = ?3",
                rusqlite::params![updated, &entry.namespace, &entry.disk_id],
            )
            .unwrap();
        }
        // Corrupt q2's blob file directly (also checksum mismatch, blob_bytes kept).
        let blob_name: String = conn
            .query_row(
                "SELECT blob_name FROM entries WHERE namespace = 'ns:q' AND disk_id = ?1",
                [&q2.disk_id],
                |row| row.get(0),
            )
            .unwrap();
        let path = dir.blobs_dir().join(blob_name);
        let mut bytes = fs::read(&path).unwrap();
        bytes[10] ^= 0xff;
        fs::write(path, bytes).unwrap();
    }

    for entry in [&q1, &q2, &q3, &q4, &q5] {
        assert_eq!(store.load(&entry.namespace, &entry.disk_id).unwrap(), None);
    }
    let initial = quarantine_records(&dir);
    assert_eq!(initial.len(), 5);
    assert_eq!(
        dir.quarantine_files()
            .iter()
            .filter(|p| p.to_string_lossy().ends_with(".blob.bin"))
            .count(),
        1
    );

    // 1. Subject erase in ns:q removes only ns:q quarantine records whose
    //    meta_json.subjects intersect the erased subjects, plus .blob.bin.
    assert_eq!(
        store
            .delete_subjects("ns:q", &["subj-b".to_string()])
            .unwrap(),
        0
    );
    let remaining: std::collections::BTreeSet<String> = quarantine_records(&dir)
        .into_iter()
        .map(|(_, json)| json["disk_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        remaining,
        std::collections::BTreeSet::from([
            q1.disk_id.clone(),
            q4.disk_id.clone(),
            q5.disk_id.clone(),
        ]),
        "q2 and q3 purged; other subjects and other namespaces left intact"
    );
    assert_eq!(
        dir.quarantine_files()
            .iter()
            .filter(|p| p.to_string_lossy().ends_with(".blob.bin"))
            .count(),
        0,
        "paired .blob.bin removed with its .json record"
    );

    // 2. `delete` purges quarantine records matching (namespace, disk_id),
    //    even alongside a live row and when no live row exists.
    let live_q1 = EntryBuilder::new("ns:q", "k1", b"reborn-live").build();
    assert_eq!(live_q1.disk_id, q1.disk_id);
    store.save(&live_q1).unwrap();
    assert!(store.delete("ns:q", &q1.disk_id).unwrap());
    assert_eq!(
        quarantine_records(&dir).len(),
        2,
        "delete removed q1 quarantine record and live row"
    );
    // Deleting q4 (whose live row is already gone) still purges its quarantine record.
    assert!(!store.delete("ns:other", &q4.disk_id).unwrap());
    let remaining_after_delete: std::collections::BTreeSet<String> = quarantine_records(&dir)
        .into_iter()
        .map(|(_, json)| json["disk_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        remaining_after_delete,
        std::collections::BTreeSet::from([q5.disk_id.clone()])
    );

    // 3. Namespace erase purges quarantine records of that namespace even when
    //    no live rows remain, and survives reopen.
    assert_eq!(store.delete_namespace("ns:other").unwrap(), 0);
    assert!(quarantine_records(&dir).is_empty());
    drop(store);

    let reopened = dir.open_with(|config| config.blob_threshold_bytes = 1024);
    assert!(quarantine_records(&dir).is_empty());
    assert_eq!(reopened.stats().unwrap().corruptions, 0);
}
