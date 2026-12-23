//! Client configuration and loopback URL validation.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use crate::error::ClientError;

/// Default request timeout: 30 seconds.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for a [`CacheClient`](crate::CacheClient).
///
/// The `Debug` output redacts the token.
#[derive(Clone, PartialEq, Eq)]
pub struct ClientConfig {
    /// Loopback base URL of the daemon, for example `http://127.0.0.1:41234`.
    pub base_url: String,
    /// Bearer token sent in the `Authorization` header on `/v1/*` requests.
    pub token: String,
    /// Connect, write, and read timeout for each request.
    pub timeout: Duration,
}

impl ClientConfig {
    /// Creates a configuration with [`DEFAULT_TIMEOUT`].
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            token: token.into(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Sets `timeout`.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Validates the base URL and timeout without connecting.
    pub fn validate(&self) -> Result<(), ClientError> {
        if self.timeout.is_zero() {
            return Err(ClientError::invalid_input(
                "timeout must be greater than zero",
            ));
        }
        if self.token.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(ClientError::invalid_input(
                "token must not contain control characters",
            ));
        }
        parse_loopback_url(&self.base_url).map(|_| ())
    }
}

impl fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientConfig")
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// A validated loopback HTTP endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    /// Host used for connecting: `127.0.0.1`, `localhost`, or `::1`.
    pub(crate) host: String,
    /// TCP port.
    pub(crate) port: u16,
    /// Value for the HTTP `Host` header.
    pub(crate) host_header: String,
    /// Original base URL for error messages.
    pub(crate) base_url: String,
}

fn url_error(reason: impl AsRef<str>) -> ClientError {
    ClientError::invalid_input(format!(
        "base_url must be a loopback http URL such as http://127.0.0.1:PORT: {}",
        reason.as_ref()
    ))
}

/// Parses and validates a loopback-only HTTP base URL.
///
/// Accepted forms: `http://127.0.0.1[:PORT]`, `http://localhost[:PORT]`, and
/// `http://[::1][:PORT]`. The port defaults to 80 when omitted. Paths other
/// than a single trailing slash, queries, fragments, userinfo, TLS, and remote
/// hosts are rejected.
pub(crate) fn parse_loopback_url(base_url: &str) -> Result<Endpoint, ClientError> {
    if base_url.is_empty() {
        return Err(url_error("base_url is empty"));
    }
    let Some((scheme, rest)) = base_url.split_once("://") else {
        return Err(url_error("missing http:// scheme"));
    };
    if !scheme.eq_ignore_ascii_case("http") {
        if scheme.eq_ignore_ascii_case("https") {
            return Err(url_error(
                "HTTPS is not supported; AgentCache uses loopback HTTP only",
            ));
        }
        return Err(url_error(format!(
            "unsupported scheme {scheme:?}; use http://"
        )));
    }
    let (authority, suffix) = match rest.find(['/', '?', '#']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if !(suffix.is_empty() || suffix == "/") {
        return Err(url_error(
            "base_url must not contain a path, query, or fragment",
        ));
    }
    if authority.is_empty() {
        return Err(url_error("missing host"));
    }
    if authority.contains('@') {
        return Err(url_error("userinfo is not allowed in base_url"));
    }

    let (host_part, port_text, bracketed) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return Err(url_error("unterminated IPv6 literal"));
        };
        let host = &after_open[..close];
        let remainder = &after_open[close + 1..];
        let port = if remainder.is_empty() {
            None
        } else if let Some(port) = remainder.strip_prefix(':') {
            Some(port)
        } else {
            return Err(url_error("unexpected characters after IPv6 literal"));
        };
        (host, port, true)
    } else {
        if authority.matches(':').count() > 1 {
            return Err(url_error(
                "IPv6 addresses must be bracketed, for example http://[::1]:PORT",
            ));
        }
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port), false),
            None => (authority, None, false),
        }
    };

    let port = match port_text {
        Some(text) => {
            if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(url_error("port must be a number in 1..=65535"));
            }
            let port: u16 = text
                .parse()
                .map_err(|_| url_error("port must be a number in 1..=65535"))?;
            if port == 0 {
                return Err(url_error("port must be in 1..=65535"));
            }
            port
        }
        None => 80,
    };

    if bracketed {
        let address: Ipv6Addr = host_part
            .parse()
            .map_err(|_| url_error("invalid IPv6 literal"))?;
        if !address.is_loopback() {
            return Err(url_error(
                "only http://127.0.0.1, http://localhost, or http://[::1] are allowed",
            ));
        }
        return Ok(Endpoint {
            host: "::1".to_string(),
            port,
            host_header: format!("[::1]:{port}"),
            base_url: base_url.to_string(),
        });
    }

    let host = host_part.to_ascii_lowercase();
    match host.as_str() {
        "127.0.0.1" | "localhost" => Ok(Endpoint {
            host: host.clone(),
            port,
            host_header: format!("{host}:{port}"),
            base_url: base_url.to_string(),
        }),
        _ => Err(url_error(
            "only http://127.0.0.1, http://localhost, or http://[::1] are allowed",
        )),
    }
}

/// Resolves endpoint addresses, trying IPv4 before IPv6 for `localhost`.
pub(crate) fn resolve_addresses(endpoint: &Endpoint) -> Result<Vec<SocketAddr>, ClientError> {
    match endpoint.host.as_str() {
        "127.0.0.1" => Ok(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, endpoint.port))]),
        "::1" => Ok(vec![SocketAddr::from((Ipv6Addr::LOCALHOST, endpoint.port))]),
        "localhost" => {
            let mut addresses: Vec<SocketAddr> = (endpoint.host.as_str(), endpoint.port)
                .to_socket_addrs()
                .map_err(|error| {
                    ClientError::connection_error(format!(
                        "cannot resolve localhost for {}: {error}",
                        endpoint.base_url
                    ))
                })?
                .collect();
            addresses.sort_by_key(|address| u8::from(address.is_ipv6()));
            if addresses.is_empty() {
                return Err(ClientError::connection_error(format!(
                    "cannot resolve localhost for {}: no addresses",
                    endpoint.base_url
                )));
            }
            Ok(addresses)
        }
        other => Err(url_error(format!("unsupported loopback host {other:?}"))),
    }
}
