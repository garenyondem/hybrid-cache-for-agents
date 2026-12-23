//! Local HTTP daemon for AgentCache v0.1.
//!
//! The daemon owns one AgentCache home directory (`--home`, `AGENTCACHE_HOME`,
//! or the default home resolved by the CLI). It holds an exclusive lock on
//! `<home>/daemon.lock`, opens the SQLite disk tier at `<home>/cache/`, binds
//! `127.0.0.1:<port>`, and publishes `<home>/daemon.json` after binding.
//!
//! # Entry points
//!
//! - [`serve`] runs the full lifecycle until Ctrl-C, a termination signal, or
//!   an authenticated `POST /v1/admin/shutdown`.
//! - [`serve_with_shutdown`] adds a caller-supplied shutdown future.
//!
//! # Security
//!
//! `/health` is unauthenticated. Every `/v1/*` request requires
//! `Authorization: Bearer <token>`. Tokens are compared through SHA-256
//! digests with a constant-time byte comparison, are never stored in runtime
//! state after startup, and are never logged. In generated-token mode the
//! admin token is written to `daemon.json`; with a configuration file
//! `daemon.json` omits the token.
//!
//! # Example
//!
//! ```no_run
//! use std::path::PathBuf;
//! use agentcache_daemon::{serve, ServeOptions};
//!
//! # async fn run() -> Result<(), agentcache_daemon::DaemonError> {
//! serve(ServeOptions {
//!     home: PathBuf::from("agentcache-home"),
//!     config_path: None,
//!     port_override: Some(0),
//! })
//! .await
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod auth;
mod config;
mod error;
mod leases;
mod listener;
mod runtime;
mod server;
mod state;

pub use error::DaemonError;
pub use runtime::{serve, serve_with_shutdown, ServeOptions, DAEMON_LOCK_FILE_NAME};
