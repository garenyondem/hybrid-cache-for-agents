//! Shared helpers for daemon integration tests.

#![allow(dead_code)]

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use agentcache_client::{CacheClient, ClientConfig};
use agentcache_daemon::{serve, DaemonError, ServeOptions};
use agentcache_protocol::{read_daemon_info, DaemonInfo};
use tokio::task::JoinHandle;

static NEXT_HOME: AtomicU64 = AtomicU64::new(0);

/// Generates a random 64-lowercase-hex-character token for tests.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random source");
    hex::encode(bytes)
}

/// Returns a fresh temporary home path that does not exist yet.
pub fn unique_home(label: &str) -> PathBuf {
    let id = NEXT_HOME.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "agentcache-daemon-it-{label}-{}-{id}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    path
}

/// Builds a blocking client with a bounded timeout.
pub fn client_for(url: &str, token: &str) -> CacheClient {
    CacheClient::new(ClientConfig::new(url, token).with_timeout(Duration::from_secs(10)))
        .expect("valid loopback client configuration")
}

/// Polls `<home>/daemon.json` and `/health` until the daemon is ready.
pub async fn wait_for_daemon_info(home: &Path) -> DaemonInfo {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(info) = read_daemon_info(home) {
            let client = client_for(&info.url, "");
            if let Ok(health) = client.health() {
                if health.status == "ok" && health.name == "agentcache" {
                    return info;
                }
            }
        }
        if Instant::now() >= deadline {
            panic!(
                "daemon for home {} did not become ready within 15 seconds",
                home.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A daemon running in a background Tokio task with a temporary home.
pub struct TestDaemon {
    pub home: PathBuf,
    pub info: DaemonInfo,
    pub token: String,
    handle: Option<JoinHandle<Result<(), DaemonError>>>,
    remove_home: bool,
}

impl TestDaemon {
    /// Starts a daemon with a fresh temporary home.
    ///
    /// With `config: None` the daemon generates an admin token. With a config
    /// the caller must pass the admin bearer token from that config.
    pub async fn start(config: Option<serde_json::Value>, admin_token: Option<String>) -> Self {
        let home = unique_home("daemon");
        Self::start_in(home, config, admin_token).await
    }

    /// Starts a daemon in an existing (or new) home directory.
    pub async fn start_in(
        home: PathBuf,
        config: Option<serde_json::Value>,
        admin_token: Option<String>,
    ) -> Self {
        fs::create_dir_all(&home).expect("create test home");
        let config_path = config.map(|config| {
            let path = home.join("config.json");
            fs::write(
                &path,
                serde_json::to_vec_pretty(&config).expect("serialize test config"),
            )
            .expect("write test config");
            path
        });
        let options = ServeOptions {
            home: home.clone(),
            config_path,
            port_override: Some(0),
        };
        let handle = tokio::spawn(serve(options));
        let info = wait_for_daemon_info(&home).await;
        let token = match (&info.token, admin_token) {
            (Some(token), _) => token.clone(),
            (None, Some(token)) => token,
            (None, None) => panic!("config-mode daemon requires an admin token for tests"),
        };
        Self {
            home,
            info,
            token,
            handle: Some(handle),
            remove_home: true,
        }
    }

    pub fn client(&self) -> CacheClient {
        client_for(&self.info.url, &self.token)
    }

    pub fn client_with_token(&self, token: &str) -> CacheClient {
        client_for(&self.info.url, token)
    }

    pub fn addr(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self.info.port))
    }

    /// Sends an admin shutdown request and waits for the daemon task to finish.
    pub async fn stop_graceful(&mut self) -> Result<(), DaemonError> {
        let client = self.client();
        let response = client.shutdown().expect("admin shutdown request succeeds");
        assert!(response.ok, "shutdown response must be {{ok:true}}");
        self.finish().await
    }

    /// Waits for the daemon task to finish after shutdown was requested.
    pub async fn finish(&mut self) -> Result<(), DaemonError> {
        let handle = self.handle.take().expect("daemon handle present");
        let joined = tokio::time::timeout(Duration::from_secs(10), handle)
            .await
            .expect("daemon exits before timeout");
        joined.expect("daemon task does not panic")
    }

    /// Stops tracking the home directory so a restarted daemon can reuse it.
    pub fn into_home(mut self) -> PathBuf {
        assert!(
            self.handle.is_none(),
            "stop the daemon before reusing its home"
        );
        self.remove_home = false;
        self.home.clone()
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
        if self.remove_home {
            let _ = fs::remove_dir_all(&self.home);
        }
    }
}

/// Raw HTTP response used to check behavior the typed client does not send.
pub struct RawResponse {
    pub status: u16,
    pub body: String,
}

impl RawResponse {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|error| {
            panic!(
                "response body is not JSON ({error}): {:?}",
                self.body.chars().take(400).collect::<String>()
            )
        })
    }
}

fn decode_chunked(body: &str) -> String {
    let mut output = String::new();
    let mut rest = body;
    while let Some((size_line, after)) = rest.split_once("\r\n") {
        let size_text = size_line.trim().split(';').next().unwrap_or("");
        let Ok(size) = usize::from_str_radix(size_text, 16) else {
            break;
        };
        if size == 0 || after.len() < size {
            break;
        }
        output.push_str(&after[..size]);
        let remainder = &after[size..];
        rest = remainder.strip_prefix("\r\n").unwrap_or(remainder);
    }
    output
}

fn parse_raw_response(buffer: &[u8]) -> RawResponse {
    let text = String::from_utf8_lossy(buffer);
    let Some(header_end) = text.find("\r\n\r\n") else {
        panic!(
            "response has no header terminator: {:?}",
            &text[..text.len().min(400)]
        );
    };
    let head = &text[..header_end];
    let body = &text[header_end + 4..];
    let status_line = head.lines().next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid status line: {status_line:?}"));
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body = if chunked {
        decode_chunked(body)
    } else {
        body.to_string()
    };
    RawResponse { status, body }
}

/// Sends raw bytes to the daemon and reads the complete response.
///
/// Writing happens on a helper thread so responses that arrive before the
/// request body is fully sent (for example `413`) cannot deadlock the test.
pub fn raw_request(addr: SocketAddr, request: Vec<u8>) -> RawResponse {
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect to test daemon");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("set write timeout");
    let mut writer = stream.try_clone().expect("clone stream");
    let writer_thread = std::thread::spawn(move || {
        let _ = writer.write_all(&request);
        let _ = writer.flush();
    });
    let mut buffer = Vec::new();
    let _ = stream.read_to_end(&mut buffer);
    let _ = writer_thread.join();
    parse_raw_response(&buffer)
}

/// Sends a raw HTTP request with custom headers and optional body.
pub fn raw_request_with_headers(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawResponse {
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    if method != "GET" && method != "HEAD" {
        let has_content_type = headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
        if !has_content_type && !body.is_empty() {
            request.push_str("Content-Type: application/json\r\n");
        }
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(body);
    raw_request(addr, bytes)
}

pub fn raw_post(addr: SocketAddr, path: &str, token: Option<&str>, body: &[u8]) -> RawResponse {
    match token {
        Some(token) => {
            let bearer = format!("Bearer {token}");
            raw_request_with_headers(addr, "POST", path, &[("Authorization", &bearer)], body)
        }
        None => raw_request_with_headers(addr, "POST", path, &[], body),
    }
}

pub fn raw_get(addr: SocketAddr, path: &str, token: Option<&str>) -> RawResponse {
    match token {
        Some(token) => {
            let bearer = format!("Bearer {token}");
            raw_request_with_headers(addr, "GET", path, &[("Authorization", &bearer)], b"")
        }
        None => raw_request_with_headers(addr, "GET", path, &[], b""),
    }
}

/// Asserts that a raw response is the exact protocol error envelope.
pub fn assert_error_envelope(response: &RawResponse, status: u16, code: &str) {
    assert_eq!(
        response.status,
        status,
        "expected HTTP {status}, body: {:?}",
        response.body.chars().take(300).collect::<String>()
    );
    let json = response.json();
    assert_eq!(
        json["error"]["code"],
        code,
        "unexpected error code, body: {:?}",
        response.body.chars().take(300).collect::<String>()
    );
    let message = json["error"]["message"]
        .as_str()
        .expect("error.message must be a string");
    assert!(!message.is_empty(), "error.message must not be empty");
    let top = json.as_object().expect("envelope is an object");
    assert_eq!(top.len(), 1, "envelope must contain only 'error'");
    let inner = json["error"].as_object().expect("error is an object");
    assert_eq!(inner.len(), 2, "error must contain only code and message");
}

/// Returns all regular files under `dir` in deterministic order.
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}
