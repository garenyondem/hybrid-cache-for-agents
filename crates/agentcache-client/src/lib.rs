//! Blocking localhost HTTP client for the AgentCache daemon (v0.1).
//!
//! # Quick start
//!
//! Discover the daemon from `<home>/daemon.json` and read a cached value:
//!
//! ```no_run
//! use agentcache_client::{CacheClient, GetRequestWire, KeySpec};
//!
//! let client = CacheClient::discover(None, None, None)?;
//! let response = client.get(&GetRequestWire::new("app", KeySpec::raw("greeting")))?;
//! if let Some(entry) = response.entry {
//!     let bytes = entry.decode_value()?;
//!     println!("{} bytes", bytes.len());
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Or connect to an explicit loopback URL:
//!
//! ```no_run
//! use std::time::Duration;
//! use agentcache_client::{CacheClient, ClientConfig};
//!
//! let config = ClientConfig::new("http://127.0.0.1:41234", "token")
//!     .with_timeout(Duration::from_secs(5));
//! let client = CacheClient::new(config)?;
//! let health = client.health()?;
//! assert_eq!(health.status, "ok");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Discovery precedence and token pairing
//!
//! [`CacheClient::discover`] resolves the base URL from the explicit argument,
//! then `AGENTCACHE_URL`, then `<home>/daemon.json`. It resolves the token from
//! the explicit argument, then `AGENTCACHE_TOKEN`, then `<home>/daemon.json` —
//! and only borrows a token from `<home>/daemon.json` when its `url` matches the
//! resolved base URL (trailing slash ignored). An explicit URL without a
//! matching `daemon.json` token fails locally with `invalid_input` before any
//! network request is sent.
//!
//! The home directory is the explicit `home` argument, then `AGENTCACHE_HOME`,
//! then the user home directory plus `.agentcache`.
//!
//! # Errors
//!
//! Every method returns [`ClientError`]. Server errors keep the daemon's wire
//! error code and HTTP status. Client-side errors use `connection_error`,
//! `invalid_response`, or `invalid_input`. The bearer token never appears in
//! error messages or `Debug` output.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod client;
mod config;
mod error;
mod transport;

pub use client::CacheClient;
pub use config::{ClientConfig, DEFAULT_TIMEOUT};
pub use error::ClientError;

pub use agentcache_protocol;
pub use agentcache_protocol::{
    CacheError, DeleteRequestWire, DeleteResponse, EntryMetaWire, EntryWire, EraseRequestWire,
    EraseResponse, ErrorCode, ErrorEnvelope, GetRequestWire, GetResponse, GetState, HealthResponse,
    InvalidateRequestWire, InvalidateResponse, KeySpec, LeaseAcquireRequest, LeaseAcquireResponse,
    LeaseReleaseRequest, LeaseReleaseResponse, LeaseStatus, Persistence, Provenance, PruneResponse,
    Sensitivity, ServerStats, SetRequestWire, SetResponse, ShutdownResponse, StatsResponse, Trust,
};
