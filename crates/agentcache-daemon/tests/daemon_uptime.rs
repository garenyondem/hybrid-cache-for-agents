//! Regression test: normal uptime must not be bounded by the shutdown drain timeout.

use std::time::Duration;

use agentcache_daemon::{serve_with_shutdown, ServeOptions};
use tokio::sync::oneshot;

fn unique_home(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "agentcache-uptime-{name}-{}-{nanos}",
        std::process::id()
    ))
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_stays_up_past_grace_timeout_until_shutdown_requested() {
    let home = unique_home("beyond-grace");
    let (tx, rx) = oneshot::channel::<()>();
    let options = ServeOptions {
        home: home.clone(),
        config_path: None,
        port_override: Some(0),
    };
    let handle = tokio::spawn(serve_with_shutdown(options, async move {
        let _ = rx.await;
    }));

    // GRACEFUL_DRAIN_TIMEOUT is 5 seconds. A healthy daemon must still be
    // serving after that duration if shutdown has not been requested.
    tokio::time::sleep(Duration::from_millis(5_600)).await;
    assert!(!handle.is_finished(), "daemon exited during normal uptime");

    let discovery = agentcache_protocol::read_daemon_info(&home).expect("daemon.json exists");
    let client = agentcache_client::CacheClient::new(agentcache_client::ClientConfig::new(
        &discovery.url,
        discovery.token.expect("generated token"),
    ))
    .expect("client builds");
    let health = client.health().expect("health responds after 5.6s uptime");
    assert_eq!(health.status, "ok");

    tx.send(()).expect("send shutdown");
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("daemon exits promptly after shutdown signal")
        .expect("task did not panic")
        .expect("clean shutdown");
    assert!(!home.join("daemon.json").exists(), "daemon.json removed");
    let _ = std::fs::remove_dir_all(&home);
}
