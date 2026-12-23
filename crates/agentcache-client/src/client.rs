//! Blocking localhost HTTP client and daemon discovery.

use std::env;
use std::fmt;
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentcache_protocol::{
    daemon_info_path, default_home, fallback_code_for_status, read_daemon_info, DaemonInfo,
    DeleteRequestWire, DeleteResponse, EraseRequestWire, EraseResponse, ErrorEnvelope,
    GetRequestWire, GetResponse, GetState, HealthResponse, InvalidateRequestWire,
    InvalidateResponse, LeaseAcquireRequest, LeaseAcquireResponse, LeaseReleaseRequest,
    LeaseReleaseResponse, LeaseStatus, PruneResponse, SetRequestWire, SetResponse,
    ShutdownResponse, StatsResponse, API_PATH_ADMIN_SHUTDOWN, API_PATH_DELETE, API_PATH_ERASE,
    API_PATH_GET, API_PATH_HEALTH, API_PATH_INVALIDATE, API_PATH_LEASE_ACQUIRE,
    API_PATH_LEASE_RELEASE, API_PATH_PRUNE, API_PATH_SET, API_PATH_STATS, ENV_TOKEN, ENV_URL,
};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::config::{parse_loopback_url, Endpoint};
use crate::error::ClientError;
use crate::transport::send_request;

use crate::config::ClientConfig;

/// Blocking HTTP client for the local AgentCache daemon.
///
/// The client only connects to loopback HTTP endpoints. It keeps one idle
/// keep-alive TCP connection per client instance (`Connection: keep-alive`),
/// sends `Authorization: Bearer` on `/v1/*` calls, and applies the configured
/// timeout to connect, write, and read operations. Stale reused connections
/// that fail before any response bytes are retried once on a fresh connection.
/// The `Debug` output redacts the token.
#[derive(Clone)]
pub struct CacheClient {
    config: ClientConfig,
    endpoint: Endpoint,
    idle_stream: Arc<Mutex<Option<TcpStream>>>,
}

impl fmt::Debug for CacheClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheClient")
            .field("base_url", &self.config.base_url)
            .field("token", &"<redacted>")
            .field("timeout", &self.config.timeout)
            .finish()
    }
}

impl CacheClient {
    /// Creates a client from an explicit configuration.
    ///
    /// Returns [`ClientError::INVALID_INPUT`] when the base URL is not a
    /// loopback `http://` URL, the timeout is zero, or the token contains
    /// control characters. An empty token is allowed here so health checks can
    /// run without authentication; authenticated calls reject an empty token.
    pub fn new(config: ClientConfig) -> Result<Self, ClientError> {
        config.validate()?;
        let endpoint = parse_loopback_url(&config.base_url)?;
        Ok(Self {
            config,
            endpoint,
            idle_stream: Arc::new(Mutex::new(None)),
        })
    }

    /// Discovers daemon connection settings and creates a client.
    ///
    /// Base URL precedence:
    ///
    /// 1. Explicit `base_url` argument.
    /// 2. `AGENTCACHE_URL` environment variable.
    /// 3. The `daemon.json` file under `home`.
    ///
    /// Token precedence: explicit `token` argument, then `AGENTCACHE_TOKEN`.
    /// A token from `daemon.json` is used only when its `url` matches the
    /// resolved base URL (trailing slash ignored), so a token from one home is
    /// never sent to a different explicit or environment URL.
    ///
    /// `home` defaults to [`default_home`], which uses `AGENTCACHE_HOME`, then
    /// the user home directory plus `.agentcache`. Missing discovery data when
    /// the URL itself comes from `daemon.json` returns `connection_error`. A
    /// missing or unpairable token returns `invalid_input` before any request
    /// is sent. A corrupt discovery file in home mode returns `invalid_response`.
    pub fn discover(
        home: Option<&Path>,
        base_url: Option<&str>,
        token: Option<&str>,
    ) -> Result<Self, ClientError> {
        let explicit_url = non_empty(base_url);
        let env_url = env_non_empty(ENV_URL);
        let explicit_token = non_empty(token);
        let env_token = env_non_empty(ENV_TOKEN);
        let resolved_home = home.map(Path::to_path_buf).unwrap_or_else(default_home);
        let info_path = daemon_info_path(&resolved_home);

        if let Some(url) = explicit_url.or(env_url) {
            let token = match explicit_token.or(env_token) {
                Some(token) => token,
                None => {
                    // Borrow daemon.json's token only if it belongs to this URL.
                    let discovered_token = read_daemon_info(&resolved_home)
                        .ok()
                        .filter(|info| {
                            urls_match(&info.url, &url)
                                && info.token.as_deref().is_some_and(|t| !t.is_empty())
                        })
                        .and_then(|info| info.token);
                    match discovered_token {
                        Some(token) => token,
                        None => {
                            // Surface a loopback URL problem with its own clear message.
                            parse_loopback_url(&url)?;
                            return Err(ClientError::invalid_input(
                                "token is required when base_url is set explicitly (or provide AGENTCACHE_TOKEN)",
                            ));
                        }
                    }
                }
            };
            return Self::new(ClientConfig::new(url, token));
        }

        // Home discovery mode: neither base_url argument nor AGENTCACHE_URL set.
        let info = read_discovery_optional(&resolved_home)?.ok_or_else(|| {
            ClientError::connection_error(format!(
                "AgentCache daemon is not running: discovery file {} was not found; start it with `agentcache serve`",
                info_path.display()
            ))
        })?;
        if info.url.is_empty() {
            return Err(ClientError::invalid_response(format!(
                "discovery file {} has an empty url field",
                info_path.display()
            )));
        }
        let token = match explicit_token.or(env_token) {
            Some(token) => token,
            None => match info.token.filter(|token| !token.is_empty()) {
                Some(token) => token,
                None => {
                    return Err(ClientError::invalid_input(format!(
                        "discovery file {} does not contain a token; pass a token or set {ENV_TOKEN}",
                        info_path.display()
                    )));
                }
            },
        };

        Self::new(ClientConfig::new(info.url, token))
    }

    /// Returns the configured base URL.
    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    /// Returns the configured request timeout.
    pub fn timeout(&self) -> Duration {
        self.config.timeout
    }

    /// Calls `GET /health` without authentication.
    pub fn health(&self) -> Result<HealthResponse, ClientError> {
        self.request_json("GET", API_PATH_HEALTH, None, false)
    }

    /// Calls `POST /v1/get`.
    pub fn get(&self, request: &GetRequestWire) -> Result<GetResponse, ClientError> {
        let response: GetResponse = self.post_json(API_PATH_GET, request)?;
        match (&response.state, &response.entry) {
            (GetState::Miss, None) | (GetState::Fresh | GetState::Stale, Some(_)) => Ok(response),
            _ => Err(ClientError::invalid_response(
                "inconsistent get response: a hit must include an entry and a miss must omit it",
            )),
        }
    }

    /// Calls `POST /v1/set`.
    pub fn set(&self, request: &SetRequestWire) -> Result<SetResponse, ClientError> {
        self.post_json(API_PATH_SET, request)
    }

    /// Calls `POST /v1/delete`.
    pub fn delete(&self, request: &DeleteRequestWire) -> Result<DeleteResponse, ClientError> {
        self.post_json(API_PATH_DELETE, request)
    }

    /// Calls `POST /v1/invalidate`.
    pub fn invalidate(
        &self,
        request: &InvalidateRequestWire,
    ) -> Result<InvalidateResponse, ClientError> {
        self.post_json(API_PATH_INVALIDATE, request)
    }

    /// Calls `POST /v1/erase`.
    ///
    /// The request must select exactly one of `all` or `subjects`; otherwise
    /// the call fails with `invalid_input` without sending a request.
    pub fn erase(&self, request: &EraseRequestWire) -> Result<EraseResponse, ClientError> {
        request
            .selector()
            .map_err(|error| ClientError::invalid_input(error.message().to_string()))?;
        self.post_json(API_PATH_ERASE, request)
    }

    /// Calls `POST /v1/prune` with an empty JSON object.
    pub fn prune(&self) -> Result<PruneResponse, ClientError> {
        self.post_empty(API_PATH_PRUNE)
    }

    /// Calls `GET /v1/stats`.
    pub fn stats(&self) -> Result<StatsResponse, ClientError> {
        self.request_json("GET", API_PATH_STATS, None, true)
    }

    /// Calls `POST /v1/lease/acquire`.
    ///
    /// Validates `lease_ms` (`1..=300000`, default 30000) and the response
    /// shape before returning.
    pub fn lease_acquire(
        &self,
        request: &LeaseAcquireRequest,
    ) -> Result<LeaseAcquireResponse, ClientError> {
        request
            .resolved_lease_ms()
            .map_err(|error| ClientError::invalid_input(error.message().to_string()))?;
        let response: LeaseAcquireResponse = self.post_json(API_PATH_LEASE_ACQUIRE, request)?;
        validate_lease_response(&response)?;
        Ok(response)
    }

    /// Calls `POST /v1/lease/release`.
    pub fn lease_release(
        &self,
        request: &LeaseReleaseRequest,
    ) -> Result<LeaseReleaseResponse, ClientError> {
        if request.lease_id.is_empty() {
            return Err(ClientError::invalid_input("lease_id must not be empty"));
        }
        self.post_json(API_PATH_LEASE_RELEASE, request)
    }

    /// Calls `POST /v1/admin/shutdown`.
    pub fn shutdown(&self) -> Result<ShutdownResponse, ClientError> {
        self.post_empty(API_PATH_ADMIN_SHUTDOWN)
    }

    fn post_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        let bytes = serde_json::to_vec(body).map_err(|error| {
            ClientError::invalid_input(format!("cannot serialize request: {error}"))
        })?;
        self.request_json("POST", path, Some(&bytes), true)
    }

    fn post_empty<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        self.request_json("POST", path, Some(b"{}"), true)
    }

    fn request_json<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
        authenticated: bool,
    ) -> Result<T, ClientError> {
        if authenticated && self.config.token.is_empty() {
            return Err(ClientError::invalid_input(
                "a bearer token is required for this request; pass a token or use daemon discovery",
            ));
        }
        let mut head = String::with_capacity(256);
        head.push_str(method);
        head.push(' ');
        head.push_str(path);
        head.push_str(" HTTP/1.1\r\nHost: ");
        head.push_str(&self.endpoint.host_header);
        head.push_str("\r\nAccept: application/json\r\n");
        if let Some(body) = body {
            head.push_str("Content-Type: application/json\r\nContent-Length: ");
            head.push_str(&body.len().to_string());
            head.push_str("\r\n");
        }
        if authenticated {
            head.push_str("Authorization: Bearer ");
            head.push_str(&self.config.token);
            head.push_str("\r\n");
        }
        head.push_str("Connection: keep-alive\r\n\r\n");
        let mut request = head.into_bytes();
        if let Some(body) = body {
            request.extend_from_slice(body);
        }

        let mut idle = self
            .idle_stream
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let response = send_request(&self.endpoint, self.config.timeout, &request, &mut idle)?;
        if (200..300).contains(&response.status) {
            serde_json::from_slice::<T>(&response.body).map_err(|error| {
                ClientError::invalid_response(format!(
                    "invalid JSON response from {method} {path}: {error}"
                ))
            })
        } else {
            Err(parse_error_response(
                response.status,
                &response.body,
                path,
                &self.config.token,
            ))
        }
    }
}

fn parse_error_response(status: u16, body: &[u8], path: &str, token: &str) -> ClientError {
    let mut error = match serde_json::from_slice::<ErrorEnvelope>(body) {
        Ok(envelope) if !envelope.error.code.is_empty() => {
            ClientError::from_envelope(status, &envelope)
        }
        _ => ClientError::with_status(
            fallback_code_for_status(status),
            format!("HTTP {status} response from {path} was not an AgentCache error envelope"),
            status,
        ),
    };
    if !token.is_empty() && error.message.contains(token) {
        error.message = error.message.replace(token, "<redacted>");
    }
    error
}

fn validate_lease_response(response: &LeaseAcquireResponse) -> Result<(), ClientError> {
    let valid = match response.status {
        LeaseStatus::Hit => {
            matches!(response.state, Some(GetState::Fresh | GetState::Stale))
                && response.entry.is_some()
        }
        LeaseStatus::Acquired => {
            response
                .lease_id
                .as_deref()
                .is_some_and(|lease_id| !lease_id.is_empty())
                && response.expires_at_ms.is_some()
                && response.generations.is_some()
        }
        LeaseStatus::Wait => response.retry_after_ms.is_some() && response.expires_at_ms.is_some(),
    };
    if valid {
        Ok(())
    } else {
        Err(ClientError::invalid_response(format!(
            "lease/acquire returned a {:?} response with missing or invalid fields",
            response.status
        )))
    }
}

fn read_discovery_optional(home: &Path) -> Result<Option<DaemonInfo>, ClientError> {
    match read_daemon_info(home) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::InvalidData => Err(
            ClientError::invalid_response(format!("invalid AgentCache discovery file: {error}")),
        ),
        Err(error) => Err(ClientError::connection_error(format!(
            "cannot read AgentCache discovery file {}: {error}",
            daemon_info_path(home).display()
        ))),
    }
}

fn urls_match(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}
