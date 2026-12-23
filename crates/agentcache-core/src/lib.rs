//! AgentCache core library.
//!
//! This crate implements the parts of AgentCache that do not depend on a
//! concrete storage engine or runtime:
//!
//! - Key resolution for raw keys and canonical JSON keys (RFC 8785 JCS with
//!   domain-separated SHA-256 digests), see [`KeySpec`].
//! - Validation for namespaces, scope patterns, tags, subjects, schemas,
//!   content types, provenance, limits, and TTLs.
//! - The entry model ([`Entry`], [`EntryMeta`], [`Provenance`]) and entry state
//!   classification (fresh, stale, expired, invalid).
//! - Generation barriers for tag invalidation, subject erasure, and namespace
//!   erasure ([`GenerationTracker`]).
//! - A sharded, byte-bounded L1 memory cache with expired/invalid-first and
//!   least-recently-used eviction.
//! - [`HybridCache`], which combines L1 with any [`DiskStore`] implementation
//!   and provides in-process single-flight `get_or_load`.
//!
//! The disk tier is abstracted by the [`DiskStore`] trait, which
//! `agentcache-disk` implements. The core crate does not depend on SQLite,
//! async runtimes, web frameworks, or the disk crate.
//!
//! # Example
//!
//! ```
//! use std::sync::Arc;
//! use agentcache_core::{
//!     CacheError, Clock, CoreStats, DiskStats, DiskStore, GenerationRecord, GetRequest, GetResult,
//!     HybridCache, KeySpec, Persistence, Policy, SetRequest, StoredEntry, SystemClock,
//! };
//!
//! # struct MemoryDisk;
//! # impl DiskStore for MemoryDisk {
//! #     fn load(&self, _: &str, _: &str) -> Result<Option<StoredEntry>, CacheError> { Ok(None) }
//! #     fn save(&self, _: &StoredEntry) -> Result<(), CacheError> { Ok(()) }
//! #     fn delete(&self, _: &str, _: &str) -> Result<bool, CacheError> { Ok(false) }
//! #     fn load_generations(&self) -> Result<Vec<GenerationRecord>, CacheError> { Ok(Vec::new()) }
//! #     fn save_generation(&self, _: &GenerationRecord) -> Result<(), CacheError> { Ok(()) }
//! #     fn delete_subjects(&self, _: &str, _: &[String]) -> Result<u64, CacheError> { Ok(0) }
//! #     fn delete_namespace(&self, _: &str) -> Result<u64, CacheError> { Ok(0) }
//! #     fn prune_expired(&self, _: u64) -> Result<u64, CacheError> { Ok(0) }
//! #     fn flush(&self) -> Result<(), CacheError> { Ok(()) }
//! #     fn stats(&self) -> Result<DiskStats, CacheError> { Ok(DiskStats::default()) }
//! # }
//! let cache = HybridCache::open(
//!     Arc::new(MemoryDisk),
//!     Policy::default(),
//!     Arc::new(SystemClock),
//! )?;
//!
//! let mut set = SetRequest::new("tenant:acme", KeySpec::raw("greeting"), b"hello".to_vec(), 60_000);
//! set.persistence = Persistence::MemoryOnly;
//! let stored = cache.set(&set)?;
//! assert!(!stored.persisted);
//!
//! let got = cache.get(&GetRequest::new("tenant:acme", KeySpec::raw("greeting")))?;
//! assert_eq!(got.entry.unwrap().value, b"hello");
//! # Ok::<(), CacheError>(())
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod clock;
pub mod disk;
pub mod error;
pub mod generation;
pub mod hybrid;
pub mod key;
mod l1;
pub mod model;
pub mod policy;
pub mod requests;
pub mod stats;
mod sync;
pub mod validation;

pub use clock::{Clock, SystemClock};
pub use disk::{DiskStore, GenerationRecord, StoredEntry};
pub use error::CacheError;
pub use generation::{
    GenerationKind, GenerationSnapshot, GenerationTracker, KIND_NS, KIND_SUBJECT, KIND_TAG,
    NAMESPACE_GENERATION_NAME,
};
pub use hybrid::HybridCache;
pub use key::{
    compute_disk_id, compute_key_hash, parse_json_strict, sha256_hex, KeySpec, ResolvedKey,
    CANONICAL_KEY_PREFIX, KEY_DIGEST_DOMAIN, MAX_CANONICAL_COMPONENTS_BYTES, MAX_RAW_KEY_BYTES,
    RAW_KEY_PREFIX, RESOLVED_KEY_DOMAIN, STORAGE_ID_DOMAIN,
};
pub use model::{
    classify_entry, generate_version, Entry, EntryMeta, EntryState, Provenance, Sensitivity, Trust,
    CHECKSUM_HEX_LEN, DEFAULT_CONTENT_TYPE, MAX_PROVENANCE_PRODUCER_BYTES,
    MAX_PROVENANCE_SOURCE_BYTES, MAX_PROVENANCE_URI_BYTES, VERSION_HEX_LEN,
};
pub use policy::{
    Limits, Persistence, PersistenceDecision, Policy, DEFAULT_MAX_ENTRY_BYTES,
    DEFAULT_MAX_MEMORY_BYTES, DEFAULT_MAX_STALE_MS, DEFAULT_MAX_SUBJECTS, DEFAULT_MAX_TAGS,
    DEFAULT_MAX_TTL_MS,
};
pub use requests::{
    DeleteRequest, DeleteResult, EraseResult, GetRequest, GetResult, GetState, InvalidateRequest,
    InvalidateResult, PruneResult, SetRequest, SetResult,
};
pub use stats::{CoreStats, DiskStats, StatsSnapshot};
pub use validation::{
    namespace_matches_scope, validate_content_type, validate_namespace, validate_namespace_scope,
    validate_schema, validate_subject, validate_subjects, validate_tag, validate_tags,
    MAX_CONTENT_TYPE_BYTES, MAX_NAMESPACE_BYTES, MAX_SCHEMA_BYTES, MAX_SUBJECT_BYTES,
    MAX_TAG_BYTES,
};
