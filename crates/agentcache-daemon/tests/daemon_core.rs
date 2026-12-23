//! Integration tests for daemon lifecycle, core cache API, validation, and
//! request limits. The daemon runs in-process on an ephemeral loopback port
//! and is exercised through `agentcache_client::CacheClient` and raw HTTP.

mod common;

use std::time::Duration;

use agentcache_client::ClientError;
use agentcache_core::sha256_hex;
use agentcache_protocol::{
    unix_time_ms, DeleteRequestWire, EraseRequestWire, GetRequestWire, GetState,
    InvalidateRequestWire, KeySpec, Persistence, Provenance, Sensitivity, SetRequestWire,
};
use common::{
    assert_error_envelope, client_for, random_token, raw_get, raw_post, raw_request_with_headers,
    TestDaemon,
};

fn assert_client_error(error: &ClientError, status: u16, code: &str) {
    assert_eq!(error.status, Some(status), "error: {error:?}");
    assert_eq!(error.code, code, "error: {error:?}");
    assert!(!error.message.is_empty(), "error message must not be empty");
}

fn get_request(namespace: &str, key: KeySpec) -> GetRequestWire {
    GetRequestWire::new(namespace, key)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lifecycle_core_api_and_shutdown() {
    let mut daemon = TestDaemon::start(None, None).await;
    let info = daemon.info.clone();

    // Discovery file shape.
    assert_eq!(info.version, 1);
    assert_eq!(info.url, format!("http://127.0.0.1:{}", info.port));
    assert!(info.port > 0);
    assert_eq!(info.pid, std::process::id());
    let token = info
        .token
        .clone()
        .expect("generated mode writes a token to daemon.json");
    assert_eq!(token.len(), 64);
    assert!(token
        .chars()
        .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase()));
    assert_eq!(token, daemon.token);
    assert!(info.started_at_ms > 1_700_000_000_000);
    assert!(unix_time_ms().saturating_sub(info.started_at_ms) < 300_000);
    let cache_dir = std::path::PathBuf::from(&info.cache_dir);
    assert!(cache_dir.is_absolute(), "cache_dir must be absolute");
    assert_eq!(
        cache_dir,
        std::path::absolute(daemon.home.join("cache")).unwrap()
    );
    assert!(cache_dir.is_dir());
    assert!(daemon.home.join("daemon.lock").exists());
    assert!(cache_dir.join("cache.db").exists());

    // /health is unauthenticated and carries the protocol identity fields.
    let anonymous = client_for(&info.url, "");
    let health = anonymous.health().unwrap();
    assert_eq!(health.status, "ok");
    assert_eq!(health.name, "agentcache");
    assert_eq!(health.version, "0.1.0");
    assert_eq!(health.protocol, 1);
    assert!(client_for(&info.url, "not-a-real-token").health().is_ok());

    // Auth gate: wrong token, missing header, and malformed headers get 401.
    let bad_client = client_for(&info.url, &"0".repeat(64));
    assert_client_error(&bad_client.stats().unwrap_err(), 401, "unauthorized");
    let no_header = raw_get(daemon.addr(), "/v1/stats", None);
    assert_error_envelope(&no_header, 401, "unauthorized");
    let bearer_only = raw_request_with_headers(
        daemon.addr(),
        "GET",
        "/v1/stats",
        &[("Authorization", "Bearer")],
        b"",
    );
    assert_error_envelope(&bearer_only, 401, "unauthorized");
    let basic = raw_request_with_headers(
        daemon.addr(),
        "GET",
        "/v1/stats",
        &[("Authorization", "Basic dXNlcjpwYXNz")],
        b"",
    );
    assert_error_envelope(&basic, 401, "unauthorized");
    let unauthorized_set = raw_post(
        daemon.addr(),
        "/v1/set",
        None,
        br#"{"namespace":"core:test","key":{"key":"unauthorized"},"value":"eA==","ttl_ms":1000}"#,
    );
    assert_error_envelope(&unauthorized_set, 401, "unauthorized");
    assert_eq!(raw_get(daemon.addr(), "/v1/unknown", None).status, 401);

    // Unknown paths.
    let unknown_v1 = raw_get(daemon.addr(), "/v1/unknown", Some(&token));
    assert_error_envelope(&unknown_v1, 404, "not_found");
    let unknown_path = raw_get(daemon.addr(), "/not-a-route", None);
    assert_error_envelope(&unknown_path, 404, "not_found");

    let client = daemon.client();
    let ns = "core:test";
    let key = KeySpec::raw("greeting");
    let set = SetRequestWire::new(ns, key.clone(), b"hello", 60_000)
        .with_content_type("text/plain")
        .with_tags(vec!["greet".to_string()])
        .with_subjects(vec!["user:1".to_string()]);
    let stored = client.set(&set).unwrap();
    assert!(stored.stored);
    assert!(stored.persisted);
    assert_eq!(stored.entry.content_type, "text/plain");
    assert_eq!(stored.entry.size_bytes, 5);
    assert_eq!(stored.entry.tags, vec!["greet".to_string()]);
    assert_eq!(stored.entry.subjects, vec!["user:1".to_string()]);
    assert_eq!(stored.entry.version.len(), 32);
    assert_eq!(stored.entry.checksum, sha256_hex(b"hello"));
    assert_eq!(stored.entry.provenance, Provenance::default());
    assert!(stored.entry.persisted);
    assert_eq!(
        stored.entry.fresh_until_ms - stored.entry.created_at_ms,
        60_000
    );
    assert!(stored.entry.stale_until_ms.is_none());

    let got = client
        .get(&get_request(ns, key.clone()))
        .expect("fresh get");
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.expect("fresh hit carries an entry");
    assert_eq!(entry.decode_value().unwrap(), b"hello");
    assert_eq!(entry.version, stored.entry.version);
    assert_eq!(entry.checksum, stored.entry.checksum);
    assert_eq!(entry.content_type, "text/plain");
    assert_eq!(entry.tags, vec!["greet".to_string()]);
    assert_eq!(entry.subjects, vec!["user:1".to_string()]);

    // Miss omits the entry field completely on the wire.
    let miss = client
        .get(&get_request(ns, KeySpec::raw("absent")))
        .unwrap();
    assert_eq!(miss.state, GetState::Miss);
    assert!(miss.entry.is_none());
    let raw_miss = raw_post(
        daemon.addr(),
        "/v1/get",
        Some(&token),
        br#"{"namespace":"core:test","key":{"key":"absent"}}"#,
    );
    assert_eq!(raw_miss.status, 200);
    assert_eq!(raw_miss.json(), serde_json::json!({"state": "miss"}));

    // Flattened key input is accepted alongside the nested form.
    let flat_get = raw_post(
        daemon.addr(),
        "/v1/get",
        Some(&token),
        br#"{"namespace":"core:test","key":"greeting"}"#,
    );
    assert_eq!(flat_get.status, 200);
    assert_eq!(flat_get.json()["state"], "fresh");

    // Canonical keys resolve through JCS independent of object key order.
    let canonical_key = KeySpec::canonical("prompt:v1", serde_json::json!({"q": "hi", "n": 1}));
    client
        .set(&SetRequestWire::new(
            ns,
            canonical_key.clone(),
            b"canonical",
            60_000,
        ))
        .unwrap();
    let reordered = KeySpec::canonical("prompt:v1", serde_json::json!({"n": 1, "q": "hi"}));
    let got = client.get(&get_request(ns, reordered)).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().decode_value().unwrap(), b"canonical");

    // Stale entries require explicit opt-in.
    let stale_key = KeySpec::raw("stale");
    client
        .set(&SetRequestWire::new(ns, stale_key.clone(), b"stale-value", 50).with_stale_ms(5_000))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let not_stale = client.get(&get_request(ns, stale_key.clone())).unwrap();
    assert_eq!(not_stale.state, GetState::Miss);
    assert!(not_stale.entry.is_none());
    let stale = client
        .get(&get_request(ns, stale_key.clone()).with_allow_stale(true))
        .unwrap();
    assert_eq!(stale.state, GetState::Stale);
    assert_eq!(stale.entry.unwrap().decode_value().unwrap(), b"stale-value");

    // Delete with expected_version never removes a newer version.
    let delete_key = KeySpec::raw("delete-me");
    let version = client
        .set(&SetRequestWire::new(ns, delete_key.clone(), b"v1", 60_000))
        .unwrap()
        .entry
        .version;
    let mut version_chars = version.chars();
    let first = version_chars.next().unwrap_or('0');
    let replacement = if first == '0' { '1' } else { '0' };
    let wrong_version = format!("{replacement}{}", version_chars.as_str());
    let wrong_delete = client
        .delete(
            &DeleteRequestWire::new(ns, delete_key.clone()).with_expected_version(wrong_version),
        )
        .unwrap();
    assert!(!wrong_delete.deleted);
    assert_eq!(
        client
            .get(&get_request(ns, delete_key.clone()))
            .unwrap()
            .state,
        GetState::Fresh
    );
    let right_delete = client
        .delete(&DeleteRequestWire::new(ns, delete_key.clone()).with_expected_version(version))
        .unwrap();
    assert!(right_delete.deleted);
    assert_eq!(
        client
            .get(&get_request(ns, delete_key.clone()))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert!(
        !client
            .delete(&DeleteRequestWire::new(ns, delete_key))
            .unwrap()
            .deleted
    );

    // Tag invalidation advances generations and invalidates only tagged keys.
    let inv_ns = "core:invalidate";
    client
        .set(
            &SetRequestWire::new(inv_ns, KeySpec::raw("tagged-1"), b"a", 60_000)
                .with_tags(vec!["alpha".to_string()]),
        )
        .unwrap();
    client
        .set(
            &SetRequestWire::new(inv_ns, KeySpec::raw("tagged-2"), b"b", 60_000)
                .with_tags(vec!["alpha".to_string(), "beta".to_string()]),
        )
        .unwrap();
    client
        .set(
            &SetRequestWire::new(inv_ns, KeySpec::raw("untagged"), b"c", 60_000)
                .with_tags(vec!["beta".to_string()]),
        )
        .unwrap();
    let invalidation = client
        .invalidate(&InvalidateRequestWire::new(
            inv_ns,
            vec!["alpha".to_string(), "alpha".to_string()],
        ))
        .unwrap();
    assert_eq!(invalidation.generations.len(), 1);
    assert_eq!(invalidation.generations.get("alpha"), Some(&1));
    for key in ["tagged-1", "tagged-2"] {
        assert_eq!(
            client
                .get(&get_request(inv_ns, KeySpec::raw(key)))
                .unwrap()
                .state,
            GetState::Miss
        );
    }
    assert_eq!(
        client
            .get(&get_request(inv_ns, KeySpec::raw("untagged")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    let second = client
        .invalidate(&InvalidateRequestWire::new(
            inv_ns,
            vec!["beta".to_string()],
        ))
        .unwrap();
    assert_eq!(second.generations.get("beta"), Some(&1));
    assert_eq!(
        client
            .get(&get_request(inv_ns, KeySpec::raw("untagged")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // Subject erase and namespace erase.
    let erase_ns = "core:erase";
    client
        .set(
            &SetRequestWire::new(erase_ns, KeySpec::raw("u1"), b"1", 60_000)
                .with_subjects(vec!["user:1".to_string()]),
        )
        .unwrap();
    client
        .set(
            &SetRequestWire::new(erase_ns, KeySpec::raw("u2"), b"2", 60_000)
                .with_subjects(vec!["user:2".to_string()]),
        )
        .unwrap();
    client
        .set(&SetRequestWire::new(
            erase_ns,
            KeySpec::raw("none"),
            b"3",
            60_000,
        ))
        .unwrap();
    let erased = client
        .erase(&EraseRequestWire::subjects(
            erase_ns,
            vec!["user:1".to_string()],
        ))
        .unwrap();
    assert_eq!(erased.erased_entries, 1);
    assert_eq!(
        client
            .get(&get_request(erase_ns, KeySpec::raw("u1")))
            .unwrap()
            .state,
        GetState::Miss
    );
    assert_eq!(
        client
            .get(&get_request(erase_ns, KeySpec::raw("u2")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    let erased = client.erase(&EraseRequestWire::all(erase_ns)).unwrap();
    assert_eq!(erased.erased_entries, 2);
    for key in ["u2", "none"] {
        assert_eq!(
            client
                .get(&get_request(erase_ns, KeySpec::raw(key)))
                .unwrap()
                .state,
            GetState::Miss
        );
    }

    // Prune removes expired entries from memory and disk.
    let prune_key = KeySpec::raw("short-lived");
    client
        .set(&SetRequestWire::new(
            erase_ns,
            prune_key.clone(),
            b"expiring",
            30,
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let pruned = client.prune().unwrap();
    assert!(pruned.erased_entries >= 1);
    assert_eq!(
        client.get(&get_request(erase_ns, prune_key)).unwrap().state,
        GetState::Miss
    );

    // Admin stats expose core, disk, and server sections.
    let stats = client.stats().unwrap();
    assert!(stats.core.gets >= 1);
    assert!(stats.core.sets >= 1);
    assert!(stats.core.tags_invalidated >= 2);
    assert_eq!(stats.disk.engine, "sqlite");
    assert!(!stats.disk.sqlite_version.is_empty());
    assert!(stats.disk.writes >= 1);
    assert!(!stats.disk.encryption_enabled);
    assert!(stats.server.requests >= 8);
    assert!(stats.server.errors >= 5);
    assert!(stats.server.unauthorized >= 5);
    assert_eq!(stats.server.forbidden, 0);
    assert_eq!(stats.server.rate_limited, 0);
    assert_eq!(stats.server.active_leases, 0);

    // Admin shutdown returns {ok:true}, exits cleanly, and removes daemon.json.
    daemon.stop_graceful().await.unwrap();
    assert!(!daemon.home.join("daemon.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_only_and_persistence_across_restart() {
    let mut daemon = TestDaemon::start(None, None).await;
    let ns = "persist:test";
    let client = daemon.client();

    let memory = client
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("mem"), b"memory-value", 120_000)
                .with_persistence(Persistence::MemoryOnly),
        )
        .unwrap();
    assert!(memory.stored);
    assert!(!memory.persisted);
    assert!(!memory.entry.persisted);

    let disk = client
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("disk"), b"disk-value", 120_000)
                .with_persistence(Persistence::Disk),
        )
        .unwrap();
    assert!(disk.persisted);
    assert!(disk.entry.persisted);

    let auto = client
        .set(&SetRequestWire::new(
            ns,
            KeySpec::raw("auto"),
            b"auto-value",
            120_000,
        ))
        .unwrap();
    assert!(auto.persisted);

    let restricted_provenance = Provenance {
        sensitivity: Sensitivity::Restricted,
        ..Provenance::default()
    };
    let restricted_auto = client
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("restricted-auto"), b"r-auto", 120_000)
                .with_provenance(restricted_provenance.clone()),
        )
        .unwrap();
    assert!(
        !restricted_auto.persisted,
        "restricted entries are memory-only without encryption"
    );
    assert!(!restricted_auto.entry.persisted);

    let restricted_disk_error = client
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("restricted-disk"), b"r-disk", 120_000)
                .with_provenance(restricted_provenance)
                .with_persistence(Persistence::Disk),
        )
        .unwrap_err();
    assert_client_error(&restricted_disk_error, 422, "policy_violation");

    // Memory-only entries are visible before restart.
    for key in ["mem", "restricted-auto"] {
        let got = client.get(&get_request(ns, KeySpec::raw(key))).unwrap();
        assert_eq!(got.state, GetState::Fresh, "key {key}");
    }
    let stats = client.stats().unwrap();
    assert_eq!(stats.disk.entries, 2);
    assert_eq!(stats.core.memory_only_sets, 2);

    let old_token = daemon.token.clone();
    daemon.stop_graceful().await.unwrap();
    assert!(!daemon.home.join("daemon.json").exists());
    let home = daemon.into_home();

    // Restart on the same home with a newly generated token.
    let mut restarted = TestDaemon::start_in(home, None, None).await;
    assert_ne!(restarted.token, old_token);
    let client2 = restarted.client();
    let mem_after = client2.get(&get_request(ns, KeySpec::raw("mem"))).unwrap();
    assert_eq!(mem_after.state, GetState::Miss);
    let mem_stale = client2
        .get(&get_request(ns, KeySpec::raw("mem")).with_allow_stale(true))
        .unwrap();
    assert_eq!(mem_stale.state, GetState::Miss);
    for key in ["restricted-auto", "restricted-disk"] {
        assert_eq!(
            client2
                .get(&get_request(ns, KeySpec::raw(key)))
                .unwrap()
                .state,
            GetState::Miss,
            "key {key}"
        );
    }

    for (key, expected_value, expected_version) in [
        ("disk", &b"disk-value"[..], disk.entry.version.as_str()),
        ("auto", &b"auto-value"[..], auto.entry.version.as_str()),
    ] {
        let got = client2.get(&get_request(ns, KeySpec::raw(key))).unwrap();
        assert_eq!(got.state, GetState::Fresh, "key {key}");
        let entry = got.entry.unwrap();
        assert_eq!(entry.decode_value().unwrap(), expected_value);
        assert_eq!(entry.version, expected_version);
        assert!(entry.persisted);
    }

    restarted.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn max_entry_bytes_value_fits_base64_expanded_body_limit() {
    let admin = random_token();
    let limit = 4 * 1024 * 1024u64;
    let config = serde_json::json!({
        "principals": [{"name": "admin", "token": admin, "namespaces": ["*"], "admin": true}],
        "limits": {"max_entry_bytes": limit}
    });
    let mut daemon = TestDaemon::start(Some(config), Some(admin)).await;
    let client = daemon.client();
    let ns = "limit:test";

    // Base64 expansion of a maximum-size value exceeds `max_entry_bytes + 1 MiB`
    // for limits above 3 MiB, so this asserts the spec section 5 body limit.
    let value = vec![b'v'; limit as usize];
    let stored = client
        .set(&SetRequestWire::new(
            ns,
            KeySpec::raw("max"),
            &value,
            60_000,
        ))
        .expect("a value of exactly max_entry_bytes must be accepted");
    assert_eq!(stored.entry.size_bytes, limit);
    assert!(stored.persisted);
    let got = client.get(&get_request(ns, KeySpec::raw("max"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().decode_value().unwrap(), value);

    let oversized = vec![b'x'; limit as usize + 1];
    let error = client
        .set(&SetRequestWire::new(
            ns,
            KeySpec::raw("over"),
            &oversized,
            60_000,
        ))
        .unwrap_err();
    assert_client_error(&error, 413, "too_large");
    assert_eq!(
        client
            .get(&get_request(ns, KeySpec::raw("over")))
            .unwrap()
            .state,
        GetState::Miss
    );

    daemon.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn request_validation_errors_and_body_limit() {
    let admin = random_token();
    let config = serde_json::json!({
        "principals": [{
            "name": "admin",
            "token": admin,
            "namespaces": ["*"],
            "admin": true
        }],
        "limits": {"max_entry_bytes": 1024},
        "max_entry_bytes": 1024
    });
    let mut daemon = TestDaemon::start(Some(config), Some(admin.clone())).await;
    let client = daemon.client();
    let addr = daemon.addr();

    // Malformed and non-object JSON.
    assert_error_envelope(
        &raw_post(addr, "/v1/get", Some(&admin), b"{not-json"),
        400,
        "invalid_input",
    );
    assert_error_envelope(
        &raw_post(addr, "/v1/get", Some(&admin), b"[]"),
        400,
        "invalid_input",
    );
    assert_error_envelope(
        &raw_post(addr, "/v1/get", Some(&admin), b""),
        400,
        "invalid_input",
    );

    // Missing fields, wrong types, and unknown fields.
    let bad_bodies: &[(&str, &[u8])] = &[
        ("/v1/get", br#"{"key":{"key":"x"}}"#),
        ("/v1/get", br#"{"namespace":"valid"}"#),
        ("/v1/get", br#"{"namespace":"valid","key":{"key":"x"},"allow_stale":"yes"}"#),
        ("/v1/get", br#"{"namespace":"valid","key":{"key":"x"},"extra":1}"#),
        ("/v1/get", br#"{"namespace":"valid","key":{"key":"x","extra":1}}"#),
        ("/v1/get", br#"{"namespace":"valid","key":"x","schema":"s","components":1}"#),
        ("/v1/get", br#"{"namespace":"valid","key":{"key":"x"},"schema":"s","components":1}"#),
        ("/v1/get", br#"{"namespace":"valid","key":{"key":""}}"#),
        ("/v1/get", br#"{"namespace":"valid","key":{"key":123}}"#),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"ttl_ms":1000}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"eA=="}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"eA==","ttl_ms":"soon"}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"!!!not-base64!!!","ttl_ms":1000}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"eA==","ttl_ms":1000,"persistence":"sometimes"}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"eA==","ttl_ms":1000,"extra":true}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"eA==","ttl_ms":1000,"provenance":{"bogus":1}}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"eA==","ttl_ms":1000,"provenance":{"trust":"root"}}"#,
        ),
        (
            "/v1/set",
            br#"{"namespace":"valid","key":{"key":"x"},"value":"eA==","ttl_ms":1000,"provenance":{"source":"s","provenance_extra":1}}"#,
        ),
        (
            "/v1/delete",
            br#"{"namespace":"valid","key":{"key":"x"},"extra":1}"#,
        ),
        (
            "/v1/invalidate",
            br#"{"namespace":"valid","tags":["t"],"extra":1}"#,
        ),
        (
            "/v1/invalidate",
            br#"{"namespace":"valid","tags":"t"}"#,
        ),
        (
            "/v1/erase",
            br#"{"namespace":"valid","all":true,"extra":1}"#,
        ),
        (
            "/v1/erase",
            br#"{"namespace":"valid","all":true,"subjects":["u"]}"#,
        ),
        ("/v1/erase", br#"{"namespace":"valid"}"#),
        ("/v1/erase", br#"{"namespace":"valid","all":false}"#),
        ("/v1/erase", br#"{"namespace":"valid","subjects":[]}"#),
        (
            "/v1/lease/acquire",
            br#"{"namespace":"valid","key":{"key":"x"},"lease_ms":0}"#,
        ),
        (
            "/v1/lease/acquire",
            br#"{"namespace":"valid","key":{"key":"x"},"lease_ms":300001}"#,
        ),
        (
            "/v1/lease/acquire",
            br#"{"namespace":"valid","key":{"key":"x"},"lease_ms":-1}"#,
        ),
        (
            "/v1/lease/acquire",
            br#"{"namespace":"valid","key":{"key":"x"},"extra":1}"#,
        ),
        ("/v1/lease/release", br#"{"lease_id":""}"#),
        ("/v1/lease/release", br#"{"lease_id":"x","extra":1}"#),
        ("/v1/lease/release", br#"{}"#),
        ("/v1/prune", br#"{"extra":1}"#),
        ("/v1/prune", br#"not-json"#),
        ("/v1/admin/shutdown", br#"{"extra":1}"#),
    ];
    for (path, body) in bad_bodies {
        let response = raw_post(addr, path, Some(&admin), body);
        assert_error_envelope(&response, 400, "invalid_input");
    }

    // Nothing from the rejected requests was stored.
    assert_eq!(
        client
            .get(&get_request("valid", KeySpec::raw("x")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // Invalid namespaces and keys return 400 invalid_input.
    for bad_namespace in [
        "",
        "-leading",
        ".leading",
        "slash/",
        "double..dot",
        "star*",
        "has space",
        "caf\u{e9}",
        "a..b/c",
        "/leading",
    ] {
        let get_error = client
            .get(&get_request(bad_namespace, KeySpec::raw("k")))
            .unwrap_err();
        assert_client_error(&get_error, 400, "invalid_input");
        let set_error = client
            .set(&SetRequestWire::new(
                bad_namespace,
                KeySpec::raw("k"),
                b"x",
                1000,
            ))
            .unwrap_err();
        assert_client_error(&set_error, 400, "invalid_input");
    }
    let long_namespace = "a".repeat(129);
    assert_client_error(
        &client
            .get(&get_request(&long_namespace, KeySpec::raw("k")))
            .unwrap_err(),
        400,
        "invalid_input",
    );
    for key in [KeySpec::raw(""), KeySpec::raw("k".repeat(1025))] {
        let error = client.get(&get_request("valid", key)).unwrap_err();
        assert_client_error(&error, 400, "invalid_input");
    }
    assert_error_envelope(
        &raw_post(
            addr,
            "/v1/set",
            Some(&admin),
            br#"{"namespace":"valid","key":{"key":""},"value":"eA==","ttl_ms":1000}"#,
        ),
        400,
        "invalid_input",
    );

    // Canonical key components over 64 KiB JCS return 413 too_large on get and set.
    let huge_components = format!(
        r#"{{"namespace":"valid","key":{{"schema":"big","components":{{"blob":"{}"}}}}}}"#,
        "x".repeat(70_000)
    );
    assert_error_envelope(
        &raw_post(addr, "/v1/get", Some(&admin), huge_components.as_bytes()),
        413,
        "too_large",
    );
    let huge_set = format!(
        r#"{{"namespace":"valid","key":{{"schema":"big","components":{{"blob":"{}"}}}},"value":"eA==","ttl_ms":1000}}"#,
        "x".repeat(70_000)
    );
    assert_error_envelope(
        &raw_post(addr, "/v1/set", Some(&admin), huge_set.as_bytes()),
        413,
        "too_large",
    );

    // Invalidate requires a non-empty tags array.
    assert_error_envelope(
        &raw_post(
            addr,
            "/v1/invalidate",
            Some(&admin),
            br#"{"namespace":"valid","tags":[]}"#,
        ),
        400,
        "invalid_input",
    );

    // TTL and entry size limits enforced by the cache.
    let ttl_error = client
        .set(&SetRequestWire::new(
            "valid",
            KeySpec::raw("ttl"),
            b"x",
            7 * 24 * 60 * 60 * 1000 + 1,
        ))
        .unwrap_err();
    assert_client_error(&ttl_error, 400, "invalid_input");
    let ttl_zero = client
        .set(&SetRequestWire::new("valid", KeySpec::raw("ttl0"), b"x", 0))
        .unwrap_err();
    assert_client_error(&ttl_zero, 400, "invalid_input");

    let oversized = client
        .set(&SetRequestWire::new(
            "valid",
            KeySpec::raw("over"),
            &vec![b'x'; 1025],
            60_000,
        ))
        .unwrap_err();
    assert_client_error(&oversized, 413, "too_large");
    assert_eq!(
        client
            .get(&get_request("valid", KeySpec::raw("over")))
            .unwrap()
            .state,
        GetState::Miss
    );
    let at_limit = client
        .set(&SetRequestWire::new(
            "valid",
            KeySpec::raw("at-limit"),
            &vec![b'y'; 1024],
            60_000,
        ))
        .unwrap();
    assert_eq!(at_limit.entry.size_bytes, 1024);

    // A few successful endpoints still work after all the rejected requests.
    assert_eq!(
        raw_post(addr, "/v1/prune", Some(&admin), br#"{}"#).status,
        200
    );
    let empty_prune = raw_post(addr, "/v1/prune", Some(&admin), b"");
    assert_eq!(empty_prune.status, 200);
    assert!(empty_prune.json()["erased_entries"].is_u64());
    let erase_empty = raw_post(
        addr,
        "/v1/erase",
        Some(&admin),
        br#"{"namespace":"valid","all":true}"#,
    );
    assert_eq!(erase_empty.status, 200);
    assert!(erase_empty.json()["erased_entries"].is_u64());

    // Body over `ceil(max_entry_bytes * 4 / 3) + 1 MiB` gets a 413 too_large
    // envelope from the body-limit layer before JSON parsing.
    let mut huge_body =
        br#"{"namespace":"valid","key":{"key":"body-limit"},"ttl_ms":1000,"value":""#.to_vec();
    huge_body.extend_from_slice(&vec![b'A'; 2 * 1024 * 1024]);
    huge_body.extend_from_slice(br#""}"#);
    let huge = raw_post(addr, "/v1/set", Some(&admin), &huge_body);
    assert_eq!(
        huge.status,
        413,
        "expected 413, body: {:?}",
        huge.body.chars().take(300).collect::<String>()
    );
    let huge_json = huge.json();
    assert_eq!(huge_json["error"]["code"], "too_large");
    assert_eq!(
        client
            .get(&get_request("valid", KeySpec::raw("body-limit")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // The daemon stays healthy and responsive.
    assert_eq!(client.health().unwrap().status, "ok");
    daemon.stop_graceful().await.unwrap();
}
