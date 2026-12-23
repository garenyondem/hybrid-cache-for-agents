use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use agentcache_client::agentcache_protocol::agentcache_core::sha256_hex;
use agentcache_client::agentcache_protocol::{encode_base64, write_daemon_info_atomic, DaemonInfo};
use agentcache_client::{
    CacheClient, ClientConfig, DeleteRequestWire, EntryWire, EraseRequestWire, GetRequestWire,
    GetState, InvalidateRequestWire, KeySpec, LeaseAcquireRequest, LeaseReleaseRequest,
    LeaseStatus, Persistence, SetRequestWire,
};
use serde_json::{json, Value};

// ---------------------------------------------------------------------------
// Mock HTTP server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
    raw_head: String,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("request body is valid JSON")
    }
}

struct RawReply {
    bytes: Vec<u8>,
    delay: Duration,
    close_without_sending: bool,
    split_writes: bool,
    hold_after: Option<Receiver<()>>,
}

impl RawReply {
    fn json(status: u16, body: Value) -> Self {
        Self::raw(status, serde_json::to_vec(&body).unwrap())
    }

    fn raw(status: u16, body: impl Into<Vec<u8>>) -> Self {
        let body = body.into();
        let mut bytes = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        bytes.extend_from_slice(&body);
        Self::raw_bytes(bytes)
    }

    fn raw_bytes(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            delay: Duration::ZERO,
            close_without_sending: false,
            split_writes: false,
            hold_after: None,
        }
    }

    fn delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn close_without_sending() -> Self {
        Self {
            bytes: Vec::new(),
            delay: Duration::ZERO,
            close_without_sending: true,
            split_writes: false,
            hold_after: None,
        }
    }

    fn split(mut self) -> Self {
        self.split_writes = true;
        self
    }

    fn hold(mut self, release: Receiver<()>) -> Self {
        self.hold_after = Some(release);
        self
    }
}

struct MockServer {
    url: String,
    port: u16,
    requests: Receiver<CapturedRequest>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn finish(mut self) -> Vec<CapturedRequest> {
        if let Some(handle) = self.handle.take() {
            handle.join().expect("mock server thread panicked");
        }
        let mut requests = Vec::new();
        while let Ok(request) = self.requests.try_recv() {
            requests.push(request);
        }
        requests
    }
}

fn spawn_mock(replies: Vec<RawReply>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock listener");
    let port = listener.local_addr().unwrap().port();
    let (sender, requests) = mpsc::channel();
    let handle = thread::spawn(move || {
        for reply in replies {
            let Some(mut stream) = accept_with_timeout(&listener, Duration::from_secs(3)) else {
                break;
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&mut stream);
            let _ = sender.send(request);
            if reply.close_without_sending {
                drop(stream);
                continue;
            }
            if !reply.delay.is_zero() {
                thread::sleep(reply.delay);
            }
            if reply.split_writes {
                let middle = reply.bytes.len() / 2;
                let _ = stream.write_all(&reply.bytes[..middle]);
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(15));
                let _ = stream.write_all(&reply.bytes[middle..]);
                let _ = stream.flush();
            } else {
                let _ = stream.write_all(&reply.bytes);
                let _ = stream.flush();
            }
            if let Some(release) = reply.hold_after {
                let _ = release.recv_timeout(Duration::from_secs(5));
            }
            drop(stream);
        }
    });
    MockServer {
        url: format!("http://127.0.0.1:{port}"),
        port,
        requests,
        handle: Some(handle),
    }
}

fn accept_with_timeout(listener: &TcpListener, timeout: Duration) -> Option<TcpStream> {
    listener.set_nonblocking(true).ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                return Some(stream);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => return None,
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn read_request(stream: &mut TcpStream) -> CapturedRequest {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(position) = find_bytes(&buffer, b"\r\n\r\n") {
            break position;
        }
        let read = stream.read(&mut chunk).expect("read request head");
        if read == 0 {
            panic!("connection closed before request head finished");
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head_text = String::from_utf8(buffer[..head_end].to_vec()).expect("head is UTF-8");
    let mut lines = head_text.split("\r\n");
    let request_line = lines.next().expect("request line");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().expect("method").to_string();
    let path = parts.next().expect("path").to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').expect("header has colon");
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    let content_length: usize = headers
        .get("content-length")
        .map(|value| value.parse().expect("numeric content-length"))
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).expect("read request body");
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    CapturedRequest {
        method,
        path,
        headers,
        body,
        raw_head: head_text,
    }
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

const TOKEN: &str = "secret-token-123";

fn client_for(server: &MockServer, token: &str) -> CacheClient {
    CacheClient::new(
        ClientConfig::new(server.url.clone(), token).with_timeout(Duration::from_secs(2)),
    )
    .expect("valid loopback config")
}

fn health_json() -> Value {
    json!({"status": "ok", "name": "agentcache", "version": "0.1.0", "protocol": 1})
}

fn entry_json(value: &[u8], state_fresh_until: u64) -> Value {
    json!({
        "value": encode_base64(value),
        "content_type": "application/octet-stream",
        "size_bytes": value.len(),
        "created_at_ms": 1000,
        "fresh_until_ms": state_fresh_until,
        "stale_until_ms": null,
        "version": "a".repeat(32),
        "checksum": sha256_hex(value),
        "tags": ["t1"],
        "subjects": ["user:1"],
        "provenance": {"trust": "untrusted", "sensitivity": "internal"},
        "persisted": true
    })
}

fn meta_json(value: &[u8]) -> Value {
    let mut entry = entry_json(value, 61000);
    entry.as_object_mut().unwrap().remove("value");
    entry
}

fn error_reply(status: u16, code: &str, message: &str) -> RawReply {
    RawReply::json(status, json!({"error": {"code": code, "message": message}}))
}

// ---------------------------------------------------------------------------
// Request construction tests
// ---------------------------------------------------------------------------

#[test]
fn set_sends_post_json_headers_and_base64_body() {
    let value = b"\x00hello\xff".to_vec();
    let mock = spawn_mock(vec![RawReply::json(
        200,
        json!({"stored": true, "persisted": true, "entry": meta_json(&value)}),
    )]);
    let client = client_for(&mock, TOKEN);
    let expected_host = format!("127.0.0.1:{}", mock.port);
    let request = SetRequestWire::new("tenant:acme", KeySpec::raw("greeting"), &value, 60_000)
        .with_content_type("text/plain; charset=utf-8")
        .with_stale_ms(500)
        .with_tags(vec!["t1".to_string(), "t2".to_string()])
        .with_persistence(Persistence::Auto);

    let response = client.set(&request).unwrap();
    assert!(response.stored);
    assert!(response.persisted);
    assert_eq!(response.entry.size_bytes, value.len() as u64);
    assert_eq!(response.entry.checksum, sha256_hex(&value));
    assert_eq!(response.entry.tags, vec!["t1"]);
    assert_eq!(
        response.entry.provenance.trust,
        agentcache_client::Trust::Untrusted
    );

    let requests = mock.finish();
    assert_eq!(requests.len(), 1);
    let captured = &requests[0];
    assert_eq!(captured.method, "POST");
    assert_eq!(captured.path, "/v1/set");
    assert_eq!(captured.header("host"), Some(expected_host.as_str()));
    let expected_auth = format!("Bearer {TOKEN}");
    assert_eq!(
        captured.header("authorization"),
        Some(expected_auth.as_str())
    );
    assert_eq!(captured.header("content-type"), Some("application/json"));
    assert_eq!(captured.header("accept"), Some("application/json"));
    assert_eq!(captured.header("connection"), Some("keep-alive"));
    let expected_length = captured.body.len().to_string();
    assert_eq!(
        captured.header("content-length"),
        Some(expected_length.as_str())
    );

    let body = captured.json();
    assert_eq!(body["namespace"], "tenant:acme");
    assert_eq!(body["key"], json!({"key": "greeting"}));
    assert_eq!(body["value"], "AGhlbGxv/w==");
    assert_eq!(body["ttl_ms"], 60_000);
    assert_eq!(body["content_type"], "text/plain; charset=utf-8");
    assert_eq!(body["stale_ms"], 500);
    assert_eq!(body["tags"], json!(["t1", "t2"]));
    assert_eq!(body["persistence"], "auto");
    assert!(body.get("subjects").is_none());
    assert!(body.get("provenance").is_none());
    assert!(body.get("lease_id").is_none());

    // The serialized body deserializes back into the same protocol DTO.
    let parsed_request: SetRequestWire = serde_json::from_slice(&captured.body).unwrap();
    assert_eq!(parsed_request, request);
    assert_eq!(parsed_request.to_core_request().unwrap().value, value);
}

#[test]
fn get_sends_canonical_key_and_parses_hit_and_miss() {
    let value = b"hello".to_vec();
    let mock = spawn_mock(vec![
        RawReply::json(
            200,
            json!({"state": "fresh", "entry": entry_json(&value, 61000)}),
        ),
        RawReply::json(200, json!({"state": "miss"})),
    ]);
    let client = client_for(&mock, TOKEN);

    let request = GetRequestWire::new(
        "tenant:acme",
        KeySpec::canonical("prompt:v1", json!({"b": 2, "a": 1})),
    )
    .with_allow_stale(true);
    let response = client.get(&request).unwrap();
    assert_eq!(response.state, GetState::Fresh);
    let entry = response.entry.as_ref().unwrap();
    assert_eq!(entry.decode_value().unwrap(), value);
    let core_entry = EntryWire::to_entry(entry).unwrap();
    assert_eq!(core_entry.value, value);
    assert_eq!(core_entry.meta.checksum, sha256_hex(&value));

    let miss = client
        .get(&GetRequestWire::new("tenant:acme", KeySpec::raw("missing")))
        .unwrap();
    assert_eq!(miss.state, GetState::Miss);
    assert!(miss.entry.is_none());
    assert_eq!(serde_json::to_string(&miss).unwrap(), r#"{"state":"miss"}"#);

    let requests = mock.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/get");
    let body = requests[0].json();
    assert_eq!(body["namespace"], "tenant:acme");
    assert_eq!(
        body["key"],
        json!({"schema": "prompt:v1", "components": {"b": 2, "a": 1}})
    );
    assert_eq!(body["allow_stale"], true);
    assert!(body.get("schema").is_none());
    assert!(body.get("components").is_none());
    // Canonical key components are preserved, not reordered.
    assert_eq!(body["key"]["components"], json!({"b": 2, "a": 1}));

    let body = requests[1].json();
    assert_eq!(body["key"], json!({"key": "missing"}));
    assert_eq!(body["allow_stale"], false);

    let parsed_first: GetRequestWire = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(parsed_first, request);
    let parsed_second: GetRequestWire = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(
        parsed_second,
        GetRequestWire::new("tenant:acme", KeySpec::raw("missing"))
    );
}

#[test]
fn get_rejects_inconsistent_responses() {
    let mock = spawn_mock(vec![
        RawReply::json(200, json!({"state": "fresh"})),
        RawReply::json(200, json!({"state": "miss", "entry": entry_json(b"x", 10)})),
        RawReply::json(200, json!({"state": "stale"})),
    ]);
    let client = client_for(&mock, TOKEN);
    let request = GetRequestWire::new("ns", KeySpec::raw("k"));
    for _ in 0..3 {
        let error = client.get(&request).unwrap_err();
        assert_eq!(error.code, "invalid_response");
        assert_eq!(error.status, None);
    }
    assert_eq!(mock.finish().len(), 3);
}

#[test]
fn health_is_unauthenticated_and_other_calls_carry_auth() {
    let mock = spawn_mock(vec![
        RawReply::json(200, health_json()),
        RawReply::json(
            200,
            json!({
                "core": {"gets": 3},
                "disk": {"engine": "sqlite", "sqlite_version": "3.55.0", "entries": 1},
                "server": {"leases_acquired": 1, "lease_waits": 2, "lease_releases": 1, "unauthorized": 0, "requests": 5}
            }),
        ),
        RawReply::json(200, json!({"erased_entries": 2})),
        RawReply::json(200, json!({"ok": true})),
    ]);
    let client = client_for(&mock, TOKEN);

    let health = client.health().unwrap();
    assert_eq!(health.status, "ok");
    assert_eq!(health.name, "agentcache");
    assert_eq!(health.version, "0.1.0");
    assert_eq!(health.protocol, 1);

    let stats = client.stats().unwrap();
    assert_eq!(stats.core.gets, 3);
    assert_eq!(stats.disk.engine, "sqlite");
    assert_eq!(stats.server.leases_acquired, 1);
    assert_eq!(stats.server.lease_waits, 2);
    assert_eq!(stats.server.lease_releases, 1);
    assert_eq!(stats.server.requests, 5);

    assert_eq!(client.prune().unwrap().erased_entries, 2);
    assert!(client.shutdown().unwrap().ok);

    let requests = mock.finish();
    assert_eq!(requests.len(), 4);

    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/health");
    assert_eq!(requests[0].header("authorization"), None);
    assert!(requests[0].body.is_empty());
    assert!(requests[0].raw_head.starts_with("GET /health HTTP/1.1\r\n"));

    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].path, "/v1/stats");
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer secret-token-123")
    );
    assert!(requests[1].body.is_empty());

    for (request, path) in [
        (&requests[2], "/v1/prune"),
        (&requests[3], "/v1/admin/shutdown"),
    ] {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, path);
        assert_eq!(
            request.header("authorization"),
            Some("Bearer secret-token-123")
        );
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(request.body, b"{}");
        assert_eq!(request.header("content-length"), Some("2"));
    }
}

#[test]
fn empty_token_allows_health_but_rejects_authenticated_calls() {
    let mock = spawn_mock(vec![RawReply::json(200, health_json())]);
    let client = client_for(&mock, "");
    assert_eq!(client.health().unwrap().status, "ok");
    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(error.message.contains("token"));
    assert_eq!(mock.finish().len(), 1);
}

#[test]
fn delete_invalidate_erase_and_lease_endpoints() {
    let generations = json!({
        "namespace_generation": 3,
        "tag_generations": {"t": 2},
        "subject_generations": {"user:1": 1}
    });
    let mock = spawn_mock(vec![
        RawReply::json(200, json!({"deleted": true})),
        RawReply::json(200, json!({"generations": {"t": 2}})),
        RawReply::json(200, json!({"erased_entries": 2})),
        RawReply::json(200, json!({"erased_entries": 1})),
        RawReply::json(
            200,
            json!({
                "status": "acquired",
                "lease_id": "lease-1",
                "expires_at_ms": 123456,
                "generations": generations
            }),
        ),
        RawReply::json(200, json!({"released": true})),
    ]);
    let client = client_for(&mock, TOKEN);

    let deleted = client
        .delete(&DeleteRequestWire::new("ns", KeySpec::raw("k")).with_expected_version("v1"))
        .unwrap();
    assert!(deleted.deleted);

    let invalidated = client
        .invalidate(&InvalidateRequestWire::new(
            "ns",
            vec!["a".to_string(), "b".to_string()],
        ))
        .unwrap();
    assert_eq!(invalidated.generations.get("t"), Some(&2));

    let erased_all = client.erase(&EraseRequestWire::all("ns")).unwrap();
    assert_eq!(erased_all.erased_entries, 2);
    let erased_subjects = client
        .erase(&EraseRequestWire::subjects(
            "ns",
            vec!["user:1".to_string()],
        ))
        .unwrap();
    assert_eq!(erased_subjects.erased_entries, 1);

    let acquired = client
        .lease_acquire(
            &LeaseAcquireRequest::new("ns", KeySpec::raw("k"))
                .with_allow_stale(false)
                .with_lease_ms(5000),
        )
        .unwrap();
    assert_eq!(acquired.status, LeaseStatus::Acquired);
    assert_eq!(acquired.lease_id.as_deref(), Some("lease-1"));
    assert_eq!(acquired.expires_at_ms, Some(123456));
    let snapshot = acquired.generations.as_ref().unwrap();
    assert_eq!(snapshot.namespace_generation, 3);
    assert_eq!(snapshot.tag_generations.get("t"), Some(&2));
    assert_eq!(snapshot.subject_generations.get("user:1"), Some(&1));

    let released = client
        .lease_release(&LeaseReleaseRequest::new("lease-1"))
        .unwrap();
    assert!(released.released);

    // Client-side validation fails before any network request.
    let invalid_erase = client
        .erase(&EraseRequestWire {
            namespace: "ns".to_string(),
            all: None,
            subjects: None,
        })
        .unwrap_err();
    assert_eq!(invalid_erase.code, "invalid_input");
    let invalid_erase_both = client
        .erase(&EraseRequestWire {
            namespace: "ns".to_string(),
            all: Some(true),
            subjects: Some(vec!["user:1".to_string()]),
        })
        .unwrap_err();
    assert_eq!(invalid_erase_both.code, "invalid_input");
    let invalid_lease_ms = client
        .lease_acquire(&LeaseAcquireRequest::new("ns", KeySpec::raw("k")).with_lease_ms(300_001))
        .unwrap_err();
    assert_eq!(invalid_lease_ms.code, "invalid_input");
    let zero_lease_ms = client
        .lease_acquire(&LeaseAcquireRequest::new("ns", KeySpec::raw("k")).with_lease_ms(0))
        .unwrap_err();
    assert_eq!(zero_lease_ms.code, "invalid_input");
    let empty_release = client
        .lease_release(&LeaseReleaseRequest::new(""))
        .unwrap_err();
    assert_eq!(empty_release.code, "invalid_input");

    let requests = mock.finish();
    assert_eq!(requests.len(), 6);
    let paths: Vec<&str> = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(
        paths,
        vec![
            "/v1/delete",
            "/v1/invalidate",
            "/v1/erase",
            "/v1/erase",
            "/v1/lease/acquire",
            "/v1/lease/release"
        ]
    );

    assert_eq!(
        requests[0].json(),
        json!({"namespace": "ns", "key": {"key": "k"}, "expected_version": "v1"})
    );
    assert_eq!(
        requests[1].json(),
        json!({"namespace": "ns", "tags": ["a", "b"]})
    );
    assert_eq!(requests[2].json(), json!({"namespace": "ns", "all": true}));
    assert_eq!(
        requests[3].json(),
        json!({"namespace": "ns", "subjects": ["user:1"]})
    );
    assert_eq!(
        requests[4].json(),
        json!({
            "namespace": "ns",
            "key": {"key": "k"},
            "allow_stale": false,
            "lease_ms": 5000
        })
    );
    assert_eq!(requests[5].json(), json!({"lease_id": "lease-1"}));
    for request in &requests {
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.header("authorization"),
            Some("Bearer secret-token-123")
        );
        assert_eq!(request.header("content-type"), Some("application/json"));
    }

    // Every serialized body deserializes with the protocol DTOs.
    let delete: DeleteRequestWire = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(delete.expected_version.as_deref(), Some("v1"));
    let invalidate: InvalidateRequestWire = serde_json::from_slice(&requests[1].body).unwrap();
    assert_eq!(invalidate.tags, vec!["a", "b"]);
    let erase_all: EraseRequestWire = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(
        erase_all.selector().unwrap(),
        agentcache_client::agentcache_protocol::EraseSelection::All
    );
    let erase_subjects: EraseRequestWire = serde_json::from_slice(&requests[3].body).unwrap();
    assert_eq!(
        erase_subjects.subjects.as_deref(),
        Some(&["user:1".to_string()][..])
    );
    let acquire: LeaseAcquireRequest = serde_json::from_slice(&requests[4].body).unwrap();
    assert_eq!(acquire.resolved_lease_ms().unwrap(), 5000);
    assert_eq!(acquire.allow_stale, Some(false));
    let release: LeaseReleaseRequest = serde_json::from_slice(&requests[5].body).unwrap();
    assert_eq!(release.lease_id, "lease-1");
}

#[test]
fn lease_acquire_hit_wait_and_shape_validation() {
    let mock = spawn_mock(vec![
        RawReply::json(
            200,
            json!({"status": "hit", "state": "stale", "entry": entry_json(b"cached", 10)}),
        ),
        RawReply::json(
            200,
            json!({"status": "wait", "retry_after_ms": 40, "expires_at_ms": 9000}),
        ),
        RawReply::json(
            200,
            json!({"status": "acquired", "lease_id": "lease-x", "expires_at_ms": 9000}),
        ),
        RawReply::json(
            200,
            json!({"status": "hit", "state": "miss", "entry": entry_json(b"x", 10)}),
        ),
        RawReply::json(200, json!({"status": "wait", "expires_at_ms": 9000})),
    ]);
    let client = client_for(&mock, TOKEN);
    let request = LeaseAcquireRequest::new("ns", KeySpec::raw("k"));

    let hit = client.lease_acquire(&request).unwrap();
    assert_eq!(hit.status, LeaseStatus::Hit);
    assert_eq!(hit.state, Some(GetState::Stale));
    assert_eq!(
        hit.entry.as_ref().unwrap().decode_value().unwrap(),
        b"cached"
    );
    assert!(hit.lease_id.is_none());

    let wait = client.lease_acquire(&request).unwrap();
    assert_eq!(wait.status, LeaseStatus::Wait);
    assert_eq!(wait.retry_after_ms, Some(40));
    assert_eq!(wait.expires_at_ms, Some(9000));
    assert!(wait.lease_id.is_none());

    // Acquired response missing the generations snapshot is invalid.
    let missing_generations = client.lease_acquire(&request).unwrap_err();
    assert_eq!(missing_generations.code, "invalid_response");
    // Hit with miss state is invalid.
    let bad_hit = client.lease_acquire(&request).unwrap_err();
    assert_eq!(bad_hit.code, "invalid_response");
    // Wait without retry_after_ms is invalid.
    let bad_wait = client.lease_acquire(&request).unwrap_err();
    assert_eq!(bad_wait.code, "invalid_response");

    let requests = mock.finish();
    assert_eq!(requests.len(), 5);
    assert!(requests
        .iter()
        .all(|request| request.path == "/v1/lease/acquire"));
    // Minimal request omits optional fields.
    assert_eq!(
        requests[0].json(),
        json!({"namespace": "ns", "key": {"key": "k"}})
    );
}

// ---------------------------------------------------------------------------
// Error handling
// ---------------------------------------------------------------------------

#[test]
fn server_error_envelopes_are_passed_through() {
    let cases = [
        (400, "invalid_input"),
        (401, "unauthorized"),
        (403, "forbidden"),
        (404, "not_found"),
        (409, "lease_invalid"),
        (413, "too_large"),
        (422, "policy_violation"),
        (429, "rate_limited"),
        (500, "storage_error"),
        (507, "quota_exceeded"),
        (500, "internal"),
    ];
    let replies = cases
        .iter()
        .map(|(status, code)| error_reply(*status, code, &format!("message for {code}")))
        .collect();
    let mock = spawn_mock(replies);
    let client = client_for(&mock, TOKEN);

    for (status, code) in cases {
        let error = client.stats().unwrap_err();
        assert_eq!(error.code, code, "status {status}");
        assert_eq!(error.status, Some(status), "code {code}");
        assert_eq!(error.message, format!("message for {code}"));
        let display = error.to_string();
        assert!(display.contains(code));
        assert!(display.contains(&format!("HTTP {status}")));
        assert!(!display.contains(TOKEN));
    }
    assert_eq!(mock.finish().len(), cases.len());
}

#[test]
fn non_envelope_and_malformed_error_responses_map_to_fallback_codes() {
    let mock = spawn_mock(vec![
        RawReply::raw(502, "<html>bad gateway</html>"),
        RawReply::raw(401, "no envelope here"),
        RawReply::json(400, json!({"error": {"code": "", "message": "empty code"}})),
        RawReply::json(
            400,
            json!({"error": {"code": "custom_code", "message": "custom"}}),
        ),
        RawReply::raw(200, "{not json"),
        RawReply::raw(200, "\"not an object\""),
    ]);
    let client = client_for(&mock, TOKEN);

    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "internal");
    assert_eq!(error.status, Some(502));
    assert!(error.message.contains("not an AgentCache error envelope"));
    assert!(!error.message.contains("bad gateway"));

    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "unauthorized");
    assert_eq!(error.status, Some(401));

    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert_eq!(error.status, Some(400));

    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "custom_code");
    assert_eq!(error.message, "custom");
    assert_eq!(error.status, Some(400));

    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "invalid_response");
    assert_eq!(error.status, None);
    assert!(error.message.contains("invalid JSON response"));

    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "invalid_response");

    assert_eq!(mock.finish().len(), 6);
}

// ---------------------------------------------------------------------------
// Redaction, URL validation, HTTP parsing, timeouts
// ---------------------------------------------------------------------------

#[test]
fn token_is_redacted_in_debug_and_errors() {
    let secret = "super-secret-token-value";
    let config = ClientConfig::new("http://127.0.0.1:1234", secret);
    let config_debug = format!("{config:?}");
    assert!(!config_debug.contains(secret));
    assert!(config_debug.contains("<redacted>"));
    assert!(config_debug.contains("http://127.0.0.1:1234"));

    let client = CacheClient::new(config).unwrap();
    let client_debug = format!("{client:?}");
    assert!(!client_debug.contains(secret));
    assert!(client_debug.contains("<redacted>"));
    assert_eq!(client.base_url(), "http://127.0.0.1:1234");
    assert_eq!(client.timeout(), Duration::from_secs(30));

    // URL validation errors do not contain the token.
    let error = CacheClient::new(ClientConfig::new("http://example.com:8080", secret)).unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(!error.to_string().contains(secret));
    assert!(!format!("{error:?}").contains(secret));

    // Token with line breaks is rejected without echoing the token.
    let error =
        CacheClient::new(ClientConfig::new("http://127.0.0.1:1234", "bad\ntoken")).unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(!error.to_string().contains("bad\ntoken"));

    // Server errors and connection errors do not contain the token, even when
    // the server echoes it in the error message.
    let mock = spawn_mock(vec![
        error_reply(401, "unauthorized", "invalid token"),
        error_reply(401, "unauthorized", &format!("server echoed {secret}")),
    ]);
    let client = client_for(&mock, secret);
    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "unauthorized");
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(secret), "leaked token in {text}");
    }
    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "unauthorized");
    assert_eq!(error.message, "server echoed <redacted>");
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(secret), "leaked token in {text}");
    }
    mock.finish();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = CacheClient::new(
        ClientConfig::new(format!("http://127.0.0.1:{port}"), secret)
            .with_timeout(Duration::from_millis(500)),
    )
    .unwrap();
    let error = client.health().unwrap_err();
    assert_eq!(error.code, "connection_error");
    for text in [error.to_string(), format!("{error:?}")] {
        assert!(!text.contains(secret), "leaked token in {text}");
    }
}

#[test]
fn url_validation_accepts_only_loopback_http() {
    let valid = [
        "http://127.0.0.1:8080",
        "http://localhost:8080",
        "http://[::1]:8080",
        "HTTP://LOCALHOST:8080",
        "http://127.0.0.1",
        "http://localhost",
        "http://[::1]",
        "http://127.0.0.1:8080/",
        "http://[0:0:0:0:0:0:0:1]:9000",
    ];
    for url in valid {
        let config = ClientConfig::new(url, "token");
        config
            .validate()
            .unwrap_or_else(|error| panic!("{url} should be valid: {error}"));
        let client = CacheClient::new(config).unwrap();
        assert_eq!(client.base_url(), url);
    }

    let invalid = [
        "",
        "127.0.0.1:8080",
        "ftp://127.0.0.1:8080",
        "https://127.0.0.1:8080",
        "http://example.com:80",
        "http://192.168.1.1:80",
        "http://127.0.0.2:80",
        "http://0.0.0.0:80",
        "http://[::]:80",
        "http://[2001:db8::1]:80",
        "http://user:pass@127.0.0.1:80",
        "http://127.0.0.1:80/path",
        "http://127.0.0.1:80?x=1",
        "http://127.0.0.1:80#frag",
        "http://127.0.0.1:",
        "http://127.0.0.1:0",
        "http://127.0.0.1:65536",
        "http://127.0.0.1:abc",
        "http://:8080",
        "http://[::1:8080",
        "http://::1:8080",
        "http://127.0.0.1:8080//",
        "http://localhost.evil.example:8080",
    ];
    for url in invalid {
        let error = CacheClient::new(ClientConfig::new(url, "token")).unwrap_err();
        assert_eq!(error.code, "invalid_input", "url should be rejected: {url}");
        assert_eq!(error.status, None);
        assert!(
            error.message.contains("base_url"),
            "message for {url}: {}",
            error.message
        );
    }

    let zero = CacheClient::new(
        ClientConfig::new("http://127.0.0.1:1", "token").with_timeout(Duration::ZERO),
    )
    .unwrap_err();
    assert_eq!(zero.code, "invalid_input");
    assert!(zero.message.contains("timeout"));

    let custom =
        ClientConfig::new("http://127.0.0.1:1", "token").with_timeout(Duration::from_millis(123));
    assert_eq!(custom.timeout, Duration::from_millis(123));
    assert!(custom.validate().is_ok());
}

#[test]
fn response_parsing_honors_content_length_close_and_chunked() {
    // 1. Content-Length response while the server keeps the connection open.
    let (release_tx, release_rx) = mpsc::channel();
    let held = RawReply::json(200, health_json()).hold(release_rx);
    let mock = spawn_mock(vec![held]);
    let client = CacheClient::new(
        ClientConfig::new(mock.url.clone(), TOKEN).with_timeout(Duration::from_millis(250)),
    )
    .unwrap();
    // If the client waited for connection close, this would time out.
    let health = client.health().unwrap();
    assert_eq!(health.status, "ok");
    release_tx.send(()).unwrap();
    assert_eq!(mock.finish().len(), 1);

    // 2. Response split across multiple TCP writes.
    let mock = spawn_mock(vec![RawReply::json(200, health_json()).split()]);
    let client = CacheClient::new(
        ClientConfig::new(mock.url.clone(), TOKEN).with_timeout(Duration::from_secs(2)),
    )
    .unwrap();
    assert_eq!(client.health().unwrap().status, "ok");
    assert_eq!(mock.finish().len(), 1);

    // 3. HTTP/1.0 style response delimited by connection close.
    let body = serde_json::to_vec(&health_json()).unwrap();
    let mut raw = b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n".to_vec();
    raw.extend_from_slice(&body);
    let mock = spawn_mock(vec![RawReply::raw_bytes(raw).split()]);
    let client = client_for(&mock, TOKEN);
    assert_eq!(client.health().unwrap().status, "ok");
    assert_eq!(mock.finish().len(), 1);

    // 4. Chunked response, with lowercase headers and the chunks split across writes.
    let json_body = serde_json::to_vec(&health_json()).unwrap();
    let middle = json_body.len() / 2;
    let mut chunked = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n".to_vec();
    for part in [&json_body[..middle], &json_body[middle..]] {
        chunked.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        chunked.extend_from_slice(part);
        chunked.extend_from_slice(b"\r\n");
    }
    chunked.extend_from_slice(b"0\r\n\r\n");
    let mock = spawn_mock(vec![RawReply::raw_bytes(chunked).split()]);
    let client = client_for(&mock, TOKEN);
    assert_eq!(client.health().unwrap().status, "ok");
    assert_eq!(mock.finish().len(), 1);

    // 5. Any 2xx status is accepted.
    let mock = spawn_mock(vec![RawReply::json(201, health_json())]);
    let client = client_for(&mock, TOKEN);
    assert_eq!(client.health().unwrap().status, "ok");
    assert_eq!(mock.finish().len(), 1);
}

#[test]
fn malformed_or_truncated_responses_are_invalid_response() {
    let body = serde_json::to_vec(&health_json()).unwrap();
    let half = &body[..body.len() / 2];

    let mut truncated = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    truncated.extend_from_slice(half);

    let mut truncated_chunked =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    truncated_chunked.extend_from_slice(format!("{:x}\r\n", body.len()).as_bytes());
    truncated_chunked.extend_from_slice(half);

    let malformed_chunked =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nzz\r\nabc\r\n0\r\n\r\n"
            .to_vec();

    let conflicting_lengths = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n{}",
        String::from_utf8_lossy(&body)
    )
    .into_bytes();

    let mock = spawn_mock(vec![
        RawReply::raw_bytes(truncated),
        RawReply::raw_bytes(truncated_chunked),
        RawReply::raw_bytes(malformed_chunked),
        RawReply::raw_bytes(b"GARBAGE\r\n\r\n".to_vec()),
        RawReply::raw_bytes(b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n".to_vec()),
        RawReply::raw(204, ""),
        RawReply::raw_bytes(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n".to_vec()),
        RawReply::raw_bytes(conflicting_lengths),
    ]);
    let client = client_for(&mock, TOKEN);
    for _ in 0..8 {
        let error = client.health().unwrap_err();
        assert_eq!(error.code, "invalid_response", "{error:?}");
        assert_eq!(error.status, None, "{error:?}");
    }
    let requests = mock.finish();
    assert_eq!(requests.len(), 8);

    // 204 with no body is not valid JSON for a health response.
    let _ = body;
}

#[test]
fn timeouts_and_connection_failures_use_connection_error() {
    // Read timeout while the server delays its response.
    let mock = spawn_mock(vec![
        RawReply::json(200, health_json()).delay(Duration::from_millis(600))
    ]);
    let client = CacheClient::new(
        ClientConfig::new(mock.url.clone(), TOKEN).with_timeout(Duration::from_millis(100)),
    )
    .unwrap();
    let started = Instant::now();
    let error = client.health().unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.code, "connection_error");
    assert_eq!(error.status, None);
    assert!(error.message.contains("timed out"), "{}", error.message);
    assert!(error.message.contains("100 ms"), "{}", error.message);
    assert!(!error.message.contains(TOKEN));
    assert!(
        elapsed >= Duration::from_millis(80),
        "returned too fast: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(550),
        "did not honor timeout: {elapsed:?}"
    );
    let requests = mock.finish();
    assert_eq!(requests.len(), 1);

    // Server closes without sending any bytes.
    let mock = spawn_mock(vec![RawReply::close_without_sending()]);
    let client = client_for(&mock, TOKEN);
    let error = client.health().unwrap_err();
    assert_eq!(error.code, "connection_error");
    assert!(
        error.message.contains("closed the connection"),
        "{}",
        error.message
    );
    assert_eq!(mock.finish().len(), 1);

    // Closed loopback port. Windows can report a connect timeout instead of
    // an immediate refusal, so accept either connection failure wording.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let url = format!("http://127.0.0.1:{port}");
    let client = CacheClient::new(
        ClientConfig::new(url.clone(), TOKEN).with_timeout(Duration::from_millis(300)),
    )
    .unwrap();
    let error = client.stats().unwrap_err();
    assert_eq!(error.code, "connection_error");
    assert_eq!(error.status, None);
    assert!(
        error.message.contains("cannot connect") || error.message.contains("timed out"),
        "{}",
        error.message
    );
    assert!(error.message.contains(&url), "{}", error.message);
    assert!(!error.message.contains(TOKEN));
}

#[test]
fn localhost_url_connects_to_ipv4_loopback() {
    let mock = spawn_mock(vec![RawReply::json(200, health_json())]);
    let expected_host = format!("localhost:{}", mock.port);
    let client = CacheClient::new(
        ClientConfig::new(format!("http://localhost:{}", mock.port), TOKEN)
            .with_timeout(Duration::from_secs(2)),
    )
    .unwrap();
    assert_eq!(client.health().unwrap().status, "ok");
    let requests = mock.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("host"), Some(expected_host.as_str()));
    assert_eq!(requests[0].header("authorization"), None);
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new(names: &[&'static str]) -> Self {
        Self {
            saved: names
                .iter()
                .map(|name| (*name, env::var_os(name)))
                .collect(),
        }
    }

    fn set(&self, name: &str, value: Option<&str>) {
        match value {
            Some(value) => env::set_var(name, value),
            None => env::remove_var(name),
        }
    }

    fn clear(&self, name: &str) {
        env::remove_var(name);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(value) => env::set_var(name, value),
                None => env::remove_var(name),
            }
        }
    }
}

struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let path = env::temp_dir().join(format!(
            "agentcache-client-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_discovery(home: &Path, url: &str, token: Option<&str>) {
    let port: u16 = url.rsplit(':').next().unwrap().parse().unwrap();
    let info = DaemonInfo::new(
        url,
        port,
        std::process::id(),
        token.map(str::to_string),
        1_700_000_000_000,
        home.join("cache").to_string_lossy(),
    );
    write_daemon_info_atomic(home, &info).unwrap();
}

/// Makes one `stats` call and returns the token seen in the Authorization header.
fn stats_authorization(client: &CacheClient, mock: MockServer) -> String {
    let stats = client.stats().unwrap();
    assert_eq!(stats.disk.engine, "sqlite");
    let requests = mock.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/stats");
    let header = requests[0].header("authorization").unwrap().to_string();
    header
        .strip_prefix("Bearer ")
        .expect("bearer prefix")
        .to_string()
}

#[test]
fn discovery_precedence_and_errors() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let env_guard = EnvGuard::new(&["AGENTCACHE_HOME", "AGENTCACHE_URL", "AGENTCACHE_TOKEN"]);
    env_guard.clear("AGENTCACHE_HOME");
    env_guard.clear("AGENTCACHE_URL");
    env_guard.clear("AGENTCACHE_TOKEN");

    let home_a = TempHome::new("a");
    let home_b = TempHome::new("b");

    // (a) Explicit home discovery: URL and token come from daemon.json.
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    write_discovery(home_a.path(), &mock.url, Some("token-a"));
    let client = CacheClient::discover(Some(home_a.path()), None, None).unwrap();
    assert_eq!(client.base_url(), mock.url);
    assert_eq!(client.timeout(), Duration::from_secs(30));
    assert_eq!(stats_authorization(&client, mock), "token-a");

    // (b) AGENTCACHE_HOME selects the discovery directory when home is None.
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    write_discovery(home_a.path(), &mock.url, Some("token-a"));
    env_guard.set("AGENTCACHE_HOME", Some(home_a.path().to_str().unwrap()));
    let client = CacheClient::discover(None, None, None).unwrap();
    assert_eq!(stats_authorization(&client, mock), "token-a");

    // (c) An explicit home argument overrides AGENTCACHE_HOME.
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    write_discovery(home_b.path(), &mock.url, Some("token-b"));
    let client = CacheClient::discover(Some(home_b.path()), None, None).unwrap();
    assert_eq!(stats_authorization(&client, mock), "token-b");

    // (d) AGENTCACHE_URL and AGENTCACHE_TOKEN override daemon.json.
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    env_guard.set("AGENTCACHE_URL", Some(mock.url.as_str()));
    env_guard.set("AGENTCACHE_TOKEN", Some("env-token"));
    let client = CacheClient::discover(Some(home_b.path()), None, None).unwrap();
    assert_eq!(client.base_url(), mock.url);
    assert_eq!(stats_authorization(&client, mock), "env-token");

    // (e) Explicit arguments override environment variables and daemon.json.
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    let client = CacheClient::discover(
        Some(home_b.path()),
        Some(mock.url.as_str()),
        Some("explicit-token"),
    )
    .unwrap();
    assert_eq!(client.base_url(), mock.url);
    assert_eq!(stats_authorization(&client, mock), "explicit-token");

    // (f) Explicit base_url with missing token uses AGENTCACHE_TOKEN, then only a
    // matching daemon.json token (trailing slash ignored).
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    let client = CacheClient::discover(Some(home_a.path()), Some(mock.url.as_str()), None).unwrap();
    assert_eq!(stats_authorization(&client, mock), "env-token");

    env_guard.clear("AGENTCACHE_TOKEN");
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    write_discovery(home_a.path(), &mock.url, Some("token-a"));
    let client = CacheClient::discover(Some(home_a.path()), Some(mock.url.as_str()), None).unwrap();
    assert_eq!(stats_authorization(&client, mock), "token-a");

    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    write_discovery(home_a.path(), &mock.url, Some("token-a"));
    let trailing_slash_url = format!("{}/", mock.url);
    let client =
        CacheClient::discover(Some(home_a.path()), Some(&trailing_slash_url), None).unwrap();
    assert_eq!(client.base_url(), trailing_slash_url);
    assert_eq!(stats_authorization(&client, mock), "token-a");

    // AGENTCACHE_URL also borrows daemon.json's token when URLs match.
    let mock_a = spawn_mock(vec![RawReply::json(200, stats_json())]);
    write_discovery(home_a.path(), &mock_a.url, Some("token-a"));
    env_guard.set("AGENTCACHE_URL", Some(&format!("{}/", mock_a.url)));
    let client = CacheClient::discover(Some(home_a.path()), None, None).unwrap();
    assert_eq!(stats_authorization(&client, mock_a), "token-a");
    env_guard.clear("AGENTCACHE_URL");

    // Anti-exfiltration: explicit or AGENTCACHE_URL base_url that does not match
    // daemon.json's URL never borrows daemon.json's token and sends nothing.
    let capture = TcpListener::bind("127.0.0.1:0").unwrap();
    capture.set_nonblocking(true).unwrap();
    let other_url = format!("http://127.0.0.1:{}", capture.local_addr().unwrap().port());
    let error = CacheClient::discover(Some(home_a.path()), Some(&other_url), None).unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert_eq!(error.status, None);
    assert!(
        error.message.contains("token is required"),
        "{}",
        error.message
    );
    assert_eq!(
        capture.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "client must fail before opening a TCP connection"
    );

    env_guard.set("AGENTCACHE_URL", Some(&other_url));
    let error = CacheClient::discover(Some(home_a.path()), None, None).unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(
        error.message.contains("token is required"),
        "{}",
        error.message
    );
    assert_eq!(
        capture.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    env_guard.clear("AGENTCACHE_URL");
    write_discovery(home_a.path(), "http://127.0.0.1:4321", Some("token-a"));

    // (g) Explicit URL and explicit token skip reading the discovery file entirely.
    let missing_home = home_a.path().join("does-not-exist");
    let mock = spawn_mock(vec![RawReply::json(200, stats_json())]);
    let client = CacheClient::discover(
        Some(&missing_home),
        Some(mock.url.as_str()),
        Some("token-explicit"),
    )
    .unwrap();
    assert_eq!(stats_authorization(&client, mock), "token-explicit");

    env_guard.clear("AGENTCACHE_URL");
    env_guard.clear("AGENTCACHE_TOKEN");
    env_guard.clear("AGENTCACHE_HOME");

    // Missing discovery file when the URL is needed -> connection_error.
    let empty_home = TempHome::new("empty");
    let error = CacheClient::discover(Some(empty_home.path()), None, None).unwrap_err();
    assert_eq!(error.code, "connection_error");
    assert_eq!(error.status, None);
    assert!(error.message.contains("daemon.json"), "{}", error.message);
    assert!(error.message.contains("not found"), "{}", error.message);

    // Explicit URL but no token anywhere -> invalid_input with a clear message.
    let error = CacheClient::discover(Some(empty_home.path()), Some("http://127.0.0.1:4321"), None)
        .unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(error.message.contains("token"), "{}", error.message);

    // Explicit URL with a token in daemon.json for a different URL -> invalid_input,
    // never borrowing that token.
    write_discovery(
        home_b.path(),
        "http://127.0.0.1:4323",
        Some("token-b-secret"),
    );
    let error = CacheClient::discover(Some(home_b.path()), Some("http://127.0.0.1:9999"), None)
        .unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(!error.to_string().contains("token-b-secret"));

    // Config-mode discovery file without token -> invalid_input unless a token is supplied.
    let config_home = TempHome::new("config");
    write_discovery(config_home.path(), "http://127.0.0.1:4322", None);
    let error = CacheClient::discover(Some(config_home.path()), None, None).unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(error.message.contains("token"), "{}", error.message);
    assert!(error.message.contains("daemon.json"), "{}", error.message);

    let client =
        CacheClient::discover(Some(config_home.path()), None, Some("config-token")).unwrap();
    assert_eq!(client.base_url(), "http://127.0.0.1:4322");
    let config_debug = format!("{client:?}");
    assert!(!config_debug.contains("config-token"));
    assert!(config_debug.contains("<redacted>"));

    // Corrupt discovery file -> invalid_response.
    let corrupt_home = TempHome::new("corrupt");
    fs::write(corrupt_home.path().join("daemon.json"), b"{not json").unwrap();
    let error = CacheClient::discover(Some(corrupt_home.path()), None, None).unwrap_err();
    assert_eq!(error.code, "invalid_response");
    assert!(error.message.contains("daemon.json"), "{}", error.message);

    // Empty url field -> invalid_response.
    let empty_url_home = TempHome::new("empty-url");
    let mut info = DaemonInfo::new("", 1, 1, Some("tok".to_string()), 1, "/tmp/cache");
    info.url.clear();
    write_daemon_info_atomic(empty_url_home.path(), &info).unwrap();
    let error = CacheClient::discover(Some(empty_url_home.path()), None, None).unwrap_err();
    assert_eq!(error.code, "invalid_response");
    assert!(error.message.contains("url"), "{}", error.message);

    // A discovery file with a non-loopback URL is rejected and does not leak the token.
    let remote_home = TempHome::new("remote");
    write_discovery(
        remote_home.path(),
        "http://203.0.113.5:8080",
        Some("remote-secret"),
    );
    let error = CacheClient::discover(Some(remote_home.path()), None, None).unwrap_err();
    assert_eq!(error.code, "invalid_input");
    assert!(!error.to_string().contains("remote-secret"));
}

fn stats_json() -> Value {
    json!({
        "core": {},
        "disk": {"engine": "sqlite", "sqlite_version": "3.55.0"},
        "server": {}
    })
}

// ---------------------------------------------------------------------------
// 1xx interim responses and keep-alive connection reuse
// ---------------------------------------------------------------------------

#[test]
fn interim_1xx_responses_are_skipped_until_final_response() {
    let body = serde_json::to_vec(&json!({"state": "miss"})).unwrap();
    let final_head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );

    // 1. Single 100 Continue followed immediately by the final 200 response.
    let mut bytes = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
    bytes.extend_from_slice(final_head.as_bytes());
    bytes.extend_from_slice(&body);
    let mock = spawn_mock(vec![RawReply::raw_bytes(bytes)]);
    let client = client_for(&mock, TOKEN);
    let got = client
        .get(&GetRequestWire::new("ns", KeySpec::raw("k")))
        .unwrap();
    assert_eq!(got.state, GetState::Miss);
    assert_eq!(mock.finish().len(), 1);

    // 2. Multiple interim blocks split across writes before the final response.
    let mut bytes =
        b"HTTP/1.1 103 Early Hints\r\nLink: </style.css>\r\n\r\nHTTP/1.1 100 Continue\r\n\r\n"
            .to_vec();
    bytes.extend_from_slice(final_head.as_bytes());
    bytes.extend_from_slice(&body);
    let mock = spawn_mock(vec![RawReply::raw_bytes(bytes).split()]);
    let client = client_for(&mock, TOKEN);
    let got = client
        .get(&GetRequestWire::new("ns", KeySpec::raw("k")))
        .unwrap();
    assert_eq!(got.state, GetState::Miss);
    assert_eq!(mock.finish().len(), 1);

    // 3. 101 Switching Protocols is an upgrade and is rejected cleanly.
    let mock = spawn_mock(vec![RawReply::raw_bytes(
        b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
            .to_vec(),
    )]);
    let client = client_for(&mock, TOKEN);
    let error = client
        .get(&GetRequestWire::new("ns", KeySpec::raw("k")))
        .unwrap_err();
    assert_eq!(error.code, "invalid_response");
    assert_eq!(mock.finish().len(), 1);
}

fn parse_request_bytes(raw: &[u8]) -> CapturedRequest {
    let head_end = find_bytes(raw, b"\r\n\r\n").expect("complete request head");
    let head_text = String::from_utf8(raw[..head_end].to_vec()).expect("head is UTF-8");
    let mut lines = head_text.split("\r\n");
    let request_line = lines.next().expect("request line");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().expect("method").to_string();
    let path = parts.next().expect("path").to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').expect("header has colon");
        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }
    CapturedRequest {
        method,
        path,
        headers,
        body: raw[head_end + 4..].to_vec(),
        raw_head: head_text,
    }
}

#[derive(Default)]
struct KeepAliveOptions {
    close_conn_after: Option<usize>,
    close_on_requests: Vec<usize>,
    interim_before_request: Option<usize>,
}

struct KeepAliveMock {
    url: String,
    accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    requests: std::sync::Arc<Mutex<Vec<CapturedRequest>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl KeepAliveMock {
    fn accepted_count(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    fn finish(mut self) -> Vec<CapturedRequest> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            handle.join().expect("keep-alive mock accept thread");
        }
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

fn spawn_keep_alive_mock(options: KeepAliveOptions) -> KeepAliveMock {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind keep-alive listener");
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = Arc::new(AtomicUsize::new(0));
    let global_requests = Arc::new(AtomicUsize::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));

    let accept_handle = thread::spawn({
        let accepted = Arc::clone(&accepted);
        let global_requests = Arc::clone(&global_requests);
        let requests = Arc::clone(&requests);
        let stop = Arc::clone(&stop);
        move || {
            let mut workers = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        accepted.fetch_add(1, Ordering::SeqCst);
                        let stop = Arc::clone(&stop);
                        let requests = Arc::clone(&requests);
                        let global_requests = Arc::clone(&global_requests);
                        let close_conn_after = options.close_conn_after;
                        let close_on_requests = options.close_on_requests.clone();
                        let interim_before_request = options.interim_before_request;
                        workers.push(thread::spawn(move || {
                            let _ = stream
                                .set_read_timeout(Some(Duration::from_millis(25)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                            let body = serde_json::to_vec(&json!({"state": "miss"})).unwrap();
                            let mut pending: Vec<u8> = Vec::new();
                            let mut chunk = [0u8; 4096];
                            let mut on_conn = 0usize;
                            loop {
                                if stop.load(Ordering::SeqCst) {
                                    break;
                                }
                                // Try to extract one complete request from pending.
                                let extracted = loop {
                                    if let Some(head_end) = find_bytes(&pending, b"\r\n\r\n") {
                                        let head_text = String::from_utf8_lossy(&pending[..head_end]);
                                        let content_length = head_text
                                            .split("\r\n")
                                            .filter_map(|line| line.split_once(':'))
                                            .find(|(name, _)| {
                                                name.trim().eq_ignore_ascii_case("content-length")
                                            })
                                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                                            .unwrap_or(0);
                                        let total = head_end + 4 + content_length;
                                        if pending.len() >= total {
                                            let bytes: Vec<u8> =
                                                pending.drain(..total).collect();
                                            break Some(parse_request_bytes(&bytes));
                                        }
                                    }
                                    match stream.read(&mut chunk) {
                                        Ok(0) => break None,
                                        Ok(n) => pending.extend_from_slice(&chunk[..n]),
                                        Err(error)
                                            if error.kind() == ErrorKind::WouldBlock
                                                || error.kind() == ErrorKind::TimedOut
                                                || error.kind() == ErrorKind::Interrupted =>
                                        {
                                            break None;
                                        }
                                        Err(_) => return,
                                    }
                                };
                                let Some(request) = extracted else {
                                    continue;
                                };
                                on_conn += 1;
                                let global_index =
                                    global_requests.fetch_add(1, Ordering::SeqCst) + 1;
                                requests
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push(request);

                                let close_header = close_on_requests.contains(&global_index);
                                let close_conn = close_header
                                    || close_conn_after.is_some_and(|n| on_conn >= n);
                                let mut response = Vec::new();
                                if interim_before_request == Some(global_index) {
                                    response
                                        .extend_from_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
                                }
                                response.extend_from_slice(
                                    format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
                                        body.len()
                                    )
                                    .as_bytes(),
                                );
                                if close_header {
                                    response.extend_from_slice(b"Connection: close\r\n");
                                }
                                response.extend_from_slice(b"\r\n");
                                response.extend_from_slice(&body);
                                if stream.write_all(&response).is_err() || close_conn {
                                    break;
                                }
                            }
                            drop(stream);
                        }));
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(3));
                    }
                    Err(_) => break,
                }
            }
            for worker in workers {
                let _ = worker.join();
            }
        }
    });

    KeepAliveMock {
        url: format!("http://127.0.0.1:{port}"),
        accepted,
        requests,
        stop,
        handle: Some(accept_handle),
    }
}

fn keep_alive_client(mock: &KeepAliveMock) -> CacheClient {
    CacheClient::new(
        ClientConfig::new(mock.url.clone(), TOKEN).with_timeout(Duration::from_secs(2)),
    )
    .unwrap()
}

#[test]
fn keep_alive_reuses_one_connection_for_ten_sequential_requests() {
    let mock = spawn_keep_alive_mock(KeepAliveOptions::default());
    let client = keep_alive_client(&mock);
    for i in 0..10 {
        let got = client
            .get(&GetRequestWire::new("ns", KeySpec::raw(format!("k{i}"))))
            .unwrap();
        assert_eq!(got.state, GetState::Miss);
    }
    assert_eq!(
        mock.accepted_count(),
        1,
        "expected one reused TCP connection"
    );
    drop(client);
    let requests = mock.finish();
    assert_eq!(requests.len(), 10);
    for request in &requests {
        assert_eq!(request.header("connection"), Some("keep-alive"));
        assert_eq!(request.path, "/v1/get");
    }
}

#[test]
fn keep_alive_reconnects_once_after_server_closes_idle_connection() {
    // Server closes idle sockets after 3 requests per connection without
    // announcing Connection: close, like an idle-timeout reaper.
    let mock = spawn_keep_alive_mock(KeepAliveOptions {
        close_conn_after: Some(3),
        ..KeepAliveOptions::default()
    });
    let client = keep_alive_client(&mock);
    for i in 0..10 {
        let got = client
            .get(&GetRequestWire::new("ns", KeySpec::raw(format!("key-{i}"))))
            .unwrap();
        assert_eq!(got.state, GetState::Miss, "request {i}");
    }
    // Conns: [1..3], [4..6], [7..9], [10] -> 4 accepted sockets, each stale
    // socket retried once on a fresh one with zero duplicate server requests.
    assert_eq!(mock.accepted_count(), 4);
    drop(client);
    let requests = mock.finish();
    assert_eq!(
        requests.len(),
        10,
        "no request executed twice on the server"
    );
    for (i, request) in requests.iter().enumerate() {
        assert_eq!(request.json()["key"]["key"], format!("key-{i}"));
    }
}

#[test]
fn connection_close_response_drops_stream_and_1xx_keeps_it_reusable() {
    let mock = spawn_keep_alive_mock(KeepAliveOptions {
        close_on_requests: vec![1, 2],
        interim_before_request: Some(3),
        ..KeepAliveOptions::default()
    });
    let client = keep_alive_client(&mock);
    for i in 0..4 {
        let got = client
            .get(&GetRequestWire::new("ns", KeySpec::raw(format!("c{i}"))))
            .unwrap();
        assert_eq!(got.state, GetState::Miss);
    }
    // Req 1 closes conn 1, req 2 closes conn 2, reqs 3 (after 100 Continue) and
    // 4 share conn 3 -> exactly 3 TCP connections total.
    assert_eq!(mock.accepted_count(), 3);
    drop(client);
    assert_eq!(mock.finish().len(), 4);
}
