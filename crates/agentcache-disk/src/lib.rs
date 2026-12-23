//! SQLite and blob-file disk tier for AgentCache.
//!
//! This crate implements [`DiskStore`] on top of bundled SQLite in WAL mode.
//! Small value payloads are stored inline in SQLite; larger payloads are
//! written as checksummed files in `<cache_dir>/blobs/`. Optional
//! XChaCha20-Poly1305 encryption protects all new value payloads at rest.
//!
//! # Example
//!
//! ```
//! use agentcache_core::{DiskStore, Entry, EntryMeta, Provenance, StoredEntry};
//! use agentcache_disk::{DiskConfig, SqliteDiskStore};
//!
//! # fn main() -> Result<(), agentcache_core::CacheError> {
//! let dir = std::env::temp_dir().join(format!("agentcache-doc-{}", std::process::id()));
//! let store = SqliteDiskStore::open(DiskConfig::new(&dir))?;
//! let value = b"hello".to_vec();
//! let meta = EntryMeta {
//!     content_type: "text/plain".to_string(),
//!     size_bytes: value.len() as u64,
//!     created_at_ms: 1,
//!     fresh_until_ms: u64::MAX,
//!     stale_until_ms: None,
//!     version: "0123456789abcdef0123456789abcdef".to_string(),
//!     checksum: agentcache_core::sha256_hex(&value),
//!     tags: Vec::new(),
//!     subjects: Vec::new(),
//!     provenance: Provenance::default(),
//!     persisted: true,
//!     namespace_generation: 0,
//!     tag_generations: Default::default(),
//!     subject_generations: Default::default(),
//! };
//! store.save(&StoredEntry {
//!     disk_id: "disk-id".to_string(),
//!     namespace: "demo".to_string(),
//!     key_hash: "key-hash".to_string(),
//!     entry: Entry { meta, value },
//! })?;
//! let loaded = store.load("demo", "disk-id")?.expect("entry exists");
//! assert_eq!(loaded.entry.value, b"hello");
//! store.flush()?;
//! drop(store);
//! # let _ = std::fs::remove_dir_all(&dir);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod config;
mod crypto;
mod store;

pub use agentcache_core::DiskStore;
pub use config::{
    DiskConfig, KeyRing, NamespaceQuota, DEFAULT_BLOB_THRESHOLD_BYTES, DEFAULT_MAX_DISK_BYTES,
    KEY_BYTES, KEY_HEX_LEN,
};
pub use store::{
    RecoveryReport, SqliteDiskStore, BUSY_TIMEOUT_MS, ENCRYPTED_META_OVERHEAD_BYTES,
    ENTRY_ROW_OVERHEAD_BYTES, MAX_QUARANTINE_FILES, SCHEMA_VERSION, SUBJECT_ROW_OVERHEAD_BYTES,
};
