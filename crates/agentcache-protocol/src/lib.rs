//! Shared wire protocol for AgentCache v0.1.
//!
//! This crate defines the data shared by the daemon, the Rust client, the MCP
//! server, the CLI, and tests:
//!
//! - Protocol constants and HTTP API paths ([`PROTOCOL_VERSION`],
//!   [`API_PATH_GET`], ...).
//! - Discovery file helpers for `<home>/daemon.json` ([`DaemonInfo`],
//!   [`default_home`], [`read_daemon_info`], [`write_daemon_info_atomic`],
//!   [`remove_daemon_info`]).
//! - Error envelopes and the mapping from [`CacheError`] to HTTP status codes
//!   and wire error codes ([`ErrorEnvelope`], [`ErrorCode`],
//!   [`status_for_error`]).
//! - JSON request and response DTOs for every HTTP endpoint ([`GetRequestWire`],
//!   [`SetRequestWire`], [`LeaseAcquireRequest`], [`HealthResponse`], ...).
//!
//! # Key wire format
//!
//! Requests carry a nested `key` object that matches the core key spec:
//!
//! ```
//! use agentcache_protocol::{GetRequestWire, KeySpec};
//!
//! let request = GetRequestWire::new("app", KeySpec::raw("greeting"));
//! let json = serde_json::to_value(&request).unwrap();
//! assert_eq!(
//!     json,
//!     serde_json::json!({
//!         "namespace": "app",
//!         "key": {"key": "greeting"},
//!         "allow_stale": false
//!     })
//! );
//! ```
//!
//! Deserialization also accepts the flattened input form
//! `{ "namespace": "app", "key": "greeting" }` used by existing clients.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub use agentcache_core;

pub mod constants;
pub mod daemon;
pub mod error;
pub mod wire;

pub use constants::{
    max_request_body_bytes, API_PATH_ADMIN_SHUTDOWN, API_PATH_DELETE, API_PATH_ERASE, API_PATH_GET,
    API_PATH_HEALTH, API_PATH_INVALIDATE, API_PATH_LEASE_ACQUIRE, API_PATH_LEASE_RELEASE,
    API_PATH_PRUNE, API_PATH_SET, API_PATH_STATS, DAEMON_INFO_FILE_NAME,
    DEFAULT_AGENTCACHE_HOME_DIR, DEFAULT_CONTENT_TYPE, DEFAULT_LEASE_MS, ENV_HOME, ENV_TOKEN,
    ENV_URL, MAX_LEASES, MAX_LEASE_MS, MAX_REQUEST_BODY_BYTES, MAX_RETRY_AFTER_MS,
    MIN_RETRY_AFTER_MS, PROTOCOL_VERSION, REQUEST_BODY_OVERHEAD_BYTES, SERVER_NAME, SERVER_VERSION,
};
pub use daemon::{
    daemon_info_path, default_home, read_daemon_info, remove_daemon_info, unix_time_ms,
    write_daemon_info_atomic, DaemonInfo,
};
pub use error::{
    fallback_code_for_status, status_for_code, status_for_error, ApiErrorBody, ErrorCode,
    ErrorEnvelope,
};
pub use wire::{
    decode_base64, encode_base64, validate_erase_selector, DeleteRequestWire, DeleteResponse,
    EntryMetaWire, EntryWire, EraseRequestWire, EraseResponse, EraseSelection, GenerationsSnapshot,
    GetRequestWire, GetResponse, HealthResponse, InvalidateRequestWire, InvalidateResponse,
    LeaseAcquireRequest, LeaseAcquireResponse, LeaseReleaseRequest, LeaseReleaseResponse,
    LeaseStatus, PruneResponse, ServerStats, SetRequestWire, SetResponse, ShutdownResponse,
    StatsResponse,
};

// Re-export the core types that appear in protocol DTO signatures.
pub use agentcache_core::{
    CacheError, CoreStats, DiskStats, GenerationSnapshot, GetState, KeySpec, Persistence,
    Provenance, Sensitivity, Trust,
};
