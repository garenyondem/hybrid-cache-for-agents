# agentcache-disk

SQLite disk tier for AgentCache v0.1. It implements `agentcache_core::DiskStore` with bundled SQLite in WAL mode and checksummed blob files.

## Files and directories

The store uses this layout under `DiskConfig::cache_dir`:

- `cache.db`: SQLite database with metadata, inline payloads, generations, and subject indexes.
- `cache.db-wal` and `cache.db-shm`: SQLite WAL files.
- `cache.lock`: exclusive process lock file.
- `blobs/`: blob files for payloads larger than `blob_threshold_bytes`.
- `quarantine/`: records for corrupt entries.

## Public API

```rust
pub struct NamespaceQuota { pub max_bytes: Option<u64>, pub max_entries: Option<u64> }
pub struct KeyRing { pub active_key_id: String, pub keys: BTreeMap<String, [u8; 32]> }
impl KeyRing {
    pub fn from_hex(active_key_id: &str, keys: &BTreeMap<String, String>) -> Result<Self, CacheError>;
    pub fn validate(&self) -> Result<(), CacheError>;
}
pub struct DiskConfig {
    pub cache_dir: PathBuf,
    pub max_disk_bytes: u64,
    pub blob_threshold_bytes: u64,
    pub namespace_quotas: BTreeMap<String, NamespaceQuota>,
    pub keyring: Option<KeyRing>,
}
impl DiskConfig { pub fn new(cache_dir: impl Into<PathBuf>) -> Self; }
pub struct RecoveryReport {
    pub removed_temp_files: u64,
    pub removed_orphan_blobs: u64,
    pub removed_expired_entries: u64,
    pub removed_quarantine_files: u64,
    pub quarantined_entries: u64,
}
pub struct SqliteDiskStore { /* ... */ }
impl SqliteDiskStore {
    pub fn open(config: DiskConfig) -> Result<Self, CacheError>;
    pub fn recover(&self) -> Result<RecoveryReport, CacheError>;
    pub fn cache_dir(&self) -> &Path;
}
impl DiskStore for SqliteDiskStore { /* all trait methods */ }
```

`DiskConfig::new` uses 1 GiB for `max_disk_bytes` and 64 KiB for `blob_threshold_bytes`. It sets no quotas and no key ring.

`KeyRing::from_hex` requires 64 hexadecimal characters for each key. It rejects an active key id that is absent from `keys`. Error messages never include key bytes. `Debug` output shows key ids only.

`SqliteDiskStore` is `Send + Sync`. It is usable as `Arc<dyn DiskStore>`.

On Unix, `open` sets `cache_dir`, `blobs/`, and `quarantine/` to mode `0700`. Database, WAL/SHM, lock, blob, and quarantine files are created or set to mode `0600` (best-effort for tightening pre-existing files).

## Open procedure

`SqliteDiskStore::open` runs these steps:

1. Validate `keyring` (when present) and every `namespace_quotas` scope key with `validate_namespace_scope`. Invalid scopes return `CacheError::InvalidInput` (`invalid_input`) before creating files.
2. Create `cache_dir`, `blobs/`, and `quarantine/` (`0700` on Unix).
3. Open `cache.lock` and take an exclusive lock with `File::try_lock`. Return `CacheError::Storage` when the lock is busy.
4. **Encryption-mode guard:** if `config.keyring` is `None` and `cache.db` exists, read `meta.encryption_mode` and check `entries.encoding` with a strictly read-only SQLite connection. If `encryption_mode` is `enabled` (or, on older databases without the key, any `encoding = 1` row exists), fail with `CacheError::PolicyViolation` (`policy_violation`) before `recover()` and before any write to `cache.db` or WAL.
5. Open `cache.db` (pre-created `0600` on Unix) and set `journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`, and a 5000 ms busy timeout.
6. Create or verify the schema at version 1. Reject newer or unrecognized schema versions with `CacheError::Storage`.
7. Persist `encryption_mode` in `meta`: `'enabled'` when a key ring is configured (set permanently, never flipped back to `'none'`), `'none'` otherwise.
8. Run `recover()`.

Once a database has been opened with a key ring, it always requires a key ring afterwards. Legacy plaintext rows remain readable when a key ring is enabled. Encryption keys are not rotated or rewritten automatically on open.

`flush()` runs `PRAGMA wal_checkpoint(TRUNCATE)`. `Drop` makes a best-effort checkpoint and releases the lock.

## Schema (version 1)

The `meta` table holds `schema_version = "1"` and `encryption_mode` (`"none"` or `"enabled"`).

The `entries` table has primary key `(namespace, disk_id)` and these columns:

- `key_hash`, `version`, `meta_json`: identity columns and serialized `EntryMeta`.
- `storage_kind`: `0` for inline payloads, `1` for blob files.
- `payload`: inline payload bytes. This is `NULL` for blob entries.
- `blob_name`, `blob_size`: blob file name under `blobs/` and stored byte length.
- `encoding`: `0` for plaintext, `1` for XChaCha20-Poly1305 ciphertext.
- `key_id`, `nonce`: encryption key id and 24-byte nonce. These are `NULL` for plaintext.
- `created_at_ms`, `fresh_until_ms`, `stale_until_ms`: index timestamps for ordering and candidate preselection. Values above `i64::MAX` saturate at `i64::MAX` (never wrap negative); `meta_json` always keeps the exact `u64` timestamps.
- `accounted_bytes`: quota charge for this entry.

The `subjects` table has primary key `(namespace, subject, disk_id)`. It references `entries` with `ON DELETE CASCADE`.

The `generations` table has primary key `(namespace, kind, name)` and a `value` integer column. Generation records survive all deletes, prune operations, recovery, and restarts.

## Payload storage and encryption

A payload with plaintext length `<= blob_threshold_bytes` goes inline in `entries.payload`. A larger payload goes to a blob file.

Unencrypted blob files are content-addressed as `<sha256-hex>.blob`. Identical values share one file. The store deletes a blob file only when no entry references its name.

With a key ring, the store encrypts every new payload with XChaCha20-Poly1305. Inline and blob payloads both become ciphertext with a 16-byte tag. Each write gets a fresh random 24-byte nonce and uses `active_key_id`. Encrypted blob files use unique names of the form `e-<32-hex>.blob`.

The AEAD associated data binds a domain string, namespace, disk id, entry version, and key id. Each field has a length prefix. Reads use the key named by the row's `key_id`, so old keys stay readable after rotation. A missing key id, a wrong key, or tampered data makes an entry corrupt on `load`. A missing key ring is refused up front by the encryption-mode guard on `open`.

Metadata stays plaintext. This includes timestamps, tags, subjects, provenance, version, and the plaintext checksum.

## Reads, writes, and counters

A load reads metadata first, then the inline payload or blob file. It verifies blob length, AEAD authentication, plaintext checksum, and `size_bytes`. Successful loads do not write to SQLite. `load` does not filter by time: expiry is decided by `HybridCache` (or `prune_expired`).

All counters start at zero on each `open` and stay in memory.

- `reads`: increments on a `load` that returns `Ok(Some(_))`. Misses and corrupt entries do not increment it.
- `writes`: increments on each successful `save` and `save_generation`.
- `deletes`: increments by the number of live entry rows removed by `delete`, `delete_subjects`, `delete_namespace`, and `prune_expired`. This counter excludes evictions, quarantine-record removals, corrupt-entry removals, and same-key replacements.
- `evictions`: increments for each entry removed by `save` to satisfy a quota.
- `corruptions`: increments when `load` detects a corrupt entry.
- `quarantined`: increments only when a quarantine `.json` record was actually written for a corrupt entry.
- `encryption_enabled`: true when a key ring is configured.

Gauges `entries`, `bytes`, `blob_files`, and `blob_bytes` come from current rows. `blob_files` counts distinct referenced blob names. `blob_bytes` sums the stored size of each distinct referenced blob.

## Accounting and quotas

`accounted_bytes` covers these items:

- A fixed 256-byte row overhead, plus `meta_json`, namespace, disk id, key hash, and version lengths.
- 64 bytes plus the subject length for each subject index row.
- For encrypted entries, the 24-byte nonce plus the key id length.
- Stored payload bytes. This is the plaintext length, or the plaintext length plus 16 for encrypted entries.

`stats.bytes` is the sum of `accounted_bytes` over all entries. Shared unencrypted blobs count their payload for each referencing entry. `blob_bytes` reports actual file bytes once per blob.

`max_disk_bytes` limits the global sum. A namespace quota applies when `namespace_matches_scope(namespace, key)` is true. The effective quota on each dimension is the minimum of all matching values. Scope keys in `namespace_quotas` must pass `validate_namespace_scope`.

`save` applies these rules inside one immediate SQLite transaction:

1. Reject an entry that exceeds the global or effective namespace limit alone. Return `CacheError::QuotaExceeded` without changes.
2. Exclude the incoming key's old row from usage totals.
3. If global or namespace usage is over a limit, select a victim. A namespace violation limits victims to that namespace.
4. Prefer expired entries. Order the remaining entries by `created_at_ms`, then namespace, then disk id. Never select the incoming key.
5. Commit all evictions, the replacement, and the insert together. A failure rolls back all evictions.

Quota eviction checks expiry with the host wall clock (`SystemTime`) and saturating `i64` index timestamps. This is an eviction-order approximation only: `open` has no `Clock`. Reads and `prune_expired` classify with exact `u64` timestamps (and `HybridCache` uses its injected `Clock`).

`save` writes blob files (temp file + `sync_all` + atomic rename) while holding the store's `inner` mutex before the SQLite transaction. Every blob write, post-commit unlink, failure cleanup, and `recover()` blob scan runs under `inner`. On transaction failure, cleanup removes the blob written by that save only if zero committed rows reference it (`remove_blob_if_unreferenced`).

## Corruption and quarantine

`load` treats these conditions as corruption: malformed metadata, a version mismatch, unknown encoding or storage kind, an unsafe blob name, a missing or unreadable blob file, a blob size mismatch or truncation, an AEAD failure, a missing key id in a configured key ring, a checksum mismatch, or a size mismatch.

On corruption, the store does these steps:

1. Inside `inner`: delete the entry row (subject index rows cascade), delete the blob file if unreferenced, and increment `corruptions`.
2. Release `inner`, and under the separate `quarantine_lock`: write a best-effort record `<16-digit-ms>-<random>.json` under `quarantine/` (with a `<stem>.blob.bin` copy when corrupt blob bytes were read), and prune records above the 128-record cap. All quarantine file writes and pruning run outside `inner`.
3. Increment `quarantined` only when the `.json` record write succeeded.
4. Return `Ok(None)`.

`quarantine/` holds at most 128 `.json` records at all times (enforced after every quarantine write and by `recover()`). Overflow removes the oldest records and their `.blob.bin` copies.

Erasure also covers quarantine records (best-effort, under `quarantine_lock` after the SQLite delete commits):

- `delete(namespace, disk_id)` removes quarantine records with matching `namespace` and `disk_id`.
- `delete_subjects(namespace, subjects)` removes quarantine records in `namespace` whose `meta_json.subjects` intersect `subjects`.
- `delete_namespace(namespace)` removes quarantine records in `namespace`.

A quarantine record contains only stored bytes and metadata. For encrypted entries, payload bytes are ciphertext, though `meta_json` (timestamps, tags, subjects, provenance) is plaintext. With encryption disabled, quarantine copies contain plaintext payloads.

## Recovery

`recover()` runs these steps:

1. Verify the schema version and required columns.
2. Remove `*.tmp` files from `cache_dir`, `blobs/`, and `quarantine/`.
3. Remove files in `blobs/` that no entry references.
4. Delete the oldest quarantine records above the 128-record cap, with their blob copies.
5. Remove unpaired `.blob.bin` files in `quarantine/` that have no matching `<stem>.json` (counted in `RecoveryReport.removed_quarantine_files`).

`recover()` does **not** delete expired rows: `RecoveryReport.removed_expired_entries` is always `0` (kept for API compatibility). Call `prune_expired` or `HybridCache::prune` to remove expired entries using the caller's clock. `recover()` never deletes referenced blob files and does not read payloads, so corruption detection stays lazy on `load` and `quarantined_entries` is `0`.

`prune_expired(now_ms)` preselects rows with `fresh_until_ms <= saturating_i64(now_ms)` and then filters each candidate by exact `u64` timestamps from `meta_json`: an entry is removed iff `now_ms >= fresh_until_ms` and (`stale_until_ms` is `None` or `now_ms >= stale_until_ms`). Exact `u64` timestamps above `i64::MAX` are never misclassified as expired.

## Limitations

- One mutex (`inner`) guards one SQLite connection and all blob operations. Blob writes, reads, unlinks, and recovery blob scans run one at a time in a process. Quarantine file I/O runs outside `inner` under a separate `quarantine_lock` (lock order `inner` -> `quarantine_lock`; never `quarantine_lock` -> `inner`).
- The exclusive `cache.lock` permits one store per cache directory. The store has no multi-writer support.
- Eviction uses FIFO approximation by `created_at_ms` and wall-clock expiry approximation. It does not track access frequency.
- Once encryption is enabled on a database, opening without its key ring fails with `policy_violation`. Losing all keys makes encrypted values unrecoverable.
- Counters are in memory and reset on each open.
- Schema version 1 has no migration path from other versions.
- Blob deletion after commit is best effort. Lingering files are unreferenced and removed by the next `recover()`.
- Recovery checks for corruption do not scan existing payloads. `RecoveryReport::quarantined_entries` is therefore zero.
- Blob cleanup covers top-level files in `blobs/`. It ignores subdirectories and symbolic links.
- `KeyRing` keys stay in process memory while the store is open.
