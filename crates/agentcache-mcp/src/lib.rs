//! Stdio Model Context Protocol (MCP) server for AgentCache v0.1.
//!
//! The server reads newline-delimited JSON-RPC 2.0 messages from standard
//! input and writes one compact JSON-RPC message per line to standard output.
//! Standard output carries only valid MCP messages; diagnostics never go to
//! standard output. Closing standard input ends the server with exit code 0.
//!
//! # Dual-era MCP support
//!
//! - **Modern `2026-07-28`**: stateless requests carry
//!   `params._meta["io.modelcontextprotocol/protocolVersion"]` and
//!   `params._meta["io.modelcontextprotocol/clientCapabilities"]`. Unsupported
//!   versions fail with JSON-RPC `-32022`. Results include
//!   `resultType: "complete"` and
//!   `_meta["io.modelcontextprotocol/serverInfo"]`.
//! - **Legacy `2025-11-25` and earlier**: the `initialize` handshake selects a
//!   legacy session and results omit modern-only fields.
//!
//! # Tools and resources
//!
//! Tools: `cache_get`, `cache_set`, `cache_delete`, `cache_invalidate`, and
//! `cache_stats`. Resources: `agentcache://policy` and `agentcache://stats`.
//! Erase, prune, clear-all, and key enumeration are never exposed.
//!
//! # Auto-start
//!
//! Without an explicit URL (or ambient `AGENTCACHE_URL` when `home` is unset),
//! the server reads `<home>/daemon.json` directly and checks `/health` plus an
//! authenticated read probe. If no healthy daemon is running, it resolves the
//! config from `config`, `daemon-mode.json`, or `<home>/config.json` and spawns
//! `<current executable> serve --home <home>` (with `--config` when resolved)
//! detached, with output appended to `<home>/daemon-auto.log`, and polls for up
//! to 10 seconds.
//!
//! # Example
//!
//! ```no_run
//! use agentcache_mcp::{run, McpOptions};
//!
//! fn main() -> Result<(), agentcache_mcp::McpError> {
//!     run(McpOptions {
//!         home: None,
//!         url: None,
//!         token: None,
//!         config: None,
//!         binary_path: None,
//!     })
//! }
//! ```

#![deny(unsafe_code)]
#![warn(missing_docs)]

mod daemon;
mod resources;
mod server;
mod tools;

#[cfg(test)]
mod tests;

use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::Value;

pub use server::{CacheBackend, McpServer};

use server::{error_response, ERROR_PARSE};

/// Options for [`run`].
#[derive(Clone, Default)]
pub struct McpOptions {
    /// AgentCache home directory (`--home`).
    ///
    /// When `None`, `AGENTCACHE_HOME` or the protocol default home is used.
    pub home: Option<PathBuf>,
    /// Explicit daemon URL (`--url`). When set, discovery and auto-start are
    /// skipped.
    pub url: Option<String>,
    /// Explicit bearer token (`--token`). Falls back to `AGENTCACHE_TOKEN`.
    pub token: Option<String>,
    /// Optional JSON config file (`--config`) for daemon auto-start.
    pub config: Option<PathBuf>,
    /// Optional executable used for daemon auto-start (defaults to the
    /// current executable).
    pub binary_path: Option<PathBuf>,
}

impl fmt::Debug for McpOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpOptions")
            .field("home", &self.home)
            .field("url", &self.url)
            .field(
                "token",
                &self.token.as_ref().map(|_| "<redacted>".to_string()),
            )
            .field("config", &self.config)
            .field("binary_path", &self.binary_path)
            .finish()
    }
}

/// Fatal error returned by [`run`] or the MCP server setup.
///
/// The message never contains the bearer token. The `Debug` and `Display`
/// implementations print only this sanitized message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpError {
    message: String,
}

impl McpError {
    /// Creates an error from a sanitized message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the sanitized error message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for McpError {}

/// Runs the blocking stdio MCP server until standard input reaches EOF.
///
/// Before reading any messages the server resolves a daemon client. With an
/// explicit `url` (or ambient `AGENTCACHE_URL` when `home` is unset), the client
/// is built directly and a missing token is an error. In home mode the server
/// connects to a healthy running daemon when possible and auto-starts `<home>`
/// when `/health` is unreachable. Startup failures return [`McpError`];
/// standard output is never written to before the first JSON-RPC response.
pub fn run(options: McpOptions) -> Result<(), McpError> {
    let client = daemon::resolve_client(&options)?;
    let mut server = McpServer::new(client);
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_stdio(&mut server, stdin.lock(), stdout.lock())
}

/// Drives a newline-delimited JSON-RPC loop over arbitrary streams.
///
/// Reads lines from `reader`, writes one compact JSON-RPC response line per
/// request to `writer`, and flushes after every response. Blank lines are
/// ignored, notifications produce no output, and EOF returns `Ok(())`.
pub(crate) fn serve_stdio<B, R, W>(
    server: &mut McpServer<B>,
    mut reader: R,
    mut writer: W,
) -> Result<(), McpError>
where
    B: CacheBackend,
    R: BufRead,
    W: Write,
{
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let bytes_read = reader
            .read_until(b'\n', &mut buffer)
            .map_err(|error| McpError::new(format!("failed to read from stdin: {error}")))?;
        if bytes_read == 0 {
            break;
        }
        while buffer
            .last()
            .is_some_and(|byte| *byte == b'\n' || *byte == b'\r')
        {
            buffer.pop();
        }
        if buffer.is_empty() {
            continue;
        }
        let response = match std::str::from_utf8(&buffer) {
            Ok(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                server.handle_line(line)
            }
            Err(_) => Some(error_response(
                Value::Null,
                ERROR_PARSE,
                "Parse error",
                None,
            )),
        };
        if let Some(response) = response {
            write_message(&mut writer, &response)?;
        }
    }
    writer
        .flush()
        .map_err(|error| McpError::new(format!("failed to flush stdout: {error}")))?;
    Ok(())
}

fn write_message<W: Write>(writer: &mut W, message: &Value) -> Result<(), McpError> {
    let mut encoded = serde_json::to_string(message).map_err(|error| {
        McpError::new(format!("failed to serialize JSON-RPC response: {error}"))
    })?;
    // Compact serde_json output escapes newlines inside strings, so every
    // message stays on one line.
    encoded.push('\n');
    writer
        .write_all(encoded.as_bytes())
        .map_err(|error| McpError::new(format!("failed to write to stdout: {error}")))?;
    writer
        .flush()
        .map_err(|error| McpError::new(format!("failed to flush stdout: {error}")))?;
    Ok(())
}
