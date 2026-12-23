//! Error types for the AgentCache daemon.

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use agentcache_core::CacheError;

/// Errors returned while starting or running the daemon.
#[derive(Debug)]
pub enum DaemonError {
    /// The configuration file or one of its values is invalid.
    Config(String),
    /// Another daemon already holds the home lock (`daemon.lock`).
    HomeLocked(PathBuf),
    /// A filesystem operation failed.
    Io {
        /// What the daemon was doing when the operation failed.
        context: String,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// Binding the loopback listener failed.
    Bind {
        /// The address the daemon tried to bind.
        address: SocketAddr,
        /// The underlying I/O error.
        source: io::Error,
    },
    /// The cache or disk tier returned an error while opening or running.
    Cache(CacheError),
    /// The operating system random source failed.
    Random(String),
    /// The HTTP server failed.
    Serve(io::Error),
}

impl DaemonError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for DaemonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(message) => write!(formatter, "invalid configuration: {message}"),
            Self::HomeLocked(path) => write!(
                formatter,
                "another AgentCache daemon is already running for this home: lock {} is held",
                path.display()
            ),
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Bind { address, source } => {
                write!(formatter, "failed to bind {address}: {source}")
            }
            Self::Cache(error) => write!(formatter, "cache error: {error}"),
            Self::Random(message) => write!(formatter, "random source failure: {message}"),
            Self::Serve(error) => write!(formatter, "HTTP server error: {error}"),
        }
    }
}

impl std::error::Error for DaemonError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Bind { source, .. } => Some(source),
            Self::Cache(error) => Some(error),
            Self::Serve(error) => Some(error),
            Self::Config(_) | Self::HomeLocked(_) | Self::Random(_) => None,
        }
    }
}

impl From<CacheError> for DaemonError {
    fn from(error: CacheError) -> Self {
        Self::Cache(error)
    }
}
