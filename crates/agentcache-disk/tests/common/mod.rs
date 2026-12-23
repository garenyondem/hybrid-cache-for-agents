#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentcache_core::{sha256_hex, Clock, DiskStore, Entry, EntryMeta, Provenance, StoredEntry};
use agentcache_disk::{DiskConfig, SqliteDiskStore};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Temporary directory that is removed when dropped.
pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new() -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "agentcache-disk-test-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create test directory");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.path.join("cache")
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.cache_dir().join("blobs")
    }

    pub fn quarantine_dir(&self) -> PathBuf {
        self.cache_dir().join("quarantine")
    }

    pub fn db_path(&self) -> PathBuf {
        self.cache_dir().join("cache.db")
    }

    pub fn config(&self) -> DiskConfig {
        DiskConfig::new(self.cache_dir())
    }

    pub fn open(&self) -> SqliteDiskStore {
        SqliteDiskStore::open(self.config()).expect("open store")
    }

    pub fn open_with(&self, edit: impl FnOnce(&mut DiskConfig)) -> SqliteDiskStore {
        let mut config = self.config();
        edit(&mut config);
        SqliteDiskStore::open(config).expect("open store")
    }

    /// Top-level files currently present in `blobs/`.
    pub fn blob_files(&self) -> Vec<PathBuf> {
        list_files(&self.blobs_dir())
    }

    /// Top-level files currently present in `quarantine/`.
    pub fn quarantine_files(&self) -> Vec<PathBuf> {
        list_files(&self.quarantine_dir())
    }

    /// Opens an independent SQLite connection to the cache database, typically
    /// for inspecting rows or applying test tampering after the store closes.
    pub fn db(&self) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(self.db_path()).expect("open inspect db");
        conn.busy_timeout(Duration::from_secs(5))
            .expect("set busy timeout");
        conn
    }
}

impl Default for TestDir {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn list_files(dir: &Path) -> Vec<PathBuf> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Vec::new(),
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    files
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_millis() as u64
}

/// Manually controlled clock for `HybridCache` tests.
pub struct ManualClock {
    now_ms: AtomicU64,
}

impl ManualClock {
    pub fn new(now_ms: u64) -> Self {
        Self {
            now_ms: AtomicU64::new(now_ms),
        }
    }

    pub fn set(&self, now_ms: u64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

/// Deterministic pseudo-random byte pattern of `len` bytes.
pub fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| {
            seed.wrapping_add((index % 251) as u8)
                .wrapping_add(((index / 251) % 239) as u8)
        })
        .collect()
}

/// Builder for test [`StoredEntry`] values.
pub struct EntryBuilder {
    namespace: String,
    key: String,
    value: Vec<u8>,
    created_at_ms: u64,
    fresh_until_ms: u64,
    stale_until_ms: Option<u64>,
    tags: Vec<String>,
    subjects: Vec<String>,
}

impl EntryBuilder {
    pub fn new(namespace: &str, key: &str, value: &[u8]) -> Self {
        let now = now_ms();
        Self {
            namespace: namespace.to_string(),
            key: key.to_string(),
            value: value.to_vec(),
            created_at_ms: now,
            fresh_until_ms: now.saturating_add(600_000),
            stale_until_ms: None,
            tags: Vec::new(),
            subjects: Vec::new(),
        }
    }

    pub fn created(mut self, created_at_ms: u64) -> Self {
        self.created_at_ms = created_at_ms;
        self
    }

    pub fn fresh_until(mut self, fresh_until_ms: u64) -> Self {
        self.fresh_until_ms = fresh_until_ms;
        self
    }

    pub fn stale_until(mut self, stale_until_ms: Option<u64>) -> Self {
        self.stale_until_ms = stale_until_ms;
        self
    }

    pub fn tags(mut self, tags: &[&str]) -> Self {
        self.tags = tags.iter().map(|tag| (*tag).to_string()).collect();
        self
    }

    pub fn subjects(mut self, subjects: &[&str]) -> Self {
        self.subjects = subjects
            .iter()
            .map(|subject| (*subject).to_string())
            .collect();
        self
    }

    pub fn build(self) -> StoredEntry {
        let namespace = self.namespace;
        let key = self.key;
        let value = self.value;
        let checksum = sha256_hex(&value);
        let version_source = format!(
            "version:{namespace}:{key}:{}:{checksum}",
            self.created_at_ms
        );
        let version = sha256_hex(version_source.as_bytes())[..32].to_string();
        let meta = EntryMeta {
            content_type: "application/octet-stream".to_string(),
            size_bytes: value.len() as u64,
            created_at_ms: self.created_at_ms,
            fresh_until_ms: self.fresh_until_ms,
            stale_until_ms: self.stale_until_ms,
            version,
            checksum,
            tags: self.tags.clone(),
            subjects: self.subjects.clone(),
            provenance: Provenance::default(),
            persisted: true,
            namespace_generation: 0,
            tag_generations: self.tags.iter().map(|tag| (tag.clone(), 0)).collect(),
            subject_generations: self
                .subjects
                .iter()
                .map(|subject| (subject.clone(), 0))
                .collect(),
        };
        StoredEntry {
            disk_id: sha256_hex(format!("disk:{namespace}:{key}").as_bytes()),
            namespace,
            key_hash: sha256_hex(format!("hash:{key}").as_bytes()),
            entry: Entry { meta, value },
        }
    }
}

/// Saves `entries` into a throwaway store and returns each entry's accounted
/// bytes in the same order.
pub fn measure_charges(entries: &[StoredEntry]) -> Vec<u64> {
    let dir = TestDir::new();
    let store = dir.open();
    for entry in entries {
        store.save(entry).expect("probe save");
    }
    let charges = {
        let conn = dir.db();
        entries
            .iter()
            .map(|entry| {
                let value: i64 = conn
                    .query_row(
                        "SELECT accounted_bytes FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                        rusqlite::params![&entry.namespace, &entry.disk_id],
                        |row| row.get(0),
                    )
                    .expect("accounted_bytes row");
                value as u64
            })
            .collect()
    };
    store.flush().expect("probe flush");
    drop(store);
    charges
}

/// Asserts that none of `markers` occurs in any file under `root`.
pub fn assert_no_plaintext(root: &Path, markers: &[&[u8]]) {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            assert_no_plaintext(&path, markers);
        } else if path.is_file() {
            // The exclusive lock held on cache.lock blocks reads on Windows;
            // the lock file never contains cached data.
            if path.file_name().is_some_and(|name| name == "cache.lock") {
                continue;
            }
            let bytes = fs::read(&path).expect("read file for plaintext scan");
            for marker in markers {
                let found = bytes.windows(marker.len()).any(|window| window == *marker);
                assert!(!found, "plaintext marker found in {}", path.display());
            }
        }
    }
}
