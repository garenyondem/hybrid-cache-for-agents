//! Regression tests for P2 daemon hardening: daemon-mode.json, graceful shutdown
//! bounds, early 401 body drain, per-endpoint body limits, pre-JCS size cap,
//! scope-before-JCS order, and late-owner lease semantics.

mod common;

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use agentcache_protocol::{
    GetRequestWire, KeySpec, LeaseAcquireRequest, LeaseReleaseRequest, LeaseStatus, Persistence,
    Provenance, Sensitivity, SetRequestWire,
};
use common::{
    assert_error_envelope, client_for, random_token, raw_post, unique_home, wait_for_daemon_info,
    TestDaemon,
};

fn assert_client_error(error: &agentcache_client::ClientError, status: u16, code: &str) {
    assert_eq!(error.status, Some(status), "error: {error:?}");
    assert_eq!(error.code, code, "error: {error:?}");
}

fn read_exact_response(stream: &mut TcpStream) -> (u16, serde_json::Value) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk).expect("read response headers");
        assert!(
            n > 0,
            "connection closed before response headers: {:?}",
            String::from_utf8_lossy(&buf)
        );
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec()).expect("response head UTF-8");
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .expect("numeric status code");
    let mut content_length = None;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
    }
    let mut body = buf[head_end + 4..].to_vec();
    if let Some(length) = content_length {
        while body.len() < length {
            let n = stream.read(&mut chunk).expect("read response body");
            assert!(n > 0, "connection closed before full response body");
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(length);
        let json = serde_json::from_slice(&body).expect("JSON response body");
        (status, json)
    } else {
        // Close-delimited fallback.
        let _ = stream.read_to_end(&mut body);
        let json = serde_json::from_slice(&body).expect("JSON response body");
        (status, json)
    }
}

fn read_mode_file(home: &Path) -> serde_json::Value {
    let bytes = fs::read(home.join("daemon-mode.json")).expect("daemon-mode.json exists");
    serde_json::from_slice(&bytes).expect("daemon-mode.json is valid JSON")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn daemon_mode_json_written_and_survives_shutdown_and_restart() {
    // Generated-token mode.
    let mut first = TestDaemon::start(None, None).await;
    let mode = read_mode_file(&first.home);
    assert_eq!(mode["version"], 1);
    assert!(mode["config_path"].is_null());
    assert_eq!(mode["encryption_enabled"], false);
    assert!(mode.get("token").is_none());
    let token = first.token.clone();
    let mode_text = fs::read_to_string(first.home.join("daemon-mode.json")).unwrap();
    assert!(
        !mode_text.contains(&token),
        "daemon-mode.json must not contain tokens"
    );

    first.stop_graceful().await.unwrap();
    assert!(!first.home.join("daemon.json").exists());
    assert_eq!(
        read_mode_file(&first.home),
        mode,
        "daemon-mode.json survives stop in generated mode"
    );
    let home_gen = first.into_home();
    let _ = fs::remove_dir_all(&home_gen);

    // Config mode with encryption, restarted with a different config file path.
    let home = unique_home("mode-cfg");
    fs::create_dir_all(&home).unwrap();
    let admin_tok = random_token();
    let key_hex = random_token();
    let config_body = serde_json::json!({
        "principals": [{"name": "admin", "token": admin_tok, "namespaces": ["*"], "admin": true}],
        "encryption": {"enabled": true, "active_key": "k1", "keys": {"k1": key_hex}}
    });
    let config1 = home.join("first-config.json");
    let config2 = home.join("second-config.json");
    fs::write(&config1, serde_json::to_vec_pretty(&config_body).unwrap()).unwrap();
    fs::write(&config2, serde_json::to_vec_pretty(&config_body).unwrap()).unwrap();

    let task = tokio::spawn(agentcache_daemon::serve(agentcache_daemon::ServeOptions {
        home: home.clone(),
        config_path: Some(config1.clone()),
        port_override: Some(0),
    }));
    let info = wait_for_daemon_info(&home).await;
    let mode1 = read_mode_file(&home);
    let expected1 = std::path::absolute(&config1)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(mode1["version"], 1);
    assert_eq!(mode1["config_path"].as_str().unwrap(), expected1);
    assert!(Path::new(mode1["config_path"].as_str().unwrap()).is_absolute());
    assert_eq!(mode1["encryption_enabled"], true);
    assert!(!fs::read_to_string(home.join("daemon-mode.json"))
        .unwrap()
        .contains(&admin_tok));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let home_mode = fs::metadata(&home).unwrap().permissions().mode() & 0o777;
        assert_eq!(home_mode, 0o700, "home directory must be 0700 on Unix");
        let mode_file_mode = fs::metadata(home.join("daemon-mode.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode_file_mode, 0o600,
            "daemon-mode.json must be 0600 on Unix"
        );
    }

    let client = client_for(&info.url, &admin_tok);
    assert!(client.shutdown().unwrap().ok);
    tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("first config daemon exits")
        .expect("task join")
        .expect("serve returns Ok");
    assert!(!home.join("daemon.json").exists());
    assert_eq!(read_mode_file(&home), mode1, "survives stop in config mode");

    // Restart with the second config path and verify daemon-mode.json updates.
    let task2 = tokio::spawn(agentcache_daemon::serve(agentcache_daemon::ServeOptions {
        home: home.clone(),
        config_path: Some(config2.clone()),
        port_override: Some(0),
    }));
    let info2 = wait_for_daemon_info(&home).await;
    let mode2 = read_mode_file(&home);
    let expected2 = std::path::absolute(&config2)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(mode2["config_path"].as_str().unwrap(), expected2);
    assert_eq!(mode2["encryption_enabled"], true);

    assert!(client_for(&info2.url, &admin_tok).shutdown().unwrap().ok);
    tokio::time::timeout(Duration::from_secs(10), task2)
        .await
        .expect("second config daemon exits")
        .expect("task join")
        .expect("serve returns Ok");
    assert!(!home.join("daemon.json").exists());
    assert_eq!(read_mode_file(&home), mode2, "updated mode survives stop");

    let _ = fs::remove_dir_all(&home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn graceful_shutdown_with_partial_requests_exits_and_releases_locks() {
    let home = unique_home("partial-shutdown");
    fs::create_dir_all(&home).unwrap();
    let task = tokio::spawn(agentcache_daemon::serve(agentcache_daemon::ServeOptions {
        home: home.clone(),
        config_path: None,
        port_override: Some(0),
    }));
    let info = wait_for_daemon_info(&home).await;
    let token = info.token.clone().expect("generated token");
    let socket_addr = std::net::SocketAddr::from(([127, 0, 0, 1], info.port));

    // Socket 1: partial request body (Content-Length 100000, few bytes sent).
    let mut partial_body = TcpStream::connect(socket_addr).unwrap();
    partial_body
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req1 = format!(
        "POST /v1/set HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 100000\r\n\r\n{{\"namespace\":\"ns\",\"key\":"
    );
    partial_body.write_all(req1.as_bytes()).unwrap();
    partial_body.flush().unwrap();

    // Socket 2: incomplete request headers (never terminated by CRLFCRLF).
    let mut partial_headers = TcpStream::connect(socket_addr).unwrap();
    let req2 = format!(
        "POST /v1/get HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Length: 50\r\n"
    );
    partial_headers.write_all(req2.as_bytes()).unwrap();
    partial_headers.flush().unwrap();

    tokio::time::sleep(Duration::from_millis(150)).await;

    let t0 = Instant::now();
    let shutdown_client = client_for(&info.url, &token);
    tokio::task::spawn_blocking(move || shutdown_client.shutdown())
        .await
        .expect("join shutdown client")
        .expect("admin shutdown accepted");

    let joined = tokio::time::timeout(Duration::from_secs(8), task)
        .await
        .expect("daemon serve task exits after bounded drain")
        .expect("daemon task does not panic");
    joined.expect("serve returns Ok on graceful shutdown");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(6800),
        "graceful shutdown took {elapsed:?}; expected bounded ~5s drain (<~6s)"
    );

    // Both slow client sockets were kept open on our side the whole time.
    assert!(!home.join("daemon.json").exists(), "daemon.json removed");
    assert!(
        home.join("daemon-mode.json").exists(),
        "daemon-mode.json kept after shutdown"
    );

    let home_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.join("daemon.lock"))
        .expect("open daemon.lock");
    home_lock.try_lock().expect("daemon.lock is released");
    drop(home_lock);

    let cache_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.join("cache").join("cache.lock"))
        .expect("open cache.lock");
    cache_lock.try_lock().expect("cache.lock is released");
    drop(cache_lock);

    drop(partial_body);
    drop(partial_headers);

    // A fresh daemon can immediately own and use the same home.
    let mut restarted = TestDaemon::start_in(home.clone(), None, None).await;
    assert_eq!(restarted.client().health().unwrap().status, "ok");
    restarted.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn early_401_drains_multi_mib_bodies_without_tcp_reset() {
    let mut daemon = TestDaemon::start(None, None).await;
    let value = vec![b'x'; 3 * 1024 * 1024]; // ~4 MiB after base64 expansion
    let wire = SetRequestWire::new("ns", KeySpec::raw("big"), &value, 60_000);
    let body = serde_json::to_vec(&wire).unwrap();

    for iteration in 0..5 {
        // Raw socket: single-threaded write of 4 MiB with bad token must not reset.
        let mut stream = TcpStream::connect(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            daemon.info.port,
        )))
        .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let head = format!(
            "POST /v1/set HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer wrong-token-{iteration}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .expect("write head (no RST)");
        stream.write_all(&body).expect("write 4 MiB body (no RST)");
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .expect("read 401 response without connection reset");
        let text = String::from_utf8_lossy(&response);
        assert!(
            text.starts_with("HTTP/1.1 401"),
            "expected HTTP 401, got: {:.200}",
            text
        );
        let status_pos = text.find("\r\n\r\n").unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&text[status_pos + 4..]).expect("401 JSON body");
        assert_eq!(json["error"]["code"], "unauthorized");
        drop(stream);

        // Typed client (keep-alive HTTP/1.1) with wrong token gets 401 envelope.
        let bad_client = daemon.client_with_token("wrong-token");
        let error = bad_client.set(&wire).unwrap_err();
        assert_client_error(&error, 401, "unauthorized");

        // Missing Authorization header also drains cleanly.
        let mut anon = TcpStream::connect(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            daemon.info.port,
        )))
        .unwrap();
        anon.set_write_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        anon.set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let anon_head = format!(
            "POST /v1/set HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        anon.write_all(anon_head.as_bytes()).unwrap();
        anon.write_all(&body).expect("anon write 4 MiB (no RST)");
        let (status, json) = read_exact_response(&mut anon);
        assert_eq!(status, 401);
        assert_eq!(json["error"]["code"], "unauthorized");
        let _ = anon.shutdown(Shutdown::Both);
    }

    assert_eq!(daemon.client().health().unwrap().status, "ok");
    assert!(
        daemon
            .client()
            .set(&SetRequestWire::new(
                "ns",
                KeySpec::raw("after"),
                b"ok",
                60_000
            ))
            .unwrap()
            .stored
    );
    daemon.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_endpoint_body_limits_pre_jcs_cap_and_scope_first_order() {
    let admin = random_token();
    let alice_token = random_token();
    let config = serde_json::json!({
        "principals": [
            {"name": "admin", "token": admin, "namespaces": ["*"], "admin": true},
            {"name": "alice", "token": alice_token, "namespaces": ["tenant:acme/*"], "admin": false}
        ]
    });
    let mut daemon = TestDaemon::start(Some(config), Some(admin.clone())).await;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], daemon.info.port));

    let padded = |json_body: &[u8], extra_spaces: usize| -> Vec<u8> {
        let mut out = json_body.to_vec();
        out.extend(std::iter::repeat_n(b' ', extra_spaces));
        out
    };
    const MIB: usize = 1024 * 1024;

    // Key-only endpoints: 1 MiB limit (so 200 KiB passes, >1 MiB fails with 413).
    let get_small = br#"{"namespace":"tenant:acme/x","key":{"key":"k"}}"#;
    let get_200k = padded(get_small, 200_000);
    assert!(get_200k.len() < MIB && get_200k.len() > 128 * 1024);
    let r = raw_post(addr, "/v1/get", Some(&alice_token), &get_200k);
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["state"], "miss");

    let get_over = padded(get_small, MIB);
    assert_error_envelope(
        &raw_post(addr, "/v1/get", Some(&alice_token), &get_over),
        413,
        "too_large",
    );
    assert_error_envelope(
        &raw_post(
            addr,
            "/v1/delete",
            Some(&alice_token),
            &padded(br#"{"namespace":"tenant:acme/x","key":{"key":"k"}}"#, MIB),
        ),
        413,
        "too_large",
    );
    assert_error_envelope(
        &raw_post(
            addr,
            "/v1/lease/acquire",
            Some(&alice_token),
            &padded(br#"{"namespace":"tenant:acme/x","key":{"key":"k"}}"#, MIB),
        ),
        413,
        "too_large",
    );

    // Small endpoints: 128 KiB limit.
    assert_error_envelope(
        &raw_post(
            addr,
            "/v1/invalidate",
            Some(&alice_token),
            &padded(br#"{"namespace":"tenant:acme/x","tags":["t"]}"#, 140_000),
        ),
        413,
        "too_large",
    );
    let inv_ok = raw_post(
        addr,
        "/v1/invalidate",
        Some(&alice_token),
        &padded(br#"{"namespace":"tenant:acme/x","tags":["t"]}"#, 10_000),
    );
    assert_eq!(inv_ok.status, 200);

    assert_error_envelope(
        &raw_post(
            addr,
            "/v1/erase",
            Some(&admin),
            &padded(br#"{"namespace":"tenant:acme/x","all":true}"#, 140_000),
        ),
        413,
        "too_large",
    );
    assert_error_envelope(
        &raw_post(
            addr,
            "/v1/lease/release",
            Some(&alice_token),
            &padded(br#"{"lease_id":"abc"}"#, 140_000),
        ),
        413,
        "too_large",
    );
    assert_error_envelope(
        &raw_post(addr, "/v1/prune", Some(&admin), &padded(b"{}", 140_000)),
        413,
        "too_large",
    );
    assert_eq!(
        raw_post(addr, "/v1/prune", Some(&admin), &padded(b"{}", 10_000)).status,
        200
    );

    // Pre-JCS 128 KiB compact cap and core 64 KiB JCS cap -> 413 too_large (not 400).
    for size in [70_000usize, 140_000usize] {
        let components = format!("{{\"blob\":\"{}\"}}", "x".repeat(size));
        let get_body = format!(
            "{{\"namespace\":\"tenant:acme/x\",\"key\":{{\"schema\":\"big\",\"components\":{components}}}}}"
        );
        assert_error_envelope(
            &raw_post(addr, "/v1/get", Some(&alice_token), get_body.as_bytes()),
            413,
            "too_large",
        );
        assert_error_envelope(
            &raw_post(
                addr,
                "/v1/lease/acquire",
                Some(&alice_token),
                get_body.as_bytes(),
            ),
            413,
            "too_large",
        );
        let set_body = format!(
            "{{\"namespace\":\"tenant:acme/x\",\"key\":{{\"schema\":\"big\",\"components\":{components}}},\"value\":\"eA==\",\"ttl_ms\":1000}}"
        );
        assert_error_envelope(
            &raw_post(addr, "/v1/set", Some(&alice_token), set_body.as_bytes()),
            413,
            "too_large",
        );
    }

    // Normal canonical, nested, and flattened key shapes still work.
    let canonical_set = br#"{"namespace":"tenant:acme/x","key":{"schema":"prompt:v1","components":{"q":"hi","n":1}},"value":"eA==","ttl_ms":60000}"#;
    assert_eq!(
        raw_post(addr, "/v1/set", Some(&alice_token), canonical_set).status,
        200
    );
    let reordered_get = br#"{"namespace":"tenant:acme/x","key":{"schema":"prompt:v1","components":{"n":1,"q":"hi"}}}"#;
    let got = raw_post(addr, "/v1/get", Some(&alice_token), reordered_get);
    assert_eq!(got.status, 200);
    assert_eq!(got.json()["state"], "fresh");
    let flat_get =
        br#"{"namespace":"tenant:acme/x","schema":"prompt:v1","components":{"n":1,"q":"hi"}}"#;
    assert_eq!(
        raw_post(addr, "/v1/get", Some(&alice_token), flat_get).json()["state"],
        "fresh"
    );

    // Scope check precedes key deserialization, pre-JCS cap, and JCS.
    // Out-of-scope get returns 200 miss even with invalid or oversized key specs.
    for bad_key_body in [
        r#"{"namespace":"tenant:bob/x","key":{}}"#,
        r#"{"namespace":"tenant:bob/x","key":{"key":"a","schema":"s","components":1}}"#,
        r#"{"namespace":"tenant:bob/x"}"#,
        &format!(
            r#"{{"namespace":"tenant:bob/x","key":{{"schema":"s","components":"{}"}}}}"#,
            "z".repeat(200_000)
        ),
    ] {
        let r = raw_post(addr, "/v1/get", Some(&alice_token), bad_key_body.as_bytes());
        assert_eq!(r.status, 200, "out-of-scope get returns 200: {}", r.body);
        assert_eq!(r.json(), serde_json::json!({"state": "miss"}));
    }

    // Out-of-scope writes/deletes/lease acquire return 403 without touching key/JCS.
    for path in ["/v1/set", "/v1/delete", "/v1/lease/acquire"] {
        for bad_key_body in [
            r#"{"namespace":"tenant:bob/x","key":{}}"#,
            &format!(
                r#"{{"namespace":"tenant:bob/x","key":{{"schema":"s","components":"{}"}},"value":"eA==","ttl_ms":1000}}"#,
                "z".repeat(200_000)
            ),
        ] {
            assert_error_envelope(
                &raw_post(addr, path, Some(&alice_token), bad_key_body.as_bytes()),
                403,
                "forbidden",
            );
        }
    }

    // Malformed namespace syntax still returns 400 invalid_input.
    for bad_ns in ["", "bad..ns", "-leading", "star*"] {
        let body = serde_json::json!({
            "namespace": bad_ns, "key": {"key": "k"}
        });
        assert_error_envelope(
            &raw_post(
                addr,
                "/v1/get",
                Some(&alice_token),
                body.to_string().as_bytes(),
            ),
            400,
            "invalid_input",
        );
        let body = serde_json::json!({
            "namespace": bad_ns, "key": {"key": "k"}, "value": "eA==", "ttl_ms": 1000
        });
        assert_error_envelope(
            &raw_post(
                addr,
                "/v1/set",
                Some(&alice_token),
                body.to_string().as_bytes(),
            ),
            400,
            "invalid_input",
        );
    }

    // Empty tags invalidation -> 400 invalid_input.
    for token in [&alice_token, &admin] {
        assert_error_envelope(
            &raw_post(
                addr,
                "/v1/invalidate",
                Some(token),
                br#"{"namespace":"tenant:acme/x","tags":[]}"#,
            ),
            400,
            "invalid_input",
        );
    }

    // Concurrent Sec F1-style burst: 16 concurrent ~700 KiB out-of-scope canonical
    // requests from a non-admin token, while /health stays responsive.
    let array_payload = format!(
        "{{\"namespace\":\"tenant:bob/x\",\"schema\":\"s\",\"components\":[{}]}}",
        std::iter::repeat_n("0", 280_000)
            .collect::<Vec<_>>()
            .join(",")
    );
    assert!(array_payload.len() < MIB);

    let mut handles = Vec::new();
    for _ in 0..16 {
        let body_bytes = array_payload.as_bytes().to_vec();
        let token = alice_token.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            let start = Instant::now();
            let r = raw_post(addr, "/v1/get", Some(&token), &body_bytes);
            (r, start.elapsed())
        }));
    }
    let health_start = Instant::now();
    let health_client = client_for(&daemon.info.url, "");
    tokio::task::spawn_blocking(move || health_client.health())
        .await
        .unwrap()
        .expect("health responds during burst");
    assert!(health_start.elapsed() < Duration::from_secs(2));

    for handle in handles {
        let (response, elapsed) = handle.await.unwrap();
        assert_eq!(
            response.status, 200,
            "out-of-scope burst body: {}",
            response.body
        );
        assert_eq!(response.json()["state"], "miss");
        assert!(
            elapsed < Duration::from_secs(5),
            "burst request took {elapsed:?}"
        );
    }

    assert_eq!(daemon.client().health().unwrap().status, "ok");
    daemon.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leases_late_owner_completion_replacement_and_ownership() {
    let admin = random_token();
    let alice_tok = random_token();
    let bob_tok = random_token();
    let config = serde_json::json!({
        "principals": [
            {"name": "admin", "token": admin, "namespaces": ["*"], "admin": true},
            {"name": "alice", "token": alice_tok, "namespaces": ["*"], "admin": false},
            {"name": "bob", "token": bob_tok, "namespaces": ["*"], "admin": false}
        ]
    });
    let mut daemon = TestDaemon::start(Some(config), Some(admin)).await;
    let admin_client = daemon.client();
    let alice = daemon.client_with_token(&alice_tok);
    let bob = daemon.client_with_token(&bob_tok);
    let ns = "lease:grace";

    // 1. Owner finishes after lease_ms expiry with no replacement acquire -> set succeeds once.
    let acq = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("late-ok")).with_lease_ms(250))
        .unwrap();
    assert_eq!(acq.status, LeaseStatus::Acquired);
    let lease_id = acq.lease_id.clone().unwrap();
    assert_eq!(admin_client.stats().unwrap().server.active_leases, 1);

    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        agentcache_protocol::unix_time_ms() > acq.expires_at_ms.unwrap(),
        "lease has expired by wall clock"
    );
    assert_eq!(
        admin_client.stats().unwrap().server.active_leases,
        0,
        "expired retained lease is not counted as active"
    );

    let stored = alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("late-ok"), b"late-owner-value", 60_000)
                .with_lease_id(lease_id.clone()),
        )
        .unwrap();
    assert!(stored.stored);
    assert_eq!(
        alice
            .get(&GetRequestWire::new(ns, KeySpec::raw("late-ok")))
            .unwrap()
            .entry
            .unwrap()
            .decode_value()
            .unwrap(),
        b"late-owner-value"
    );
    let reuse = alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("late-ok"), b"second", 60_000)
                .with_lease_id(lease_id),
        )
        .unwrap_err();
    assert_client_error(&reuse, 409, "lease_invalid");

    // 2. Owner finishes after a new acquirer replaced the expired lease -> 409 lease_invalid.
    let old = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("replaced")).with_lease_ms(200))
        .unwrap()
        .lease_id
        .unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let new_acq = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("replaced")))
        .unwrap();
    assert_eq!(new_acq.status, LeaseStatus::Acquired);
    let new_id = new_acq.lease_id.clone().unwrap();
    assert_ne!(new_id, old);

    let late_err = alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("replaced"), b"alice-late", 60_000)
                .with_lease_id(old),
        )
        .unwrap_err();
    assert_client_error(&late_err, 409, "lease_invalid");

    // Bob's replacement lease was not evicted by alice's failed late write.
    let bob_stored = bob
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("replaced"), b"bob-value", 60_000)
                .with_lease_id(new_id),
        )
        .unwrap();
    assert!(bob_stored.stored);
    assert_eq!(
        bob.get(&GetRequestWire::new(ns, KeySpec::raw("replaced")))
            .unwrap()
            .entry
            .unwrap()
            .decode_value()
            .unwrap(),
        b"bob-value"
    );

    // 3. Cross-principal mismatched lease_id never evicts or uses the holder's lease.
    let bob_lease = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("owned-by-bob")))
        .unwrap()
        .lease_id
        .unwrap();
    assert_client_error(
        &alice
            .set(
                &SetRequestWire::new(ns, KeySpec::raw("owned-by-bob"), b"steal", 60_000)
                    .with_lease_id(bob_lease.clone()),
            )
            .unwrap_err(),
        409,
        "lease_invalid",
    );
    assert!(
        !alice
            .lease_release(&LeaseReleaseRequest::new(bob_lease.clone()))
            .unwrap()
            .released
    );
    // Namespace/key mismatch on another key with the same lease_id also fails.
    assert_client_error(
        &alice
            .set(
                &SetRequestWire::new(ns, KeySpec::raw("different-key"), b"wrong-key", 60_000)
                    .with_lease_id(bob_lease.clone()),
            )
            .unwrap_err(),
        409,
        "lease_invalid",
    );
    assert!(
        bob.set(
            &SetRequestWire::new(ns, KeySpec::raw("owned-by-bob"), b"bob-owns", 60_000)
                .with_lease_id(bob_lease),
        )
        .unwrap()
        .stored
    );

    // 4. Tag invalidation after lease acquisition -> 409 lease_invalid.
    let tag_lease = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("tagged-target")))
        .unwrap()
        .lease_id
        .unwrap();
    admin_client
        .invalidate(&agentcache_protocol::InvalidateRequestWire::new(
            ns,
            vec!["lease-grace-tag".to_string()],
        ))
        .unwrap();
    let stale_err = alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("tagged-target"), b"must-fail", 60_000)
                .with_lease_id(tag_lease),
        )
        .unwrap_err();
    assert_client_error(&stale_err, 409, "lease_invalid");
    assert_eq!(
        alice
            .get(&GetRequestWire::new(ns, KeySpec::raw("tagged-target")))
            .unwrap()
            .state,
        agentcache_protocol::GetState::Miss
    );

    // 5. Store failure does not consume the lease; retry with same lease_id works.
    let policy_lease = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("policy-retry")))
        .unwrap()
        .lease_id
        .unwrap();
    let restricted_disk = SetRequestWire::new(ns, KeySpec::raw("policy-retry"), b"x", 60_000)
        .with_provenance(Provenance {
            sensitivity: Sensitivity::Restricted,
            ..Provenance::default()
        })
        .with_persistence(Persistence::Disk)
        .with_lease_id(policy_lease.clone());
    assert_client_error(
        &alice.set(&restricted_disk).unwrap_err(),
        422,
        "policy_violation",
    );
    assert!(
        alice
            .set(
                &SetRequestWire::new(ns, KeySpec::raw("policy-retry"), b"retried", 60_000)
                    .with_lease_id(policy_lease),
            )
            .unwrap()
            .stored
    );

    daemon.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn http_requests_reject_duplicate_json_keys_before_parsing_into_value() {
    let mut daemon = TestDaemon::start(None, None).await;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], daemon.info.port));
    let token = daemon.token.clone();

    let duplicate_components =
        br#"{"namespace":"dup-ns","schema":"s.v1","components":{"a":1,"a":2},"allow_stale":false}"#;
    assert_error_envelope(
        &raw_post(addr, "/v1/get", Some(&token), duplicate_components),
        400,
        "invalid_input",
    );

    let duplicate_nested = br#"{"namespace":"dup-ns","schema":"s.v1","components":{"outer":{"x":1,"x":2}},"ttl_ms":60000}"#;
    assert_error_envelope(
        &raw_post(addr, "/v1/set", Some(&token), duplicate_nested),
        400,
        "invalid_input",
    );

    let duplicate_namespace =
        br#"{"namespace":"dup-a","namespace":"dup-b","key":"k","ttl_ms":60000}"#;
    assert_error_envelope(
        &raw_post(addr, "/v1/set", Some(&token), duplicate_namespace),
        400,
        "invalid_input",
    );

    // Valid requests on the same daemon still succeed afterwards.
    let valid = br#"{"namespace":"dup-ns","schema":"s.v1","components":{"a":1},"value":"eA==","ttl_ms":60000}"#;
    assert_eq!(raw_post(addr, "/v1/set", Some(&token), valid).status, 200);

    daemon.stop_graceful().await.unwrap();
}
