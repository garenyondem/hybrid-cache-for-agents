mod common;

use std::collections::BTreeMap;
use std::fs;

use agentcache_core::DiskStore;
use agentcache_disk::KeyRing;
use common::{assert_no_plaintext, pattern, EntryBuilder, TestDir};

fn key_hex(byte: u8) -> String {
    format!("{byte:02x}").repeat(32)
}

fn keyring(active: &str, entries: &[(&str, &str)]) -> KeyRing {
    let keys: BTreeMap<String, String> = entries
        .iter()
        .map(|(id, key)| ((*id).to_string(), (*key).to_string()))
        .collect();
    KeyRing::from_hex(active, &keys).expect("valid key ring")
}

struct EncryptedRow {
    disk_id: String,
    encoding: i64,
    key_id: Option<String>,
    nonce: Option<Vec<u8>>,
    payload: Option<Vec<u8>>,
    blob_size: i64,
}

fn encrypted_rows(dir: &TestDir) -> Vec<EncryptedRow> {
    let conn = dir.db();
    let mut statement = conn
        .prepare(
            "SELECT disk_id, encoding, key_id, nonce, payload, blob_size FROM entries ORDER BY disk_id",
        )
        .unwrap();
    let rows = statement
        .query_map([], |row| {
            Ok(EncryptedRow {
                disk_id: row.get(0)?,
                encoding: row.get(1)?,
                key_id: row.get(2)?,
                nonce: row.get(3)?,
                payload: row.get(4)?,
                blob_size: row.get(5)?,
            })
        })
        .unwrap();
    rows.map(|row| row.unwrap()).collect()
}

#[test]
fn encrypted_roundtrip_hides_plaintext_and_reports_encryption() {
    let dir = TestDir::new();
    let k1 = key_hex(0x11);
    let blob_marker = b"AGENTCACHE-ENCRYPTED-BLOB-MARKER-9f3a2b";
    let inline_marker = b"AGENTCACHE-ENCRYPTED-INLINE-MARKER-7c1d4e";
    let large_value = blob_marker.repeat(4000);
    let small = EntryBuilder::new("ns:enc", "small", inline_marker).build();
    let large = EntryBuilder::new("ns:enc", "large", &large_value).build();

    {
        let store = dir.open_with(|config| {
            config.keyring = Some(keyring("k1", &[("k1", &k1)]));
        });
        assert!(store.stats().unwrap().encryption_enabled);
        store.save(&small).unwrap();
        store.save(&large).unwrap();
        store.flush().unwrap();

        assert_eq!(dir.blob_files().len(), 1);
        assert_eq!(
            fs::metadata(&dir.blob_files()[0]).unwrap().len(),
            large_value.len() as u64 + 16,
            "encrypted blob file holds ciphertext plus the AEAD tag"
        );
        drop(store);
    }

    assert_no_plaintext(
        &dir.cache_dir(),
        &[blob_marker.as_slice(), inline_marker.as_slice()],
    );

    let rows = encrypted_rows(&dir);
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row.encoding, 1);
        assert_eq!(row.key_id.as_deref(), Some("k1"));
        assert_eq!(row.nonce.as_ref().map(Vec::len), Some(24));
        if let Some(payload) = &row.payload {
            assert_eq!(payload.len(), inline_marker.len() + 16);
            assert_eq!(row.blob_size, 0);
        } else {
            assert_eq!(row.blob_size, large_value.len() as i64 + 16);
        }
    }

    let reopened = dir.open_with(|config| {
        config.keyring = Some(keyring("k1", &[("k1", &k1)]));
    });
    assert_eq!(
        reopened.load("ns:enc", &small.disk_id).unwrap(),
        Some(small)
    );
    assert_eq!(
        reopened.load("ns:enc", &large.disk_id).unwrap(),
        Some(large)
    );
    let stats = reopened.stats().unwrap();
    assert!(stats.encryption_enabled);
    assert_eq!((stats.entries, stats.reads, stats.corruptions), (2, 2, 0));
}

#[test]
fn encrypted_entry_is_corrupt_when_keyring_lacks_its_key_id() {
    let dir = TestDir::new();
    let k1 = key_hex(0x22);
    let stored = EntryBuilder::new("ns", "secret", b"top secret payload").build();
    {
        let store = dir.open_with(|config| {
            config.keyring = Some(keyring("k1", &[("k1", &k1)]));
        });
        store.save(&stored).unwrap();
        store.flush().unwrap();
        assert!(store.load("ns", &stored.disk_id).unwrap().is_some());
    }

    // A configured key ring that lacks the row's key id treats the entry as
    // corrupt rather than failing the whole store.
    let k2 = key_hex(0x33);
    let wrong_ring = dir.open_with(|config| {
        config.keyring = Some(keyring("k2", &[("k2", &k2)]));
    });
    assert_eq!(wrong_ring.load("ns", &stored.disk_id).unwrap(), None);
    let stats = wrong_ring.stats().unwrap();
    assert_eq!(
        (
            stats.corruptions,
            stats.quarantined,
            stats.entries,
            stats.reads
        ),
        (1, 1, 0, 0)
    );
    assert_eq!(wrong_ring.load("ns", &stored.disk_id).unwrap(), None);
    assert_eq!(wrong_ring.stats().unwrap().corruptions, 1);
    assert_no_plaintext(&dir.quarantine_dir(), &[b"top secret payload"]);
}

#[test]
fn keyless_open_of_encrypted_database_fails_closed_and_preserves_all_values() {
    use agentcache_disk::SqliteDiskStore;

    let dir = TestDir::new();
    let k1 = key_hex(0x24);
    let inline_value = b"INLINE-ENCRYPTED-CANARY-7d9e2f".to_vec();
    let blob_value = pattern(180_000, 41);
    let inline_entry = EntryBuilder::new("ns:enc", "inline", &inline_value).build();
    let blob_entry = EntryBuilder::new("ns:enc", "blob", &blob_value).build();

    {
        let store = dir.open_with(|config| {
            config.blob_threshold_bytes = 4096;
            config.keyring = Some(keyring("k1", &[("k1", &k1)]));
        });
        store.save(&inline_entry).unwrap();
        store.save(&blob_entry).unwrap();
        store.flush().unwrap();
        {
            let conn = dir.db();
            let mode: String = conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'encryption_mode'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(mode, "enabled");
        }
    }

    assert_eq!(dir.quarantine_files().len(), 0);
    let db_before = fs::read(dir.db_path()).unwrap();
    let blobs_before = dir.blob_files();

    // 1. Keyless open fails immediately with policy_violation and does not
    //    modify cache.db, WAL, blobs, or quarantine.
    for _ in 0..2 {
        let err = SqliteDiskStore::open(dir.config())
            .err()
            .expect("keyless open must fail");
        assert_eq!(err.code(), "policy_violation");
        assert!(!err.message().contains(&k1));
    }
    assert_eq!(
        fs::read(dir.db_path()).unwrap(),
        db_before,
        "cache.db untouched"
    );
    assert!(
        !dir.cache_dir().join("cache.db-wal").exists(),
        "no WAL written"
    );
    assert_eq!(dir.blob_files(), blobs_before, "blobs untouched");
    assert!(dir.quarantine_files().is_empty(), "nothing quarantined");

    // 2. Legacy database without the meta key but with encrypted rows is also
    //    detected via encoding = 1 and refused without touching anything.
    {
        let conn = dir.db();
        conn.execute("DELETE FROM meta WHERE key = 'encryption_mode'", [])
            .unwrap();
    }
    let db_after_key_delete = fs::read(dir.db_path()).unwrap();
    let err = SqliteDiskStore::open(dir.config())
        .err()
        .expect("keyless open without meta key must still fail");
    assert_eq!(err.code(), "policy_violation");
    assert_eq!(
        fs::read(dir.db_path()).unwrap(),
        db_after_key_delete,
        "legacy detection refusal must not write to cache.db"
    );
    assert!(dir.quarantine_files().is_empty());

    // 3. Reopening with the keyring sets encryption_mode back to enabled and
    //    reads all original inline and blob values with zero corruptions.
    let reopened = dir.open_with(|config| {
        config.blob_threshold_bytes = 4096;
        config.keyring = Some(keyring("k1", &[("k1", &k1)]));
    });
    assert_eq!(
        reopened.load("ns:enc", &inline_entry.disk_id).unwrap(),
        Some(inline_entry)
    );
    assert_eq!(
        reopened.load("ns:enc", &blob_entry.disk_id).unwrap(),
        Some(blob_entry)
    );
    let stats = reopened.stats().unwrap();
    assert_eq!(
        (
            stats.entries,
            stats.corruptions,
            stats.quarantined,
            stats.reads
        ),
        (2, 0, 0, 2)
    );
    assert!(stats.encryption_enabled);
    drop(reopened);

    let conn = dir.db();
    let mode: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'encryption_mode'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mode, "enabled");
}

#[test]
fn wrong_key_material_with_matching_key_id_fails_aead() {
    let dir = TestDir::new();
    let k1 = key_hex(0x44);
    let marker = b"AEAD-WRONG-KEY-BLOB-MARKER";
    let value = marker.repeat(6000);
    let stored = EntryBuilder::new("ns", "secret", &value).build();
    {
        let store = dir.open_with(|config| {
            config.keyring = Some(keyring("k1", &[("k1", &k1)]));
        });
        store.save(&stored).unwrap();
        store.flush().unwrap();
    }
    assert_eq!(dir.blob_files().len(), 1);

    let wrong_key = key_hex(0x45);
    let store = dir.open_with(|config| {
        config.keyring = Some(keyring("k1", &[("k1", &wrong_key)]));
    });
    assert_eq!(store.load("ns", &stored.disk_id).unwrap(), None);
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
        dir.blob_files().is_empty(),
        "corrupt encrypted blob is removed"
    );
    let files = dir.quarantine_files();
    assert_eq!(files.len(), 2);
    let json_path = files
        .iter()
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .unwrap();
    let record: serde_json::Value = serde_json::from_slice(&fs::read(json_path).unwrap()).unwrap();
    assert!(
        record["reason"].as_str().unwrap().contains("AEAD"),
        "unexpected reason: {}",
        record["reason"]
    );
    assert_no_plaintext(&dir.quarantine_dir(), &[marker.as_slice()]);
}

#[test]
fn encrypted_inline_ciphertext_tampering_fails_authentication() {
    let dir = TestDir::new();
    let k1 = key_hex(0x52);
    let stored = EntryBuilder::new("ns", "inline", b"tamper me please, encrypted inline").build();
    {
        let store = dir.open_with(|config| {
            config.keyring = Some(keyring("k1", &[("k1", &k1)]));
        });
        store.save(&stored).unwrap();
        store.flush().unwrap();
    }
    {
        let conn = rusqlite::Connection::open(dir.db_path()).unwrap();
        let mut payload: Vec<u8> = conn
            .query_row(
                "SELECT payload FROM entries WHERE disk_id = ?1",
                [&stored.disk_id],
                |row| row.get(0),
            )
            .unwrap();
        payload[3] ^= 0x01;
        conn.execute(
            "UPDATE entries SET payload = ?1 WHERE disk_id = ?2",
            rusqlite::params![payload, &stored.disk_id],
        )
        .unwrap();
    }
    let store = dir.open_with(|config| {
        config.keyring = Some(keyring("k1", &[("k1", &k1)]));
    });
    assert_eq!(store.load("ns", &stored.disk_id).unwrap(), None);
    let stats = store.stats().unwrap();
    assert_eq!(
        (stats.corruptions, stats.quarantined, stats.entries),
        (1, 1, 0)
    );
    let json_path = dir
        .quarantine_files()
        .into_iter()
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .unwrap();
    let record: serde_json::Value = serde_json::from_slice(&fs::read(json_path).unwrap()).unwrap();
    assert!(record["reason"].as_str().unwrap().contains("AEAD"));
    assert_no_plaintext(&dir.quarantine_dir(), &[b"tamper me please"]);
}

#[test]
fn key_rotation_reads_old_entries_and_writes_with_active_key() {
    let dir = TestDir::new();
    let k1 = key_hex(0x55);
    let k2 = key_hex(0x66);
    let old_inline = EntryBuilder::new("ns:rotate", "old-inline", b"old inline value").build();
    let old_blob = EntryBuilder::new("ns:rotate", "old-blob", &pattern(120_000, 13)).build();
    {
        let store = dir.open_with(|config| {
            config.keyring = Some(keyring("k1", &[("k1", &k1)]));
        });
        store.save(&old_inline).unwrap();
        store.save(&old_blob).unwrap();
        store.flush().unwrap();
    }

    let rotated = dir.open_with(|config| {
        config.keyring = Some(keyring("k2", &[("k1", &k1), ("k2", &k2)]));
    });
    assert_eq!(
        rotated.load("ns:rotate", &old_inline.disk_id).unwrap(),
        Some(old_inline.clone())
    );
    assert_eq!(
        rotated.load("ns:rotate", &old_blob.disk_id).unwrap(),
        Some(old_blob.clone())
    );
    let new_inline = EntryBuilder::new("ns:rotate", "new-inline", b"new inline value").build();
    let new_blob = EntryBuilder::new("ns:rotate", "new-blob", &pattern(130_000, 17)).build();
    rotated.save(&new_inline).unwrap();
    rotated.save(&new_blob).unwrap();
    rotated.flush().unwrap();
    {
        let conn = dir.db();
        for (entry, expected_key_id) in [
            (&old_inline, "k1"),
            (&old_blob, "k1"),
            (&new_inline, "k2"),
            (&new_blob, "k2"),
        ] {
            let key_id: Option<String> = conn
                .query_row(
                    "SELECT key_id FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                    rusqlite::params![&entry.namespace, &entry.disk_id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(key_id.as_deref(), Some(expected_key_id));
        }
    }
    drop(rotated);

    // With only k2 configured, new entries load and old entries are corrupt.
    let only_k2 = dir.open_with(|config| {
        config.keyring = Some(keyring("k2", &[("k2", &k2)]));
    });
    assert_eq!(
        only_k2.load("ns:rotate", &new_inline.disk_id).unwrap(),
        Some(new_inline)
    );
    assert_eq!(
        only_k2.load("ns:rotate", &new_blob.disk_id).unwrap(),
        Some(new_blob)
    );
    assert_eq!(
        only_k2.load("ns:rotate", &old_inline.disk_id).unwrap(),
        None
    );
    assert_eq!(only_k2.load("ns:rotate", &old_blob.disk_id).unwrap(), None);
    let stats = only_k2.stats().unwrap();
    assert_eq!(
        (stats.corruptions, stats.quarantined, stats.entries),
        (2, 2, 2)
    );
}

#[test]
fn plaintext_entries_remain_readable_after_enabling_encryption() {
    let dir = TestDir::new();
    let k1 = key_hex(0x71);
    let legacy = EntryBuilder::new("ns", "legacy", b"legacy plaintext").build();
    {
        let store = dir.open();
        store.save(&legacy).unwrap();
        store.flush().unwrap();
    }
    let store = dir.open_with(|config| {
        config.keyring = Some(keyring("k1", &[("k1", &k1)]));
    });
    assert_eq!(
        store.load("ns", &legacy.disk_id).unwrap(),
        Some(legacy.clone())
    );
    let fresh = EntryBuilder::new("ns", "fresh", b"new ciphertext").build();
    store.save(&fresh).unwrap();
    assert_eq!(store.load("ns", &fresh.disk_id).unwrap(), Some(fresh));
    let rows = encrypted_rows(&dir);
    let legacy_encoding = rows
        .iter()
        .find(|row| row.disk_id == legacy.disk_id)
        .map(|row| row.encoding)
        .unwrap();
    assert_eq!(legacy_encoding, 0);
    assert!(rows.iter().any(|row| row.encoding == 1));
}
