//! SQLite-backed disk store with blob files, optional AEAD encryption,
//! quotas, corruption quarantine, and startup recovery.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentcache_core::{
    namespace_matches_scope, sha256_hex, validate_namespace, validate_namespace_scope,
    validate_subject, validate_tag, CacheError, DiskStats, DiskStore, Entry, EntryMeta,
    GenerationRecord, StoredEntry, KIND_NS, KIND_SUBJECT, KIND_TAG, NAMESPACE_GENERATION_NAME,
};
use rusqlite::{
    params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::Serialize;

use crate::config::{DiskConfig, NamespaceQuota};
use crate::crypto::{build_aad, decrypt, encrypt, random_bytes, NONCE_LEN};

/// Current schema version stored in the `meta` table.
pub const SCHEMA_VERSION: u64 = 1;
/// SQLite busy timeout in milliseconds.
pub const BUSY_TIMEOUT_MS: u64 = 5000;
/// Maximum number of quarantine record files retained at runtime and by
/// [`SqliteDiskStore::recover`].
pub const MAX_QUARANTINE_FILES: usize = 128;

/// Fixed accounted bytes per entry row (index and row overhead).
pub const ENTRY_ROW_OVERHEAD_BYTES: u64 = 256;
/// Fixed accounted bytes per subject index row.
pub const SUBJECT_ROW_OVERHEAD_BYTES: u64 = 64;
/// Accounted bytes for an encrypted entry's nonce column.
pub const ENCRYPTED_META_OVERHEAD_BYTES: u64 = NONCE_LEN as u64;

const DB_FILE_NAME: &str = "cache.db";
const LOCK_FILE_NAME: &str = "cache.lock";
const BLOBS_DIR_NAME: &str = "blobs";
const QUARANTINE_DIR_NAME: &str = "quarantine";

const STORAGE_INLINE: i64 = 0;
const STORAGE_BLOB: i64 = 1;

const ENCODING_PLAINTEXT: i64 = 0;
const ENCODING_XCHACHA20POLY1305: i64 = 1;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS entries (
    namespace TEXT NOT NULL,
    disk_id TEXT NOT NULL,
    key_hash TEXT NOT NULL,
    version TEXT NOT NULL,
    meta_json TEXT NOT NULL,
    storage_kind INTEGER NOT NULL,
    payload BLOB,
    blob_name TEXT,
    blob_size INTEGER NOT NULL DEFAULT 0,
    encoding INTEGER NOT NULL,
    key_id TEXT,
    nonce BLOB,
    created_at_ms INTEGER NOT NULL,
    fresh_until_ms INTEGER NOT NULL,
    stale_until_ms INTEGER,
    accounted_bytes INTEGER NOT NULL,
    PRIMARY KEY (namespace, disk_id)
);

CREATE INDEX IF NOT EXISTS idx_entries_created
    ON entries (created_at_ms, namespace, disk_id);
CREATE INDEX IF NOT EXISTS idx_entries_expiry
    ON entries (fresh_until_ms, stale_until_ms);
CREATE INDEX IF NOT EXISTS idx_entries_blob
    ON entries (blob_name);

CREATE TABLE IF NOT EXISTS subjects (
    namespace TEXT NOT NULL,
    subject TEXT NOT NULL,
    disk_id TEXT NOT NULL,
    PRIMARY KEY (namespace, subject, disk_id),
    FOREIGN KEY (namespace, disk_id) REFERENCES entries (namespace, disk_id) ON DELETE CASCADE
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_subjects_disk
    ON subjects (namespace, disk_id);

CREATE TABLE IF NOT EXISTS generations (
    namespace TEXT NOT NULL,
    kind TEXT NOT NULL,
    name TEXT NOT NULL,
    value INTEGER NOT NULL,
    PRIMARY KEY (namespace, kind, name)
) WITHOUT ROWID;
"#;

/// Counts produced by [`SqliteDiskStore::recover`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Files ending in `.tmp` removed from the cache, blobs, and quarantine
    /// directories.
    pub removed_temp_files: u64,
    /// Files in `blobs/` that were not referenced by any entry and were
    /// removed.
    pub removed_orphan_blobs: u64,
    /// Always 0: `recover()` no longer removes expired entries. Expiry pruning
    /// is handled by `prune_expired` / `HybridCache::prune` with the caller's
    /// clock. Retained for API compatibility.
    pub removed_expired_entries: u64,
    /// Quarantine records removed to enforce the retention cap, plus unpaired
    /// `.blob.bin` files removed by orphan quarantine cleanup.
    pub removed_quarantine_files: u64,
    /// Entries quarantined during recovery. Recovery does not scan payloads;
    /// corruption is detected lazily on load, so this is currently zero.
    pub quarantined_entries: u64,
}

#[derive(Debug, Default, Clone, Copy)]
struct Counters {
    reads: u64,
    writes: u64,
    deletes: u64,
    evictions: u64,
    corruptions: u64,
    quarantined: u64,
}

struct Inner {
    conn: Connection,
    counters: Counters,
}

struct StoredRow {
    key_hash: String,
    version: String,
    meta_json: String,
    storage_kind: i64,
    payload: Option<Vec<u8>>,
    blob_name: Option<String>,
    blob_size: i64,
    encoding: i64,
    key_id: Option<String>,
    nonce: Option<Vec<u8>>,
}

struct Corruption {
    reason: String,
    /// Bytes read from the blob file, kept so a copy can be quarantined.
    blob_bytes: Option<Vec<u8>>,
}

impl Corruption {
    fn new(reason: impl Into<String>, blob_bytes: Option<Vec<u8>>) -> Self {
        Self {
            reason: reason.into(),
            blob_bytes,
        }
    }
}

struct Victim {
    namespace: String,
    disk_id: String,
    blob_name: Option<String>,
    accounted_bytes: u64,
}

#[derive(Serialize)]
struct QuarantineRecord<'a> {
    quarantined_at_ms: u64,
    namespace: &'a str,
    disk_id: &'a str,
    reason: &'a str,
    storage_kind: i64,
    blob_name: Option<&'a str>,
    blob_size: i64,
    encoding: i64,
    key_id: Option<&'a str>,
    nonce_hex: Option<String>,
    meta_json: &'a str,
    payload_hex: Option<String>,
    blob_copy: Option<String>,
}

/// SQLite-backed implementation of [`DiskStore`].
///
/// The store keeps a single SQLite connection guarded by the `inner` mutex, so
/// `SqliteDiskStore` is `Send + Sync`. All blob writes, blob reads, unlinks, and
/// `recover` scans also run under `inner`. Quarantine file writes, pruning, and
/// purges run under a separate `quarantine_lock` outside `inner`. `open`
/// acquires an exclusive OS lock on `<cache_dir>/cache.lock`; a second open of
/// the same directory fails with [`CacheError::Storage`].
///
/// Entry payloads of at most `blob_threshold_bytes` are stored inline in the
/// `entries` table. Larger payloads are stored as files in `blobs/`. When a
/// key ring is configured, all new value payloads are encrypted with
/// XChaCha20-Poly1305 and bound to the namespace, disk id, version, and key id
/// through AEAD associated data. Once encryption is enabled on a database
/// (persisted in `meta.encryption_mode`), opening without a key ring fails with
/// [`CacheError::PolicyViolation`] before any recovery or database writes.
///
/// Counters (`reads`, `writes`, `deletes`, `evictions`, `corruptions`,
/// `quarantined`) are cumulative since this value was opened and are not
/// persisted across restarts.
pub struct SqliteDiskStore {
    config: DiskConfig,
    cache_dir: PathBuf,
    blobs_dir: PathBuf,
    quarantine_dir: PathBuf,
    inner: Mutex<Inner>,
    /// Serializes quarantine file writes, pruning, and purges outside `inner`.
    /// Lock order is `inner` -> `quarantine_lock` when both are held, and
    /// `inner` is never acquired while holding `quarantine_lock`.
    quarantine_lock: Mutex<()>,
    // Held for the lifetime of the store to keep the exclusive cache lock.
    // Declared last so the connection closes before the lock is released.
    _lock_file: File,
}

impl SqliteDiskStore {
    /// Opens or creates the disk store at `config.cache_dir`.
    ///
    /// This creates the cache, blobs, and quarantine directories, takes an
    /// exclusive lock on `cache.lock`, opens `cache.db`, sets
    /// `journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`, and a busy
    /// timeout, initializes or verifies the schema, and runs [`Self::recover`].
    ///
    /// Returns [`CacheError::InvalidInput`] when `namespace_quotas` contains an
    /// invalid namespace scope, [`CacheError::PolicyViolation`] when the
    /// database has encryption enabled and `config.keyring` is `None` (checked
    /// before `recover()` or any write to `cache.db`/WAL),
    /// [`CacheError::Storage`] when the lock is already held, the schema
    /// belongs to a newer unsupported version, or any I/O or SQLite operation
    /// fails.
    pub fn open(config: DiskConfig) -> Result<Self, CacheError> {
        if let Some(keyring) = &config.keyring {
            keyring.validate()?;
        }
        for scope in config.namespace_quotas.keys() {
            validate_namespace_scope(scope)?;
        }

        let cache_dir = config.cache_dir.clone();
        fs::create_dir_all(&cache_dir).map_err(|error| {
            CacheError::Storage(format!(
                "failed to create cache directory {}: {error}",
                cache_dir.display()
            ))
        })?;
        apply_dir_private_permissions(&cache_dir)?;
        let blobs_dir = cache_dir.join(BLOBS_DIR_NAME);
        let quarantine_dir = cache_dir.join(QUARANTINE_DIR_NAME);
        fs::create_dir_all(&blobs_dir).map_err(|error| {
            CacheError::Storage(format!(
                "failed to create blob directory {}: {error}",
                blobs_dir.display()
            ))
        })?;
        apply_dir_private_permissions(&blobs_dir)?;
        fs::create_dir_all(&quarantine_dir).map_err(|error| {
            CacheError::Storage(format!(
                "failed to create quarantine directory {}: {error}",
                quarantine_dir.display()
            ))
        })?;
        apply_dir_private_permissions(&quarantine_dir)?;

        let lock_path = cache_dir.join(LOCK_FILE_NAME);
        let lock_file = private_open_options()
            .read(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|error| {
                CacheError::Storage(format!(
                    "failed to open cache lock file {}: {error}",
                    lock_path.display()
                ))
            })?;
        set_file_private_permissions_best_effort(&lock_path);
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(CacheError::Storage(format!(
                    "cache lock {} is already held by another process",
                    lock_path.display()
                )));
            }
            Err(TryLockError::Error(error)) => {
                return Err(CacheError::Storage(format!(
                    "failed to lock {}: {error}",
                    lock_path.display()
                )));
            }
        }

        let db_path = cache_dir.join(DB_FILE_NAME);
        // Fail-closed encryption-mode guard. Runs before WAL/schema setup,
        // before `recover()`, and before any write to `cache.db` or its WAL.
        if config.keyring.is_none() && db_path.exists() {
            check_keyless_open_allowed(&db_path)?;
        }

        // Pre-create `cache.db` with 0600 on Unix so SQLite also creates WAL and
        // SHM files with private permissions.
        drop(private_open_options().open(&db_path).map_err(|error| {
            CacheError::Storage(format!(
                "failed to open SQLite database {}: {error}",
                db_path.display()
            ))
        })?);
        set_file_private_permissions_best_effort(&db_path);

        let mut conn = Connection::open(&db_path).map_err(|error| {
            CacheError::Storage(format!(
                "failed to open SQLite database {}: {error}",
                db_path.display()
            ))
        })?;
        configure_connection(&conn)?;
        initialize_schema(&mut conn)?;
        persist_encryption_mode(&conn, config.keyring.is_some())?;
        set_db_files_private_permissions_best_effort(&cache_dir);

        let store = Self {
            config,
            cache_dir,
            blobs_dir,
            quarantine_dir,
            inner: Mutex::new(Inner {
                conn,
                counters: Counters::default(),
            }),
            quarantine_lock: Mutex::new(()),
            _lock_file: lock_file,
        };
        store.recover()?;
        set_db_files_private_permissions_best_effort(&store.cache_dir);
        Ok(store)
    }

    /// Returns the cache directory that contains the database, lock, blobs,
    /// and quarantine directories.
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// Removes temporary files, orphan blobs, and excess quarantine files.
    ///
    /// Steps, in order:
    ///
    /// 1. Verify the schema version and required columns.
    /// 2. Remove `*.tmp` files from the cache, blobs, and quarantine
    ///    directories.
    /// 3. Remove files in `blobs/` that no entry references.
    /// 4. Enforce the quarantine retention cap of [`MAX_QUARANTINE_FILES`]
    ///    record files by deleting the oldest records and their blob copies,
    ///    then remove unpaired `.blob.bin` files without a matching `.json`.
    ///
    /// This method does **not** delete expired rows (`removed_expired_entries`
    /// stays 0); expiry pruning belongs to `prune_expired` with the caller's
    /// clock. Generation records and referenced blob files are never removed;
    /// corruption is detected on [`DiskStore::load`]. Blob and directory scans
    /// run under the store's `inner` mutex, and quarantine file pruning runs
    /// under `quarantine_lock` without `inner`. [`Self::open`] calls this
    /// method automatically. It is intended for startup maintenance.
    pub fn recover(&self) -> Result<RecoveryReport, CacheError> {
        let mut guard = self.lock_inner();
        let inner = &mut *guard;
        verify_schema(&inner.conn)?;
        let mut report = RecoveryReport::default();

        report.removed_temp_files = report
            .removed_temp_files
            .saturating_add(remove_tmp_files(&self.cache_dir)?)
            .saturating_add(remove_tmp_files(&self.blobs_dir)?)
            .saturating_add(remove_tmp_files(&self.quarantine_dir)?);

        // Remove unreferenced top-level files in blobs/ (under `inner`).
        let mut referenced: BTreeSet<String> = BTreeSet::new();
        {
            let mut statement = inner
                .conn
                .prepare("SELECT DISTINCT blob_name FROM entries WHERE blob_name IS NOT NULL")
                .map_err(db_err)?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db_err)?;
            for row in rows {
                referenced.insert(row.map_err(db_err)?);
            }
        }
        for entry in fs::read_dir(&self.blobs_dir).map_err(io_err)? {
            let entry = entry.map_err(io_err)?;
            if !entry.file_type().map_err(io_err)?.is_file() {
                continue;
            }
            let file_name = entry.file_name();
            let referenced_file = file_name
                .to_str()
                .is_some_and(|name| referenced.contains(name));
            if referenced_file {
                continue;
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => {
                    report.removed_orphan_blobs = report.removed_orphan_blobs.saturating_add(1);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(CacheError::Storage(format!(
                        "failed to remove orphan blob {}: {error}",
                        entry.path().display()
                    )));
                }
            }
        }

        // Quarantine file maintenance runs outside `inner` under `quarantine_lock`.
        let qguard = self.lock_quarantine();
        drop(guard);
        report.removed_quarantine_files = prune_quarantine(&self.quarantine_dir)?;
        report.removed_quarantine_files =
            report
                .removed_quarantine_files
                .saturating_add(remove_unpaired_quarantine_blob_copies(
                    &self.quarantine_dir,
                )?);
        drop(qguard);

        report.removed_expired_entries = 0;
        Ok(report)
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_quarantine(&self) -> MutexGuard<'_, ()> {
        self.quarantine_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn effective_quota(&self, namespace: &str) -> NamespaceQuota {
        let mut effective = NamespaceQuota::default();
        for (scope, quota) in &self.config.namespace_quotas {
            if namespace_matches_scope(namespace, scope) {
                effective.tighten(quota);
            }
        }
        effective
    }

    fn remove_blob_if_unreferenced(&self, conn: &Connection, blob_name: &str) {
        if !is_safe_blob_name(blob_name) {
            return;
        }
        let referenced: Result<i64, rusqlite::Error> = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE blob_name = ?1)",
            [blob_name],
            |row| row.get(0),
        );
        match referenced {
            Ok(0) => {}
            Ok(_) | Err(_) => return,
        }
        match fs::remove_file(self.blobs_dir.join(blob_name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                // A leftover blob is unreferenced and removed by recover().
            }
        }
    }

    fn decode_row(
        &self,
        namespace: &str,
        disk_id: &str,
        row: &StoredRow,
    ) -> Result<Entry, Corruption> {
        let meta: EntryMeta = match serde_json::from_str(&row.meta_json) {
            Ok(meta) => meta,
            Err(error) => {
                return Err(Corruption::new(
                    format!("malformed entry metadata: {error}"),
                    None,
                ));
            }
        };
        if row.version != meta.version {
            return Err(Corruption::new(
                "stored version does not match metadata version",
                None,
            ));
        }

        let (stored_payload, blob_bytes): (Vec<u8>, Option<Vec<u8>>) = match row.storage_kind {
            STORAGE_INLINE => match &row.payload {
                Some(payload) => (payload.clone(), None),
                None => return Err(Corruption::new("inline payload is missing", None)),
            },
            STORAGE_BLOB => {
                let Some(name) = row.blob_name.as_deref() else {
                    return Err(Corruption::new("blob name is missing", None));
                };
                if !is_safe_blob_name(name) {
                    return Err(Corruption::new("blob name is not safe", None));
                }
                if row.blob_size < 0 {
                    return Err(Corruption::new("stored blob size is invalid", None));
                }
                let bytes = match fs::read(self.blobs_dir.join(name)) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Err(Corruption::new(
                            format!("blob file '{name}' is missing"),
                            None,
                        ));
                    }
                    Err(error) => {
                        return Err(Corruption::new(
                            format!("blob file '{name}' is unreadable: {error}"),
                            None,
                        ));
                    }
                };
                if bytes.len() as u64 != row.blob_size as u64 {
                    return Err(Corruption::new(
                        format!(
                            "blob file '{name}' has {} bytes; expected {} bytes",
                            bytes.len(),
                            row.blob_size
                        ),
                        Some(bytes),
                    ));
                }
                (bytes.clone(), Some(bytes))
            }
            other => {
                return Err(Corruption::new(
                    format!("unknown storage kind {other}"),
                    None,
                ));
            }
        };

        let plaintext = match row.encoding {
            ENCODING_PLAINTEXT => stored_payload,
            ENCODING_XCHACHA20POLY1305 => {
                let fail = |reason: String| Corruption::new(reason, blob_bytes.clone());
                let Some(keyring) = self.config.keyring.as_ref() else {
                    return Err(fail(
                        "encrypted entry cannot be read because no key ring is configured"
                            .to_string(),
                    ));
                };
                let Some(key_id) = row.key_id.as_deref() else {
                    return Err(fail("encrypted entry is missing its key id".to_string()));
                };
                let Some(key) = keyring.keys.get(key_id) else {
                    return Err(fail(format!(
                        "encryption key '{key_id}' is missing from the key ring"
                    )));
                };
                let Some(nonce) = row.nonce.as_deref() else {
                    return Err(fail("encrypted entry is missing its nonce".to_string()));
                };
                if nonce.len() != NONCE_LEN {
                    return Err(fail(format!(
                        "encrypted entry has a {}-byte nonce; expected {NONCE_LEN}",
                        nonce.len()
                    )));
                }
                let aad = build_aad(namespace, disk_id, &meta.version, key_id);
                match decrypt(key, nonce, &aad, &stored_payload) {
                    Ok(plaintext) => plaintext,
                    Err(()) => {
                        return Err(fail(
                            "AEAD authentication failed (wrong key or tampered payload)"
                                .to_string(),
                        ));
                    }
                }
            }
            other => {
                return Err(Corruption::new(
                    format!("unknown payload encoding {other}"),
                    Some(blob_bytes.unwrap_or_default()),
                ));
            }
        };

        if !sha256_hex(&plaintext).eq_ignore_ascii_case(&meta.checksum) {
            return Err(Corruption::new("checksum mismatch", blob_bytes));
        }
        if meta.size_bytes != plaintext.len() as u64 {
            return Err(Corruption::new(
                format!(
                    "size mismatch: metadata records {} bytes, payload has {} bytes",
                    meta.size_bytes,
                    plaintext.len()
                ),
                blob_bytes,
            ));
        }
        Ok(Entry {
            meta,
            value: plaintext,
        })
    }

    /// Writes a quarantine record. Caller must hold `quarantine_lock` and must
    /// NOT hold `inner`. Returns `Ok(())` only when the `.json` record file was
    /// written (or `Err` after best-effort `.blob.bin` cleanup).
    fn try_write_quarantine(
        &self,
        namespace: &str,
        disk_id: &str,
        row: &StoredRow,
        corruption: &Corruption,
    ) -> std::io::Result<()> {
        fs::create_dir_all(&self.quarantine_dir)?;
        let _ = apply_dir_private_permissions(&self.quarantine_dir);

        let now_ms = system_now_ms();
        let random =
            random_bytes::<8>().map_err(|_| std::io::Error::other("OS random source failed"))?;
        let stem = format!("{now_ms:016}-{}", hex::encode(random));
        let mut blob_copy = None;
        if let Some(bytes) = &corruption.blob_bytes {
            let copy_name = format!("{stem}.blob.bin");
            write_private_file_new(&self.quarantine_dir.join(&copy_name), bytes)?;
            blob_copy = Some(copy_name);
        }
        let record = QuarantineRecord {
            quarantined_at_ms: now_ms,
            namespace,
            disk_id,
            reason: &corruption.reason,
            storage_kind: row.storage_kind,
            blob_name: row.blob_name.as_deref(),
            blob_size: row.blob_size,
            encoding: row.encoding,
            key_id: row.key_id.as_deref(),
            nonce_hex: row.nonce.as_deref().map(hex::encode),
            meta_json: &row.meta_json,
            payload_hex: row.payload.as_deref().map(hex::encode),
            blob_copy: blob_copy.clone(),
        };
        let json = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        let json_path = self.quarantine_dir.join(format!("{stem}.json"));
        if let Err(error) = write_private_file_new(&json_path, &json) {
            if let Some(copy_name) = &blob_copy {
                let _ = fs::remove_file(self.quarantine_dir.join(copy_name));
            }
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for SqliteDiskStore {
    fn drop(&mut self) {
        if let Ok(inner) = self.inner.get_mut() {
            let _ = inner.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }
}

impl DiskStore for SqliteDiskStore {
    fn load(&self, namespace: &str, disk_id: &str) -> Result<Option<StoredEntry>, CacheError> {
        let mut guard = self.lock_inner();
        let inner = &mut *guard;
        let Some(row) = fetch_row(&inner.conn, namespace, disk_id)? else {
            return Ok(None);
        };
        match self.decode_row(namespace, disk_id, &row) {
            Ok(entry) => {
                inner.counters.reads = inner.counters.reads.saturating_add(1);
                Ok(Some(StoredEntry {
                    disk_id: disk_id.to_string(),
                    namespace: namespace.to_string(),
                    key_hash: row.key_hash,
                    entry,
                }))
            }
            Err(corruption) => {
                // 1. Delete the corrupt row and unreferenced blob under `inner`.
                {
                    let tx = inner
                        .conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(db_err)?;
                    tx.execute(
                        "DELETE FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                        params![namespace, disk_id],
                    )
                    .map_err(db_err)?;
                    tx.commit().map_err(db_err)?;
                }
                if let Some(blob_name) = row.blob_name.as_deref() {
                    self.remove_blob_if_unreferenced(&inner.conn, blob_name);
                }
                inner.counters.corruptions = inner.counters.corruptions.saturating_add(1);

                // 2. Write quarantine files and enforce the runtime cap outside
                //    `inner`, serialized by `quarantine_lock`.
                let qguard = self.lock_quarantine();
                drop(guard);
                let wrote = self
                    .try_write_quarantine(namespace, disk_id, &row, &corruption)
                    .is_ok();
                let _ = prune_quarantine(&self.quarantine_dir);
                drop(qguard);

                // 3. Increment `quarantined` only when a record was written.
                if wrote {
                    let mut guard = self.lock_inner();
                    guard.counters.quarantined = guard.counters.quarantined.saturating_add(1);
                }
                Ok(None)
            }
        }
    }

    fn save(&self, stored: &StoredEntry) -> Result<(), CacheError> {
        if stored.entry.meta.size_bytes != stored.entry.value.len() as u64 {
            return Err(CacheError::InvalidInput(
                "entry metadata size_bytes does not match the value length".to_string(),
            ));
        }
        if !stored.entry.verify_checksum() {
            return Err(CacheError::InvalidInput(
                "entry metadata checksum does not match the value".to_string(),
            ));
        }
        let meta = &stored.entry.meta;
        let value = &stored.entry.value;
        let meta_json = serde_json::to_string(meta).map_err(|error| {
            CacheError::Internal(format!("failed to serialize entry metadata: {error}"))
        })?;
        let is_blob = value.len() as u64 > self.config.blob_threshold_bytes;

        let (encoding, key_id, nonce, ciphertext) = match &self.config.keyring {
            Some(keyring) => {
                let key = keyring.keys.get(&keyring.active_key_id).ok_or_else(|| {
                    CacheError::InvalidInput(format!(
                        "active encryption key id '{}' is not present in the key ring",
                        keyring.active_key_id
                    ))
                })?;
                let nonce = random_bytes::<NONCE_LEN>()?;
                let aad = build_aad(
                    &stored.namespace,
                    &stored.disk_id,
                    &meta.version,
                    &keyring.active_key_id,
                );
                let ciphertext = encrypt(key, &nonce, &aad, value)?;
                (
                    ENCODING_XCHACHA20POLY1305,
                    Some(keyring.active_key_id.clone()),
                    Some(nonce.to_vec()),
                    Some(ciphertext),
                )
            }
            None => (ENCODING_PLAINTEXT, None, None, None),
        };
        let stored_payload_len = match &ciphertext {
            Some(ciphertext) => ciphertext.len() as u64,
            None => value.len() as u64,
        };
        let charge = accounted_bytes(stored, &meta_json, key_id.as_deref(), stored_payload_len);
        let inline_payload: Option<&[u8]> = if is_blob {
            None
        } else {
            Some(ciphertext.as_deref().unwrap_or(value.as_slice()))
        };
        let blob_size = if is_blob {
            u64_to_sqlite(stored_payload_len)?
        } else {
            0
        };

        // Reject entries that cannot fit even in an empty namespace before
        // writing any blob or modifying the database.
        let quota = self.effective_quota(&stored.namespace);
        if charge > self.config.max_disk_bytes {
            return Err(CacheError::QuotaExceeded(format!(
                "entry requires {charge} accounted bytes; global disk budget is {} bytes",
                self.config.max_disk_bytes
            )));
        }
        if let Some(max_bytes) = quota.max_bytes {
            if charge > max_bytes {
                return Err(CacheError::QuotaExceeded(format!(
                    "entry requires {charge} accounted bytes; namespace '{}' quota is {max_bytes} bytes",
                    stored.namespace
                )));
            }
        }
        if quota.max_entries == Some(0) {
            return Err(CacheError::QuotaExceeded(format!(
                "namespace '{}' quota allows no entries",
                stored.namespace
            )));
        }

        // Serialize all blob writes, the DB transaction, post-commit unlinks,
        // and failure cleanup under `inner` so concurrent blob operations can
        // never unlink or rename a blob out from under a committed row.
        let mut guard = self.lock_inner();
        let inner = &mut *guard;

        let mut written_blob: Option<String> = None;
        let tx_result: Result<(u64, Vec<String>), CacheError> = (|| {
            // Write any blob file before the database transaction so a committed
            // row never references a missing or partially written blob.
            let blob_name = if is_blob {
                let (name, data): (String, &[u8]) = match &ciphertext {
                    Some(ciphertext) => {
                        let mut chosen = None;
                        for _ in 0..8 {
                            let candidate =
                                format!("e-{}.blob", hex::encode(random_bytes::<16>()?));
                            if !self.blobs_dir.join(&candidate).exists() {
                                chosen = Some(candidate);
                                break;
                            }
                        }
                        let name = chosen.ok_or_else(|| {
                            CacheError::Internal(
                                "failed to allocate a unique blob name".to_string(),
                            )
                        })?;
                        (name, ciphertext.as_slice())
                    }
                    None => (format!("{}.blob", sha256_hex(value)), value.as_slice()),
                };
                write_blob_atomic(&self.blobs_dir, &name, data)?;
                written_blob = Some(name.clone());
                Some(name)
            } else {
                None
            };

            let mut evicted: u64 = 0;
            let mut blob_candidates: Vec<String> = Vec::new();
            {
                let tx = inner
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(db_err)?;
                let old: Option<(i64, Option<String>)> = tx
                    .query_row(
                        "SELECT accounted_bytes, blob_name FROM entries
                         WHERE namespace = ?1 AND disk_id = ?2",
                        params![&stored.namespace, &stored.disk_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(db_err)?;
                let old_accounted = match &old {
                    Some((accounted, _)) => u64_from_sqlite(*accounted)?,
                    None => 0,
                };
                if let Some((_, Some(old_blob))) = &old {
                    blob_candidates.push(old_blob.clone());
                }

                let total_existing: i64 = tx
                    .query_row(
                        "SELECT COALESCE(SUM(accounted_bytes), 0) FROM entries",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                let ns_existing: i64 = tx
                    .query_row(
                        "SELECT COALESCE(SUM(accounted_bytes), 0) FROM entries WHERE namespace = ?1",
                        params![&stored.namespace],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;
                let ns_count_existing: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM entries WHERE namespace = ?1",
                        params![&stored.namespace],
                        |row| row.get(0),
                    )
                    .map_err(db_err)?;

                let total_other = u64_from_sqlite(total_existing)?
                    .checked_sub(old_accounted)
                    .ok_or_else(accounting_underflow)?;
                let ns_other_bytes = u64_from_sqlite(ns_existing)?
                    .checked_sub(old_accounted)
                    .ok_or_else(accounting_underflow)?;
                let ns_other_entries = u64_from_sqlite(ns_count_existing)?
                    .checked_sub(u64::from(old.is_some()))
                    .ok_or_else(accounting_underflow)?;

                let mut total = total_other.saturating_add(charge);
                let mut ns_bytes = ns_other_bytes.saturating_add(charge);
                let mut ns_entries = ns_other_entries.saturating_add(1);
                let now_ms = system_now_ms();
                while total > self.config.max_disk_bytes
                    || quota.max_bytes.is_some_and(|limit| ns_bytes > limit)
                    || quota.max_entries.is_some_and(|limit| ns_entries > limit)
                {
                    let namespace_violated = quota.max_bytes.is_some_and(|limit| ns_bytes > limit)
                        || quota.max_entries.is_some_and(|limit| ns_entries > limit);
                    let filter = if namespace_violated {
                        Some(stored.namespace.as_str())
                    } else {
                        None
                    };
                    let Some(victim) =
                        select_victim(&tx, filter, &stored.namespace, &stored.disk_id, now_ms)?
                    else {
                        return Err(CacheError::QuotaExceeded(format!(
                            "cannot free enough space in namespace '{}' to satisfy quotas",
                            stored.namespace
                        )));
                    };
                    tx.execute(
                        "DELETE FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                        params![&victim.namespace, &victim.disk_id],
                    )
                    .map_err(db_err)?;
                    if let Some(name) = victim.blob_name {
                        if !blob_candidates.contains(&name) {
                            blob_candidates.push(name);
                        }
                    }
                    total = total.saturating_sub(victim.accounted_bytes);
                    if victim.namespace == stored.namespace {
                        ns_bytes = ns_bytes.saturating_sub(victim.accounted_bytes);
                        ns_entries = ns_entries.saturating_sub(1);
                    }
                    evicted = evicted.saturating_add(1);
                }

                if old.is_some() {
                    tx.execute(
                        "DELETE FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                        params![&stored.namespace, &stored.disk_id],
                    )
                    .map_err(db_err)?;
                }
                tx.execute(
                    "INSERT INTO entries (
                        namespace, disk_id, key_hash, version, meta_json, storage_kind,
                        payload, blob_name, blob_size, encoding, key_id, nonce,
                        created_at_ms, fresh_until_ms, stale_until_ms, accounted_bytes
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16
                     )",
                    params![
                        &stored.namespace,
                        &stored.disk_id,
                        &stored.key_hash,
                        &meta.version,
                        &meta_json,
                        if is_blob {
                            STORAGE_BLOB
                        } else {
                            STORAGE_INLINE
                        },
                        inline_payload,
                        blob_name,
                        blob_size,
                        encoding,
                        key_id,
                        nonce,
                        saturating_timestamp(meta.created_at_ms),
                        saturating_timestamp(meta.fresh_until_ms),
                        meta.stale_until_ms.map(saturating_timestamp),
                        u64_to_sqlite(charge)?,
                    ],
                )
                .map_err(db_err)?;
                for subject in &meta.subjects {
                    tx.execute(
                        "INSERT OR IGNORE INTO subjects (namespace, subject, disk_id)
                         VALUES (?1, ?2, ?3)",
                        params![&stored.namespace, subject, &stored.disk_id],
                    )
                    .map_err(db_err)?;
                }
                tx.commit().map_err(db_err)?;
            }
            Ok((evicted, blob_candidates))
        })();

        match tx_result {
            Ok((evicted, blob_candidates)) => {
                for name in &blob_candidates {
                    self.remove_blob_if_unreferenced(&inner.conn, name);
                }
                inner.counters.evictions = inner.counters.evictions.saturating_add(evicted);
                inner.counters.writes = inner.counters.writes.saturating_add(1);
                Ok(())
            }
            Err(error) => {
                // After transaction rollback, remove our blob only when zero
                // committed rows reference it (another writer may share it).
                if let Some(name) = written_blob.as_deref() {
                    self.remove_blob_if_unreferenced(&inner.conn, name);
                }
                Err(error)
            }
        }
    }

    fn delete(&self, namespace: &str, disk_id: &str) -> Result<bool, CacheError> {
        let mut guard = self.lock_inner();
        let inner = &mut *guard;
        let mut blob_name = None;
        let removed = {
            let tx = inner
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let existing: Option<Option<String>> = tx
                .query_row(
                    "SELECT blob_name FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                    params![namespace, disk_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_err)?;
            match existing {
                Some(blob) => {
                    blob_name = blob;
                    tx.execute(
                        "DELETE FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                        params![namespace, disk_id],
                    )
                    .map_err(db_err)?;
                    tx.commit().map_err(db_err)?;
                    true
                }
                None => {
                    tx.commit().map_err(db_err)?;
                    false
                }
            }
        };
        if removed {
            if let Some(blob_name) = blob_name.as_deref() {
                self.remove_blob_if_unreferenced(&inner.conn, blob_name);
            }
            inner.counters.deletes = inner.counters.deletes.saturating_add(1);
        }
        drop(guard);

        // Purge matching quarantine records outside `inner` under quarantine_lock.
        let _qguard = self.lock_quarantine();
        purge_quarantine_records(&self.quarantine_dir, |ns, id, _| {
            ns == namespace && id == disk_id
        });
        Ok(removed)
    }

    fn load_generations(&self) -> Result<Vec<GenerationRecord>, CacheError> {
        let guard = self.lock_inner();
        let mut statement = guard
            .conn
            .prepare(
                "SELECT namespace, kind, name, value FROM generations
                 ORDER BY namespace, kind, name",
            )
            .map_err(db_err)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map_err(db_err)?;
        let mut records = Vec::new();
        for row in rows {
            let (namespace, kind, name, value) = row.map_err(db_err)?;
            records.push(GenerationRecord {
                namespace,
                kind,
                name,
                value: value as u64,
            });
        }
        Ok(records)
    }

    fn save_generation(&self, record: &GenerationRecord) -> Result<(), CacheError> {
        validate_generation_record(record)?;
        let mut guard = self.lock_inner();
        let inner = &mut *guard;
        inner
            .conn
            .execute(
                "INSERT INTO generations (namespace, kind, name, value)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(namespace, kind, name) DO UPDATE SET value = excluded.value",
                params![
                    &record.namespace,
                    &record.kind,
                    &record.name,
                    record.value as i64
                ],
            )
            .map_err(db_err)?;
        inner.counters.writes = inner.counters.writes.saturating_add(1);
        Ok(())
    }

    fn delete_subjects(&self, namespace: &str, subjects: &[String]) -> Result<u64, CacheError> {
        if subjects.is_empty() {
            return Ok(0);
        }
        let mut guard = self.lock_inner();
        let inner = &mut *guard;
        let mut removed: u64 = 0;
        let mut blob_candidates: Vec<String> = Vec::new();
        {
            let tx = inner
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let mut disk_ids: BTreeSet<String> = BTreeSet::new();
            {
                let mut statement = tx
                    .prepare(
                        "SELECT DISTINCT disk_id FROM subjects
                         WHERE namespace = ?1 AND subject = ?2",
                    )
                    .map_err(db_err)?;
                for subject in subjects {
                    let rows = statement
                        .query_map(params![namespace, subject], |row| row.get::<_, String>(0))
                        .map_err(db_err)?;
                    for row in rows {
                        disk_ids.insert(row.map_err(db_err)?);
                    }
                }
            }
            for disk_id in &disk_ids {
                let blob_name: Option<Option<String>> = tx
                    .query_row(
                        "SELECT blob_name FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                        params![namespace, disk_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;
                let Some(blob_name) = blob_name else {
                    continue;
                };
                if let Some(blob_name) = blob_name {
                    blob_candidates.push(blob_name);
                }
                tx.execute(
                    "DELETE FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                    params![namespace, disk_id],
                )
                .map_err(db_err)?;
                removed = removed.saturating_add(1);
            }
            tx.commit().map_err(db_err)?;
        }
        for blob_name in &blob_candidates {
            self.remove_blob_if_unreferenced(&inner.conn, blob_name);
        }
        inner.counters.deletes = inner.counters.deletes.saturating_add(removed);
        drop(guard);

        let _qguard = self.lock_quarantine();
        purge_quarantine_records(&self.quarantine_dir, |ns, _, meta_json| {
            ns == namespace && meta_json_has_any_subject(meta_json, subjects)
        });
        Ok(removed)
    }

    fn delete_namespace(&self, namespace: &str) -> Result<u64, CacheError> {
        let mut guard = self.lock_inner();
        let inner = &mut *guard;
        let rows: Vec<(String, Option<String>)> = {
            let tx = inner
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let rows: Vec<(String, Option<String>)> = {
                let mut statement = tx
                    .prepare("SELECT disk_id, blob_name FROM entries WHERE namespace = ?1")
                    .map_err(db_err)?;
                let mapped = statement
                    .query_map(params![namespace], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(db_err)?;
                let mut collected = Vec::new();
                for row in mapped {
                    collected.push(row.map_err(db_err)?);
                }
                collected
            };
            if !rows.is_empty() {
                tx.execute(
                    "DELETE FROM entries WHERE namespace = ?1",
                    params![namespace],
                )
                .map_err(db_err)?;
            }
            tx.commit().map_err(db_err)?;
            rows
        };
        for (_, blob_name) in &rows {
            if let Some(blob_name) = blob_name {
                self.remove_blob_if_unreferenced(&inner.conn, blob_name);
            }
        }
        let removed = rows.len() as u64;
        inner.counters.deletes = inner.counters.deletes.saturating_add(removed);
        drop(guard);

        let _qguard = self.lock_quarantine();
        purge_quarantine_records(&self.quarantine_dir, |ns, _, _| ns == namespace);
        Ok(removed)
    }

    fn prune_expired(&self, now_ms: u64) -> Result<u64, CacheError> {
        let mut guard = self.lock_inner();
        let inner = &mut *guard;
        // SQLite timestamp columns saturate at i64::MAX. Saturating conversion
        // is monotonic, so every row with meta.fresh_until_ms <= now_ms is
        // included in this preselection; exact u64 filtering below removes
        // any false positives above i64::MAX (or above now_ms when now_ms is
        // itself i64::MAX or larger).
        let now = saturating_timestamp(now_ms);
        let mut blob_candidates: Vec<String> = Vec::new();
        let removed = {
            let tx = inner
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_err)?;
            let mut expired: Vec<(String, String, Option<String>)> = Vec::new();
            {
                let mut statement = tx
                    .prepare(
                        "SELECT namespace, disk_id, blob_name, meta_json FROM entries
                         WHERE fresh_until_ms <= ?1",
                    )
                    .map_err(db_err)?;
                let rows = statement
                    .query_map(params![now], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })
                    .map_err(db_err)?;
                for row in rows {
                    let (namespace, disk_id, blob_name, meta_json) = row.map_err(db_err)?;
                    let meta: EntryMeta = serde_json::from_str(&meta_json).map_err(|error| {
                        CacheError::Storage(format!(
                            "malformed entry metadata during prune: {error}"
                        ))
                    })?;
                    let stale_elapsed = meta
                        .stale_until_ms
                        .is_none_or(|stale_until_ms| now_ms >= stale_until_ms);
                    if now_ms >= meta.fresh_until_ms && stale_elapsed {
                        expired.push((namespace, disk_id, blob_name));
                    }
                }
            }
            for (namespace, disk_id, blob_name) in &expired {
                tx.execute(
                    "DELETE FROM entries WHERE namespace = ?1 AND disk_id = ?2",
                    params![namespace, disk_id],
                )
                .map_err(db_err)?;
                if let Some(name) = blob_name {
                    blob_candidates.push(name.clone());
                }
            }
            tx.commit().map_err(db_err)?;
            expired.len() as u64
        };
        for name in &blob_candidates {
            self.remove_blob_if_unreferenced(&inner.conn, name);
        }
        inner.counters.deletes = inner.counters.deletes.saturating_add(removed);
        Ok(removed)
    }

    fn flush(&self) -> Result<(), CacheError> {
        let guard = self.lock_inner();
        let busy: i64 = guard
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .map_err(db_err)?;
        if busy != 0 {
            return Err(CacheError::Storage(format!(
                "SQLite WAL checkpoint was blocked by {busy} active reader(s)"
            )));
        }
        drop(guard);
        set_db_files_private_permissions_best_effort(&self.cache_dir);
        Ok(())
    }

    fn stats(&self) -> Result<DiskStats, CacheError> {
        let guard = self.lock_inner();
        let inner = &*guard;
        let entries: i64 = inner
            .conn
            .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
            .map_err(db_err)?;
        let bytes: i64 = inner
            .conn
            .query_row(
                "SELECT COALESCE(SUM(accounted_bytes), 0) FROM entries",
                [],
                |row| row.get(0),
            )
            .map_err(db_err)?;
        let (blob_files, blob_bytes): (i64, i64) = inner
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM (
                    SELECT MAX(blob_size) AS size FROM entries
                    WHERE storage_kind = 1 AND blob_name IS NOT NULL
                    GROUP BY blob_name
                 )",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(db_err)?;
        let counters = inner.counters;
        Ok(DiskStats {
            engine: "sqlite".to_string(),
            sqlite_version: rusqlite::version().to_string(),
            entries: u64_from_sqlite(entries)?,
            bytes: u64_from_sqlite(bytes)?,
            blob_files: u64_from_sqlite(blob_files)?,
            blob_bytes: u64_from_sqlite(blob_bytes)?,
            reads: counters.reads,
            writes: counters.writes,
            deletes: counters.deletes,
            evictions: counters.evictions,
            corruptions: counters.corruptions,
            quarantined: counters.quarantined,
            encryption_enabled: self.config.keyring.is_some(),
        })
    }
}

fn db_err(error: rusqlite::Error) -> CacheError {
    CacheError::Storage(format!("SQLite error: {error}"))
}

fn io_err(error: std::io::Error) -> CacheError {
    CacheError::Storage(format!("I/O error: {error}"))
}

fn accounting_underflow() -> CacheError {
    CacheError::Storage("inconsistent accounted byte totals in entries table".to_string())
}

fn u64_from_sqlite(value: i64) -> Result<u64, CacheError> {
    u64::try_from(value)
        .map_err(|_| CacheError::Storage("negative value in entries accounting column".to_string()))
}

fn u64_to_sqlite(value: u64) -> Result<i64, CacheError> {
    i64::try_from(value)
        .map_err(|_| CacheError::InvalidInput("value exceeds SQLite integer range".to_string()))
}

/// Saturating `u64` -> `i64` conversion for SQLite timestamp index columns.
///
/// Values above `i64::MAX` saturate at `i64::MAX` (never wrap negative) while
/// `meta_json` retains exact `u64` timestamps. This mapping is monotonic.
fn saturating_timestamp(value_ms: u64) -> i64 {
    i64::try_from(value_ms).unwrap_or(i64::MAX)
}

fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn byte_len(text: &str) -> u64 {
    u64::try_from(text.len()).unwrap_or(u64::MAX)
}

/// Computes the accounted bytes for one entry.
///
/// The charge covers the metadata JSON, identity columns, per-row overhead,
/// subject index rows, nonce/key id when encrypted, and the stored payload
/// bytes (plaintext or ciphertext length, including the AEAD tag). For blob
/// entries the payload charge is counted for every referencing entry even when
/// identical blobs share one content-addressed file.
fn accounted_bytes(
    stored: &StoredEntry,
    meta_json: &str,
    key_id: Option<&str>,
    stored_payload_len: u64,
) -> u64 {
    let meta = &stored.entry.meta;
    let mut total = ENTRY_ROW_OVERHEAD_BYTES
        .saturating_add(byte_len(meta_json))
        .saturating_add(byte_len(&stored.namespace))
        .saturating_add(byte_len(&stored.disk_id))
        .saturating_add(byte_len(&stored.key_hash))
        .saturating_add(byte_len(&meta.version))
        .saturating_add(stored_payload_len);
    for subject in &meta.subjects {
        total = total
            .saturating_add(SUBJECT_ROW_OVERHEAD_BYTES)
            .saturating_add(byte_len(subject));
    }
    if let Some(key_id) = key_id {
        total = total
            .saturating_add(ENCRYPTED_META_OVERHEAD_BYTES)
            .saturating_add(byte_len(key_id));
    }
    total
}

fn configure_connection(conn: &Connection) -> Result<(), CacheError> {
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(db_err)?;
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .map_err(db_err)?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(CacheError::Storage(format!(
            "failed to enable SQLite WAL journal mode (got '{journal_mode}')"
        )));
    }
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .map_err(db_err)?;
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .map_err(db_err)?;
    if foreign_keys != 1 {
        return Err(CacheError::Storage(
            "failed to enable SQLite foreign key enforcement".to_string(),
        ));
    }
    Ok(())
}

fn initialize_schema(conn: &mut Connection) -> Result<(), CacheError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db_err)?;
    let meta_exists: i64 = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    let user_tables: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    let mut initialize = false;
    if meta_exists != 0 {
        let version: Option<String> = tx
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        match version {
            Some(version) => {
                let parsed: u64 = version.trim().parse().map_err(|_| {
                    CacheError::Storage(format!(
                        "cache database has an invalid schema version '{version}'"
                    ))
                })?;
                if parsed > SCHEMA_VERSION {
                    return Err(CacheError::Storage(format!(
                        "cache database schema version {parsed} is newer than supported version {SCHEMA_VERSION}"
                    )));
                }
                if parsed < SCHEMA_VERSION {
                    tx.execute_batch(SCHEMA_SQL).map_err(db_err)?;
                    tx.execute(
                        "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        params![SCHEMA_VERSION.to_string()],
                    )
                    .map_err(db_err)?;
                }
            }
            None => {
                if user_tables != 0 {
                    return Err(CacheError::Storage(
                        "cache database schema is missing schema_version and contains unknown tables"
                            .to_string(),
                    ));
                }
                initialize = true;
            }
        }
    } else {
        if user_tables != 0 {
            return Err(CacheError::Storage(
                "cache database has an unrecognized schema (missing meta table)".to_string(),
            ));
        }
        initialize = true;
    }
    if initialize {
        tx.execute_batch(SCHEMA_SQL).map_err(db_err)?;
        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )
        .map_err(db_err)?;
    }
    tx.commit().map_err(db_err)?;
    verify_schema(conn)
}

fn verify_schema(conn: &Connection) -> Result<(), CacheError> {
    let meta_exists: i64 = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
            [],
            |row| row.get(0),
        )
        .map_err(db_err)?;
    if meta_exists == 0 {
        return Err(CacheError::Storage(
            "cache database schema is missing meta table".to_string(),
        ));
    }
    let version: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?;
    let Some(version) = version else {
        return Err(CacheError::Storage(
            "cache database schema is missing schema_version".to_string(),
        ));
    };
    let parsed: u64 = version.trim().parse().map_err(|_| {
        CacheError::Storage(format!(
            "cache database has an invalid schema version '{version}'"
        ))
    })?;
    if parsed > SCHEMA_VERSION {
        return Err(CacheError::Storage(format!(
            "cache database schema version {parsed} is newer than supported version {SCHEMA_VERSION}"
        )));
    }
    if parsed < SCHEMA_VERSION {
        return Err(CacheError::Storage(format!(
            "cache database schema version {parsed} requires an unsupported migration"
        )));
    }
    for sql in [
        "SELECT namespace, disk_id, key_hash, version, meta_json, storage_kind, payload,
                blob_name, blob_size, encoding, key_id, nonce, created_at_ms, fresh_until_ms,
                stale_until_ms, accounted_bytes
         FROM entries LIMIT 1",
        "SELECT namespace, kind, name, value FROM generations LIMIT 1",
        "SELECT namespace, subject, disk_id FROM subjects LIMIT 1",
    ] {
        conn.query_row(sql, [], |_| Ok(()))
            .optional()
            .map_err(|error| {
                CacheError::Storage(format!(
                    "cache database schema verification failed: {error}"
                ))
            })?;
    }
    Ok(())
}

fn fetch_row(
    conn: &Connection,
    namespace: &str,
    disk_id: &str,
) -> Result<Option<StoredRow>, CacheError> {
    conn.query_row(
        "SELECT key_hash, version, meta_json, storage_kind, payload, blob_name, blob_size,
                encoding, key_id, nonce
         FROM entries WHERE namespace = ?1 AND disk_id = ?2",
        params![namespace, disk_id],
        |row| {
            Ok(StoredRow {
                key_hash: row.get(0)?,
                version: row.get(1)?,
                meta_json: row.get(2)?,
                storage_kind: row.get(3)?,
                payload: row.get(4)?,
                blob_name: row.get(5)?,
                blob_size: row.get(6)?,
                encoding: row.get(7)?,
                key_id: row.get(8)?,
                nonce: row.get(9)?,
            })
        },
    )
    .optional()
    .map_err(db_err)
}

/// Selects one eviction victim: expired rows first (using the host wall clock
/// `now_ms` passed by `save` and saturating `i64` index timestamps), then
/// oldest by `created_at_ms`, then namespace and disk id.
///
/// Wall-clock expiry during quota eviction is an approximation for eviction
/// priority only (`SqliteDiskStore::open` has no injected `Clock`); entries
/// with timestamps above `i64::MAX` saturate at `i64::MAX` in the index. Read
/// classification and `prune_expired` always use exact timestamps and the
/// caller's `Clock`/`now_ms`.
fn select_victim(
    tx: &Transaction<'_>,
    namespace_filter: Option<&str>,
    incoming_namespace: &str,
    incoming_disk_id: &str,
    now_ms: u64,
) -> Result<Option<Victim>, CacheError> {
    let mut statement = tx
        .prepare(
            "SELECT namespace, disk_id, blob_name, accounted_bytes FROM entries
             WHERE NOT (namespace = ?1 AND disk_id = ?2)
               AND (?3 IS NULL OR namespace = ?3)
             ORDER BY CASE WHEN (fresh_until_ms <= ?4
                                 AND (stale_until_ms IS NULL OR stale_until_ms <= ?4))
                           THEN 0 ELSE 1 END,
                      created_at_ms ASC, namespace ASC, disk_id ASC
             LIMIT 1",
        )
        .map_err(db_err)?;
    let mut rows = statement
        .query(params![
            incoming_namespace,
            incoming_disk_id,
            namespace_filter,
            saturating_timestamp(now_ms)
        ])
        .map_err(db_err)?;
    let Some(row) = rows.next().map_err(db_err)? else {
        return Ok(None);
    };
    let namespace: String = row.get(0).map_err(db_err)?;
    let disk_id: String = row.get(1).map_err(db_err)?;
    let blob_name: Option<String> = row.get(2).map_err(db_err)?;
    let accounted: i64 = row.get(3).map_err(db_err)?;
    Ok(Some(Victim {
        namespace,
        disk_id,
        blob_name,
        accounted_bytes: u64_from_sqlite(accounted)?,
    }))
}

fn validate_generation_record(record: &GenerationRecord) -> Result<(), CacheError> {
    validate_namespace(&record.namespace)?;
    match record.kind.as_str() {
        KIND_NS => {
            if record.name != NAMESPACE_GENERATION_NAME {
                return Err(CacheError::InvalidInput(
                    "namespace generation records must use name \"*\"".to_string(),
                ));
            }
        }
        KIND_TAG => validate_tag(&record.name)?,
        KIND_SUBJECT => validate_subject(&record.name)?,
        other => {
            return Err(CacheError::InvalidInput(format!(
                "unknown generation record kind '{other}'"
            )));
        }
    }
    Ok(())
}

fn is_safe_blob_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.ends_with(".blob")
        && !name.contains("..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn write_blob_atomic(blobs_dir: &Path, name: &str, data: &[u8]) -> Result<(), CacheError> {
    let final_path = blobs_dir.join(name);
    let random = random_bytes::<8>()?;
    let tmp_path = blobs_dir.join(format!(".{name}.{}.tmp", hex::encode(random)));
    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    })();
    match write_result {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp_path);
            Err(CacheError::Storage(format!(
                "failed to write blob '{name}': {error}"
            )))
        }
    }
}

fn remove_tmp_files(dir: &Path) -> Result<u64, CacheError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(io_err(error)),
    };
    let mut removed = 0u64;
    for entry in entries {
        let entry = entry.map_err(io_err)?;
        if !entry.file_type().map_err(io_err)?.is_file() {
            continue;
        }
        if !entry.file_name().to_string_lossy().ends_with(".tmp") {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed = removed.saturating_add(1),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_err(error)),
        }
    }
    Ok(removed)
}

fn prune_quarantine(dir: &Path) -> Result<u64, CacheError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(io_err(error)),
    };
    let mut records: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(io_err)?;
        if !entry.file_type().map_err(io_err)?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".json") {
            records.push((name, entry.path()));
        }
    }
    records.sort_by(|left, right| left.0.cmp(&right.0));
    let mut removed = 0u64;
    if records.len() > MAX_QUARANTINE_FILES {
        let excess = records.len() - MAX_QUARANTINE_FILES;
        for (name, path) in records.into_iter().take(excess) {
            if remove_file_if_exists(&path) {
                removed = removed.saturating_add(1);
            }
            if let Some(stem) = name.strip_suffix(".json") {
                let copy = dir.join(format!("{stem}.blob.bin"));
                remove_file_if_exists(&copy);
            }
        }
    }
    Ok(removed)
}

/// Removes `.blob.bin` files in `dir` that have no matching `<stem>.json`.
fn remove_unpaired_quarantine_blob_copies(dir: &Path) -> Result<u64, CacheError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(io_err(error)),
    };
    let mut names = Vec::new();
    let mut json_stems = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(io_err)?;
        if !entry.file_type().map_err(io_err)?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".json") {
            json_stems.insert(stem.to_string());
        }
        names.push(name);
    }
    let mut removed = 0u64;
    for name in names {
        let Some(stem) = name.strip_suffix(".blob.bin") else {
            continue;
        };
        if !json_stems.contains(stem) && remove_file_if_exists(&dir.join(&name)) {
            removed = removed.saturating_add(1);
        }
    }
    Ok(removed)
}

/// Best-effort removal of quarantine records matching `should_remove`, along
/// with their `.blob.bin` copies. Caller must hold `quarantine_lock`.
fn purge_quarantine_records<F>(dir: &Path, mut should_remove: F)
where
    F: FnMut(&str, &str, &str) -> bool,
{
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let namespace = value
            .get("namespace")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let disk_id = value.get("disk_id").and_then(|v| v.as_str()).unwrap_or("");
        let meta_json = value
            .get("meta_json")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if should_remove(namespace, disk_id, meta_json) {
            remove_file_if_exists(&path);
            remove_file_if_exists(&dir.join(format!("{stem}.blob.bin")));
        }
    }
}

fn meta_json_has_any_subject(meta_json: &str, subjects: &[String]) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(meta_json) else {
        return false;
    };
    value
        .get("subjects")
        .and_then(|v| v.as_array())
        .is_some_and(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .any(|subject| subjects.iter().any(|target| target == subject))
        })
}

/// Removes a file, returning true only when it existed and was removed.
fn remove_file_if_exists(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(_) => false,
    }
}

/// Fails with `PolicyViolation` when a database uses encryption mode and no
/// key ring was supplied. Opens the database strictly read-only and performs
/// no writes to `cache.db` or WAL files.
fn check_keyless_open_allowed(db_path: &Path) -> Result<(), CacheError> {
    // When no non-empty WAL exists (normal cleanly closed database), open via
    // `immutable=1` so SQLite never creates `-wal` or `-shm` files either.
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    let wal_has_frames = fs::metadata(&wal_path)
        .map(|metadata| metadata.len() > 0)
        .unwrap_or(false);
    let conn = if wal_has_frames {
        Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(db_err)?
    } else {
        let uri = immutable_sqlite_uri(db_path);
        Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(db_err)?
    };
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))
        .map_err(db_err)?;

    let meta_mode: Option<String> = if table_exists(&conn, "meta")? {
        conn.query_row(
            "SELECT value FROM meta WHERE key = 'encryption_mode'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)?
    } else {
        None
    };
    let has_encrypted_rows: bool = if table_exists(&conn, "entries")? {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE encoding = ?1)",
            [ENCODING_XCHACHA20POLY1305],
            |row| row.get(0),
        )
        .map_err(db_err)?
    } else {
        false
    };
    drop(conn);

    if meta_mode.as_deref() == Some("enabled") || has_encrypted_rows {
        return Err(CacheError::PolicyViolation(
            "cache database has encryption enabled; opening it requires its encryption key ring"
                .to_string(),
        ));
    }
    Ok(())
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool, CacheError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
    .map_err(db_err)
}

fn immutable_sqlite_uri(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file:");
    for byte in normalized.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'.' | b'_' | b'-') {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri.push_str("?immutable=1");
    uri
}

/// Persists `encryption_mode` (`enabled` with a key ring, `none` without).
/// Keyless callers have already passed `check_keyless_open_allowed`, so this
/// never flips an enabled database back to `none`.
fn persist_encryption_mode(conn: &Connection, keyring_present: bool) -> Result<(), CacheError> {
    let mode = if keyring_present { "enabled" } else { "none" };
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('encryption_mode', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![mode],
    )
    .map_err(db_err)?;
    Ok(())
}

fn private_open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(0o600);
    options
}

fn write_private_file_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    file.write_all(data)
}

fn set_db_files_private_permissions_best_effort(cache_dir: &Path) {
    for name in [DB_FILE_NAME, "cache.db-wal", "cache.db-shm"] {
        set_file_private_permissions_best_effort(&cache_dir.join(name));
    }
}

#[cfg(unix)]
fn apply_dir_private_permissions(path: &Path) -> Result<(), CacheError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(io_err)
}

#[cfg(not(unix))]
fn apply_dir_private_permissions(_path: &Path) -> Result<(), CacheError> {
    Ok(())
}

#[cfg(unix)]
fn set_file_private_permissions_best_effort(path: &Path) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_file_private_permissions_best_effort(_path: &Path) {}
