//! Integration tests for configuration mode, authorization scopes, leases,
//! encryption at rest, discovery-file lifecycle, and single-instance locking.

mod common;

use std::fs;
use std::time::Duration;

use agentcache_client::ClientError;
use agentcache_daemon::{serve, serve_with_shutdown, DaemonError, ServeOptions};
use agentcache_protocol::{
    read_daemon_info, unix_time_ms, DeleteRequestWire, EraseRequestWire, GenerationSnapshot,
    GetRequestWire, GetState, InvalidateRequestWire, KeySpec, LeaseAcquireRequest,
    LeaseReleaseRequest, LeaseStatus, Persistence, Provenance, Sensitivity, SetRequestWire,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use common::{
    assert_error_envelope, client_for, files_under, random_token, raw_get, unique_home,
    wait_for_daemon_info, TestDaemon,
};

fn assert_client_error(error: &ClientError, status: u16, code: &str) {
    assert_eq!(error.status, Some(status), "error: {error:?}");
    assert_eq!(error.code, code, "error: {error:?}");
    assert!(!error.message.is_empty(), "error message must not be empty");
}

fn get_request(namespace: &str, key: KeySpec) -> GetRequestWire {
    GetRequestWire::new(namespace, key)
}

fn admin_and_three_principals_config() -> (String, String, String, serde_json::Value) {
    let admin = random_token();
    let alice = random_token();
    let bob = random_token();
    let config = serde_json::json!({
        "principals": [
            {"name": "admin", "token": admin, "namespaces": ["*"], "admin": true},
            {"name": "alice", "token": alice, "namespaces": ["tenant:acme/*", "shared"], "admin": false},
            {"name": "bob", "token": bob, "namespaces": ["tenant:globex/*"], "admin": false}
        ]
    });
    (admin, alice, bob, config)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_mode_scopes_admin_and_policy_errors() {
    let (admin, alice_token, bob_token, config) = admin_and_three_principals_config();
    let mut daemon = TestDaemon::start(Some(config), Some(admin)).await;

    // Config mode never writes tokens to daemon.json.
    assert!(daemon.info.token.is_none());
    let discovery_text = fs::read_to_string(daemon.home.join("daemon.json")).unwrap();
    let discovery_json: serde_json::Value = serde_json::from_str(&discovery_text).unwrap();
    assert!(discovery_json.get("token").is_none());
    assert_eq!(discovery_json["version"], 1);
    assert_eq!(discovery_json["url"], daemon.info.url);
    assert_eq!(discovery_json["pid"], std::process::id());

    let admin_client = daemon.client();
    let alice = daemon.client_with_token(&alice_token);
    let bob = daemon.client_with_token(&bob_token);

    // Config-mode daemon without a token is unauthorized.
    assert_error_envelope(
        &raw_get(daemon.addr(), "/v1/stats", None),
        401,
        "unauthorized",
    );
    assert_eq!(admin_client.health().unwrap().status, "ok");

    let ns_a = "tenant:acme/app";
    let ns_b = "tenant:globex/app";
    assert!(
        alice
            .set(&SetRequestWire::new(
                ns_a,
                KeySpec::raw("k"),
                b"alice-secret",
                60_000
            ))
            .unwrap()
            .persisted
    );
    assert!(
        bob.set(&SetRequestWire::new(
            ns_b,
            KeySpec::raw("k"),
            b"bob-secret",
            60_000
        ))
        .unwrap()
        .persisted
    );
    alice
        .set(&SetRequestWire::new(
            "shared",
            KeySpec::raw("k"),
            b"shared-value",
            60_000,
        ))
        .unwrap();

    let got = alice.get(&get_request(ns_a, KeySpec::raw("k"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().decode_value().unwrap(), b"alice-secret");

    // Reads outside a principal's scope are ordinary misses.
    for (client, namespace, label) in [
        (&alice, ns_b, "alice reads bob namespace"),
        (&bob, ns_a, "bob reads alice namespace"),
        (&bob, "shared", "bob reads shared namespace"),
    ] {
        let response = client
            .get(&get_request(namespace, KeySpec::raw("k")))
            .unwrap();
        assert_eq!(response.state, GetState::Miss, "{label}");
        assert!(response.entry.is_none(), "{label}");
    }

    // Writes outside scope are forbidden and store nothing.
    assert_client_error(
        &alice
            .set(&SetRequestWire::new(
                ns_b,
                KeySpec::raw("intruder"),
                b"x",
                60_000,
            ))
            .unwrap_err(),
        403,
        "forbidden",
    );
    assert_eq!(
        bob.get(&get_request(ns_b, KeySpec::raw("intruder")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // Deletes and invalidations outside scope are forbidden.
    assert_client_error(
        &alice
            .delete(&DeleteRequestWire::new(ns_b, KeySpec::raw("k")))
            .unwrap_err(),
        403,
        "forbidden",
    );
    assert_eq!(
        bob.get(&get_request(ns_b, KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    bob.set(
        &SetRequestWire::new(ns_b, KeySpec::raw("tagged"), b"bob-tagged", 60_000)
            .with_tags(vec!["bobtag".to_string()]),
    )
    .unwrap();
    assert_client_error(
        &alice
            .invalidate(&InvalidateRequestWire::new(
                ns_b,
                vec!["bobtag".to_string()],
            ))
            .unwrap_err(),
        403,
        "forbidden",
    );
    assert_eq!(
        bob.get(&get_request(ns_b, KeySpec::raw("tagged")))
            .unwrap()
            .state,
        GetState::Fresh
    );

    // Prefix scopes match `<prefix>/...` but not the bare prefix or lookalikes.
    for namespace in ["tenant:acme", "tenant:acmex/app", "tenant:globex/app"] {
        assert_client_error(
            &alice
                .set(&SetRequestWire::new(
                    namespace,
                    KeySpec::raw("x"),
                    b"x",
                    60_000,
                ))
                .unwrap_err(),
            403,
            "forbidden",
        );
        assert_eq!(
            alice
                .get(&get_request(namespace, KeySpec::raw("x")))
                .unwrap()
                .state,
            GetState::Miss
        );
    }
    alice
        .set(&SetRequestWire::new(
            "tenant:acme/deep/sub.ns",
            KeySpec::raw("k"),
            b"deep",
            60_000,
        ))
        .unwrap();
    assert_eq!(
        alice
            .get(&get_request("tenant:acme/deep/sub.ns", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    assert_eq!(
        alice
            .get(&get_request("shared", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    assert_client_error(
        &bob.set(&SetRequestWire::new(
            "tenant:globex",
            KeySpec::raw("k"),
            b"x",
            60_000,
        ))
        .unwrap_err(),
        403,
        "forbidden",
    );
    bob.set(&SetRequestWire::new(
        "tenant:globex/worker",
        KeySpec::raw("k"),
        b"worker",
        60_000,
    ))
    .unwrap();
    assert_eq!(
        bob.get(&get_request("tenant:globex/worker", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );

    // Admin bypasses namespace scopes and can read any namespace.
    admin_client
        .set(&SetRequestWire::new(
            "tenant:acme/root-entry",
            KeySpec::raw("k"),
            b"root",
            60_000,
        ))
        .unwrap();
    let root_read = admin_client
        .get(&get_request(ns_b, KeySpec::raw("k")))
        .unwrap();
    assert_eq!(root_read.state, GetState::Fresh);
    assert_eq!(
        root_read.entry.unwrap().decode_value().unwrap(),
        b"bob-secret"
    );

    // Non-admin principals are refused on privileged endpoints.
    assert_client_error(&alice.stats().unwrap_err(), 403, "forbidden");
    assert_client_error(&bob.stats().unwrap_err(), 403, "forbidden");
    assert_client_error(&alice.prune().unwrap_err(), 403, "forbidden");
    assert_client_error(
        &alice.erase(&EraseRequestWire::all(ns_a)).unwrap_err(),
        403,
        "forbidden",
    );
    assert_client_error(
        &alice
            .erase(&EraseRequestWire::subjects(
                ns_a,
                vec!["user:1".to_string()],
            ))
            .unwrap_err(),
        403,
        "forbidden",
    );
    assert_client_error(&alice.shutdown().unwrap_err(), 403, "forbidden");
    assert_client_error(
        &alice
            .lease_acquire(&LeaseAcquireRequest::new(ns_b, KeySpec::raw("lease-k")))
            .unwrap_err(),
        403,
        "forbidden",
    );
    assert_eq!(daemon.client().health().unwrap().status, "ok");
    assert_eq!(
        alice
            .get(&get_request(ns_a, KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );

    // Policy: restricted entries need encryption to persist.
    let restricted = Provenance {
        sensitivity: Sensitivity::Restricted,
        ..Provenance::default()
    };
    let auto = alice
        .set(
            &SetRequestWire::new(ns_a, KeySpec::raw("restricted-auto"), b"r-auto", 60_000)
                .with_provenance(restricted.clone()),
        )
        .unwrap();
    assert!(!auto.persisted);
    assert_eq!(
        alice
            .get(&get_request(ns_a, KeySpec::raw("restricted-auto")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    let disk_error = alice
        .set(
            &SetRequestWire::new(ns_a, KeySpec::raw("restricted-disk"), b"r-disk", 60_000)
                .with_provenance(restricted)
                .with_persistence(Persistence::Disk),
        )
        .unwrap_err();
    assert_client_error(&disk_error, 422, "policy_violation");
    assert_eq!(
        alice
            .get(&get_request(ns_a, KeySpec::raw("restricted-disk")))
            .unwrap()
            .state,
        GetState::Miss
    );
    let memory_only = alice
        .set(
            &SetRequestWire::new(ns_a, KeySpec::raw("memory-only"), b"mem", 60_000)
                .with_persistence(Persistence::MemoryOnly),
        )
        .unwrap();
    assert!(!memory_only.persisted);

    // Namespace validation applies to admin and scoped principals alike.
    for bad in ["bad..ns", "-leading", "has space", "star*", "slash/"] {
        assert_client_error(
            &admin_client
                .get(&get_request(bad, KeySpec::raw("k")))
                .unwrap_err(),
            400,
            "invalid_input",
        );
        assert_client_error(
            &admin_client
                .set(&SetRequestWire::new(bad, KeySpec::raw("k"), b"x", 1000))
                .unwrap_err(),
            400,
            "invalid_input",
        );
        assert_client_error(
            &alice
                .set(&SetRequestWire::new(bad, KeySpec::raw("k"), b"x", 1000))
                .unwrap_err(),
            400,
            "invalid_input",
        );
    }

    // Admin stats report the forbidden rejections.
    let stats = admin_client.stats().unwrap();
    assert!(
        stats.server.forbidden >= 10,
        "server stats: {:?}",
        stats.server
    );
    assert!(stats.server.errors >= stats.server.forbidden);
    assert!(stats.server.requests >= stats.server.errors);

    // Admin erase clears bob's namespace and increments its generation.
    let erased = admin_client.erase(&EraseRequestWire::all(ns_b)).unwrap();
    assert_eq!(erased.erased_entries, 2);
    for key in ["k", "tagged"] {
        assert_eq!(
            bob.get(&get_request(ns_b, KeySpec::raw(key)))
                .unwrap()
                .state,
            GetState::Miss
        );
    }
    assert_eq!(
        bob.get(&get_request("tenant:globex/worker", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );

    daemon.stop_graceful().await.unwrap();
    assert!(!daemon.home.join("daemon.json").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leases_coalescing_barriers_and_ownership() {
    let admin = random_token();
    let alice_token = random_token();
    let bob_token = random_token();
    let config = serde_json::json!({
        "principals": [
            {"name": "admin", "token": admin, "namespaces": ["*"], "admin": true},
            {"name": "alice", "token": alice_token, "namespaces": ["*"], "admin": false},
            {"name": "bob", "token": bob_token, "namespaces": ["*"], "admin": false}
        ]
    });
    let mut daemon = TestDaemon::start(Some(config), Some(admin)).await;
    let admin_client = daemon.client();
    let alice = daemon.client_with_token(&alice_token);
    let bob = daemon.client_with_token(&bob_token);
    let ns = "lease:test";

    // First acquire creates a lease with a random 32-hex id and a generations snapshot.
    let first = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k1")).with_lease_ms(30_000))
        .unwrap();
    assert_eq!(first.status, LeaseStatus::Acquired);
    let lease_id = first.lease_id.clone().expect("acquired lease id");
    assert_eq!(lease_id.len(), 32);
    assert!(lease_id
        .chars()
        .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase()));
    let expires_at_ms = first.expires_at_ms.expect("lease expiry");
    let now_ms = unix_time_ms();
    assert!(expires_at_ms > now_ms + 15_000);
    assert!(expires_at_ms < now_ms + 45_000);
    assert_eq!(
        first.generations.clone().expect("generations snapshot"),
        GenerationSnapshot::default()
    );

    // A second caller observes a wait response with the same expiry.
    let wait = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k1")))
        .unwrap();
    assert_eq!(wait.status, LeaseStatus::Wait);
    assert_eq!(wait.retry_after_ms, Some(50));
    assert_eq!(wait.expires_at_ms, Some(expires_at_ms));
    assert!(wait.lease_id.is_none());
    assert!(wait.generations.is_none());

    // Another principal cannot release or consume someone else's lease.
    let foreign_release = bob
        .lease_release(&LeaseReleaseRequest::new(lease_id.clone()))
        .unwrap();
    assert!(!foreign_release.released);
    let hijack = bob
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("k1"), b"bob-hijack", 60_000)
                .with_lease_id(lease_id.clone()),
        )
        .unwrap_err();
    assert_client_error(&hijack, 409, "lease_invalid");
    assert_eq!(
        alice
            .get(&get_request(ns, KeySpec::raw("k1")))
            .unwrap()
            .state,
        GetState::Miss
    );

    // The holder stores with the lease; the lease is consumed.
    let stored = alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("k1"), b"alice-value", 60_000)
                .with_lease_id(lease_id.clone()),
        )
        .unwrap();
    assert!(stored.stored);
    assert!(stored.persisted);

    // Once stored, acquire returns a hit instead of a lease.
    let hit = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k1")))
        .unwrap();
    assert_eq!(hit.status, LeaseStatus::Hit);
    assert_eq!(hit.state, Some(GetState::Fresh));
    assert_eq!(hit.entry.unwrap().decode_value().unwrap(), b"alice-value");

    // Reusing the consumed lease fails and does not overwrite the value.
    let reuse = alice
        .set(&SetRequestWire::new(ns, KeySpec::raw("k1"), b"reuse", 60_000).with_lease_id(lease_id))
        .unwrap_err();
    assert_client_error(&reuse, 409, "lease_invalid");
    assert_eq!(
        alice
            .get(&get_request(ns, KeySpec::raw("k1")))
            .unwrap()
            .entry
            .unwrap()
            .decode_value()
            .unwrap(),
        b"alice-value"
    );

    // Explicit release: only the owner succeeds, and only once.
    let key2_lease = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k2")))
        .unwrap()
        .lease_id
        .expect("lease id");
    assert!(
        bob.lease_release(&LeaseReleaseRequest::new(key2_lease.clone()))
            .unwrap()
            .released
    );
    assert!(
        !bob.lease_release(&LeaseReleaseRequest::new(key2_lease))
            .unwrap()
            .released
    );
    let key2_lease = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k2")))
        .unwrap()
        .lease_id
        .expect("lease id after release");
    assert!(
        alice
            .lease_release(&LeaseReleaseRequest::new(key2_lease))
            .unwrap()
            .released
    );

    // Expired leases are purged lazily and cannot be used to store.
    let expired_lease = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k3")).with_lease_ms(100))
        .unwrap()
        .lease_id
        .expect("lease id");
    tokio::time::sleep(Duration::from_millis(220)).await;
    let fresh_lease = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k3")))
        .unwrap();
    assert_eq!(fresh_lease.status, LeaseStatus::Acquired);
    let fresh_lease_id = fresh_lease.lease_id.expect("new lease id");
    assert_ne!(fresh_lease_id, expired_lease);
    let late = bob
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("k3"), b"late-write", 60_000)
                .with_lease_id(expired_lease),
        )
        .unwrap_err();
    assert_client_error(&late, 409, "lease_invalid");
    assert_eq!(
        bob.get(&get_request(ns, KeySpec::raw("k3"))).unwrap().state,
        GetState::Miss
    );
    alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("k3"), b"fresh-write", 60_000)
                .with_lease_id(fresh_lease_id),
        )
        .unwrap();

    // Tag invalidation after acquire invalidates the lease barrier.
    let barrier_lease = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k4")))
        .unwrap()
        .lease_id
        .expect("lease id");
    let invalidation = admin_client
        .invalidate(&InvalidateRequestWire::new(
            ns,
            vec!["barrier-tag".to_string()],
        ))
        .unwrap();
    let barrier_generation = *invalidation
        .generations
        .get("barrier-tag")
        .expect("tag generation");
    assert!(barrier_generation >= 1);
    let stale_set = alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("k4"), b"must-not-store", 60_000)
                .with_tags(vec!["barrier-tag".to_string()])
                .with_lease_id(barrier_lease),
        )
        .unwrap_err();
    assert_client_error(&stale_set, 409, "lease_invalid");
    assert_eq!(
        alice
            .get(&get_request(ns, KeySpec::raw("k4")).with_allow_stale(true))
            .unwrap()
            .state,
        GetState::Miss
    );

    // A new acquire after the barrier captures the new snapshot and succeeds.
    let retry = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k4")))
        .unwrap();
    assert_eq!(retry.status, LeaseStatus::Acquired);
    let retry_generations = retry.generations.clone().expect("generations");
    assert_eq!(
        retry_generations.tag_generations.get("barrier-tag"),
        Some(&barrier_generation)
    );
    alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("k4"), b"after-barrier", 60_000)
                .with_tags(vec!["barrier-tag".to_string()])
                .with_lease_id(retry.lease_id.expect("retry lease id")),
        )
        .unwrap();
    let got = alice.get(&get_request(ns, KeySpec::raw("k4"))).unwrap();
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.unwrap().decode_value().unwrap(), b"after-barrier");

    // Normal lease-backed set control case.
    let key5_lease = alice
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k5")))
        .unwrap()
        .lease_id
        .expect("lease id");
    let stored = alice
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("k5"), b"control-value", 60_000)
                .with_lease_id(key5_lease),
        )
        .unwrap();
    assert!(stored.stored);

    // Stale entries are only hits for acquire when allow_stale is true.
    alice
        .set(&SetRequestWire::new(ns, KeySpec::raw("k6"), b"stale-value", 40).with_stale_ms(5_000))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    let strict = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k6")).with_allow_stale(false))
        .unwrap();
    assert_eq!(strict.status, LeaseStatus::Acquired);
    bob.lease_release(&LeaseReleaseRequest::new(strict.lease_id.unwrap()))
        .unwrap();
    let relaxed = bob
        .lease_acquire(&LeaseAcquireRequest::new(ns, KeySpec::raw("k6")).with_allow_stale(true))
        .unwrap();
    assert_eq!(relaxed.status, LeaseStatus::Hit);
    assert_eq!(relaxed.state, Some(GetState::Stale));
    assert_eq!(
        relaxed.entry.unwrap().decode_value().unwrap(),
        b"stale-value"
    );

    // Lease counters and active gauge.
    let stats = admin_client.stats().unwrap();
    assert!(
        stats.server.leases_acquired >= 9,
        "server: {:?}",
        stats.server
    );
    assert!(stats.server.lease_waits >= 1, "server: {:?}", stats.server);
    assert!(
        stats.server.lease_releases >= 6,
        "server: {:?}",
        stats.server
    );
    assert_eq!(stats.server.active_leases, 0);

    daemon.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encryption_config_restart_and_plaintext_absence() {
    let admin = random_token();
    let key_hex = random_token();
    let config = serde_json::json!({
        "principals": [{"name": "admin", "token": admin, "namespaces": ["*"], "admin": true}],
        "encryption": {"enabled": true, "active_key": "k1", "keys": {"k1": key_hex}}
    });
    let mut daemon = TestDaemon::start(Some(config.clone()), Some(admin.clone())).await;
    assert!(daemon.info.token.is_none());
    let client = daemon.client();
    let stats = client.stats().unwrap();
    assert!(stats.disk.encryption_enabled);
    assert_eq!(stats.disk.entries, 0);

    let ns = "encrypted:test";
    let canary = format!("AGENTCACHE-DAEMON-CANARY-{}", random_token()).into_bytes();
    let restricted = client
        .set(
            &SetRequestWire::new(ns, KeySpec::raw("secret"), &canary, 60_000)
                .with_provenance(Provenance {
                    sensitivity: Sensitivity::Restricted,
                    ..Provenance::default()
                })
                .with_persistence(Persistence::Disk),
        )
        .unwrap();
    assert!(restricted.persisted);
    assert!(restricted.entry.persisted);
    let version = restricted.entry.version.clone();

    let got = client
        .get(&get_request(ns, KeySpec::raw("secret")))
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.unwrap();
    assert_eq!(entry.decode_value().unwrap(), canary);
    assert_eq!(entry.provenance.sensitivity, Sensitivity::Restricted);
    assert!(client.stats().unwrap().disk.entries >= 1);

    daemon.stop_graceful().await.unwrap();
    assert!(!daemon.home.join("daemon.json").exists());

    // The plaintext value must not appear in any cache file at rest.
    let cache_dir = std::path::PathBuf::from(&daemon.info.cache_dir);
    let files = files_under(&cache_dir);
    assert!(!files.is_empty(), "cache directory must contain files");
    let encoded = BASE64.encode(&canary);
    let has_bytes = |haystack: &[u8], needle: &[u8]| -> bool {
        !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|window| window == needle)
    };
    for file in &files {
        let bytes = fs::read(file).unwrap();
        assert!(
            !has_bytes(&bytes, &canary),
            "raw plaintext canary found in {}",
            file.display()
        );
        assert!(
            !has_bytes(&bytes, encoded.as_bytes()),
            "base64 plaintext canary found in {}",
            file.display()
        );
    }

    // Restart with the same encryption configuration and read the value back.
    let home = daemon.into_home();
    let mut restarted = TestDaemon::start_in(home, Some(config), Some(admin)).await;
    let client2 = restarted.client();
    let got = client2
        .get(&get_request(ns, KeySpec::raw("secret")))
        .unwrap();
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.unwrap();
    assert_eq!(entry.decode_value().unwrap(), canary);
    assert_eq!(entry.version, version);
    assert_eq!(entry.provenance.sensitivity, Sensitivity::Restricted);
    let stats2 = client2.stats().unwrap();
    assert!(stats2.disk.encryption_enabled);
    assert_eq!(stats2.disk.entries, 1);

    restarted.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_instance_stale_discovery_and_external_shutdown() {
    // Single instance per home: a second serve fails quickly with a lock error
    // and leaves the first daemon and its discovery file untouched.
    let mut first = TestDaemon::start(None, None).await;
    let original_info = first.info.clone();
    let second_home = first.home.clone();
    let second = tokio::time::timeout(
        Duration::from_secs(5),
        serve(ServeOptions {
            home: second_home,
            config_path: None,
            port_override: Some(0),
        }),
    )
    .await
    .expect("second serve must return promptly");
    let error = second.expect_err("second serve on the same home must fail");
    match &error {
        DaemonError::HomeLocked(path) => {
            assert!(path.ends_with("daemon.lock"), "path: {}", path.display());
        }
        other => panic!("expected HomeLocked, got {other:?}"),
    }
    let message = error.to_string().to_lowercase();
    assert!(message.contains("lock"), "message: {message}");
    assert!(
        message.contains("already") || message.contains("running"),
        "message: {message}"
    );
    assert_eq!(read_daemon_info(&first.home).unwrap(), original_info);
    let first_client = first.client();
    assert_eq!(first_client.health().unwrap().status, "ok");
    first_client
        .set(&SetRequestWire::new(
            "lock:test",
            KeySpec::raw("alive"),
            b"still-alive",
            60_000,
        ))
        .unwrap();
    assert_eq!(
        first_client
            .get(&get_request("lock:test", KeySpec::raw("alive")))
            .unwrap()
            .entry
            .unwrap()
            .decode_value()
            .unwrap(),
        b"still-alive"
    );
    first.stop_graceful().await.unwrap();
    assert!(!first.home.join("daemon.json").exists());

    // A stale daemon.json is ignored and overwritten once the new daemon binds.
    let stale_home = unique_home("stale");
    fs::create_dir_all(&stale_home).unwrap();
    let bogus_token = "f".repeat(64);
    let stale = serde_json::json!({
        "version": 1,
        "url": "http://127.0.0.1:1",
        "port": 1,
        "pid": 999_999,
        "token": bogus_token,
        "started_at_ms": 1,
        "cache_dir": stale_home.join("cache").to_string_lossy(),
    });
    fs::write(
        stale_home.join("daemon.json"),
        serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();
    let mut recovered = TestDaemon::start_in(stale_home, None, None).await;
    assert_eq!(recovered.info.pid, std::process::id());
    assert_ne!(recovered.info.token.as_deref(), Some(bogus_token.as_str()));
    assert!(recovered.info.started_at_ms > 1);
    assert_eq!(
        recovered.info.url,
        format!("http://127.0.0.1:{}", recovered.info.port)
    );
    let recovered_client = recovered.client();
    recovered_client
        .set(&SetRequestWire::new(
            "recovered:test",
            KeySpec::raw("k"),
            b"ok",
            60_000,
        ))
        .unwrap();
    assert_eq!(
        recovered_client
            .get(&get_request("recovered:test", KeySpec::raw("k")))
            .unwrap()
            .state,
        GetState::Fresh
    );
    recovered.stop_graceful().await.unwrap();

    // serve_with_shutdown ends cleanly on the caller's signal, removes
    // daemon.json, and releases both locks for the next daemon.
    let home = unique_home("external");
    fs::create_dir_all(&home).unwrap();
    let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(serve_with_shutdown(
        ServeOptions {
            home: home.clone(),
            config_path: None,
            port_override: Some(0),
        },
        async move {
            let _ = receiver.await;
        },
    ));
    let info = wait_for_daemon_info(&home).await;
    let token = info.token.clone().expect("generated token");
    let client = client_for(&info.url, &token);
    assert_eq!(client.health().unwrap().status, "ok");
    sender.send(()).unwrap();
    let joined = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("external shutdown exits before timeout")
        .expect("daemon task does not panic");
    joined.expect("serve_with_shutdown returns Ok");
    assert!(!home.join("daemon.json").exists());

    let mut restarted = TestDaemon::start_in(home, None, None).await;
    assert_eq!(restarted.client().health().unwrap().status, "ok");
    restarted.stop_graceful().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_config_fails_without_publishing_discovery() {
    let home = unique_home("bad-config");
    fs::create_dir_all(&home).unwrap();
    let config_path = home.join("bad.json");
    fs::write(&config_path, br#"{"unknown_field": true}"#).unwrap();
    let error = serve(ServeOptions {
        home: home.clone(),
        config_path: Some(config_path),
        port_override: None,
    })
    .await
    .expect_err("invalid configuration must fail");
    assert!(matches!(error, DaemonError::Config(_)), "error: {error:?}");
    assert!(error.to_string().contains("unknown field"));
    assert!(!home.join("daemon.json").exists());
    let _ = fs::remove_dir_all(&home);
}
