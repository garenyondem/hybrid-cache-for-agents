//! Integration tests for the `agentcache` binary.
//!
//! Each test spawns the real binary, using temporary homes and ephemeral
//! loopback ports. Tests require no external services or crates.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agentcache_client::{
    CacheClient, ClientConfig, GetRequestWire, GetState, KeySpec, SetRequestWire,
};
use agentcache_protocol::{decode_base64, read_daemon_info, write_daemon_info_atomic};
use serde_json::Value;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "agentcache-cli-{label}-{}-{nanos}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        for _ in 0..10 {
            match fs::remove_dir_all(&self.path) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

struct TestDaemon {
    child: Child,
    home: PathBuf,
    stderr_path: PathBuf,
}

impl TestDaemon {
    fn start(home: &Path, config: Option<&Path>) -> Self {
        fs::create_dir_all(home).expect("create daemon home");
        let stdout_path = home.join("test-daemon.stdout.log");
        let stderr_path = home.join("test-daemon.stderr.log");
        let stdout_file = File::create(&stdout_path).expect("create daemon stdout log");
        let stderr_file = File::create(&stderr_path).expect("create daemon stderr log");
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentcache"));
        command
            .arg("serve")
            .arg("--home")
            .arg(home)
            .arg("--port")
            .arg("0");
        if let Some(config) = config {
            command.arg("--config").arg(config);
        }
        command
            .env_remove("AGENTCACHE_HOME")
            .env_remove("AGENTCACHE_TOKEN")
            .env_remove("AGENTCACHE_URL")
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        let child = command.spawn().expect("spawn agentcache serve");
        let mut daemon = Self {
            child,
            home: home.to_path_buf(),
            stderr_path,
        };
        daemon.wait_ready();
        daemon
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last_error;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("daemon exited early with {status}: {}", self.stderr_text());
            }
            match read_daemon_info(&self.home) {
                Ok(info) => match CacheClient::new(ClientConfig::new(info.url, "")) {
                    Ok(client) => match client.health() {
                        Ok(health) if health.status == "ok" => return,
                        Ok(health) => {
                            last_error = format!("health status {:?}", health.status);
                        }
                        Err(error) => last_error = format!("health error: {error}"),
                    },
                    Err(error) => last_error = format!("client error: {error}"),
                },
                Err(error) => last_error = format!("daemon.json: {error}"),
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!(
                    "daemon did not become ready: {last_error}; stderr: {}",
                    self.stderr_text()
                );
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return None,
            }
        }
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn api_client(home: &Path, token: Option<&str>) -> CacheClient {
    let info = read_daemon_info(home).expect("read daemon.json");
    let resolved = token
        .map(ToOwned::to_owned)
        .or(info.token)
        .unwrap_or_default();
    CacheClient::new(ClientConfig::new(info.url, resolved)).expect("build test client")
}

fn api_get(client: &CacheClient, namespace: &str, key: &str) -> GetState {
    client
        .get(&GetRequestWire::new(namespace, KeySpec::raw(key)))
        .expect("api get")
        .state
}

fn run_cli(
    args: &[&str],
    env_home: Option<&Path>,
    env_token: Option<&str>,
    extra_env: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentcache"));
    command
        .args(args)
        .env_remove("AGENTCACHE_HOME")
        .env_remove("AGENTCACHE_TOKEN")
        .env_remove("AGENTCACHE_URL")
        .stdin(Stdio::null());
    if let Some(home) = env_home {
        command.env("AGENTCACHE_HOME", home);
    }
    if let Some(token) = env_token {
        command.env("AGENTCACHE_TOKEN", token);
    }
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command.output().expect("run agentcache CLI")
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed with {:?}\nstdout: {}\nstderr: {}",
        output.status,
        stdout_text(output),
        stderr_text(output)
    );
}

fn assert_failure(output: &Output, label: &str) {
    assert!(
        !output.status.success(),
        "{label} unexpectedly succeeded\nstdout: {}\nstderr: {}",
        stdout_text(output),
        stderr_text(output)
    );
}

fn combined_output(output: &Output) -> String {
    format!("{}\n{}", stdout_text(output), stderr_text(output))
}

#[test]
fn cli_set_get_delete_roundtrip() {
    let temp = TempDir::new("roundtrip");
    let home = temp.path().join("home");
    let mut daemon = TestDaemon::start(&home, None);
    let home_s = home.to_string_lossy().into_owned();
    let ns = "cli:roundtrip";
    let text = "cli-value-héllo 世界";

    let output = run_cli(
        &[
            "set",
            ns,
            "k1",
            "--value",
            text,
            "--content-type",
            "text/plain",
            "--ttl-ms",
            "60000",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set --value");
    assert!(!stdout_text(&output).trim().is_empty());

    let client = api_client(&home, None);
    let got = client
        .get(&GetRequestWire::new(ns, KeySpec::raw("k1")))
        .expect("api get after CLI set");
    assert_eq!(got.state, GetState::Fresh);
    let entry = got.entry.expect("entry");
    assert_eq!(entry.decode_value().unwrap(), text.as_bytes());
    assert_eq!(entry.content_type, "text/plain");

    let output = run_cli(&["get", ns, "k1"], Some(&home), None, &[]);
    assert_success(&output, "get text");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{text}\n")
    );

    let output = run_cli(&["get", ns, "k1", "--json"], Some(&home), None, &[]);
    assert_success(&output, "get --json");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid get JSON");
    assert_eq!(parsed["state"], "fresh");
    let encoded = parsed["entry"]["value"].as_str().expect("entry value");
    assert_eq!(decode_base64(encoded).unwrap(), text.as_bytes());

    // --home after the subcommand and before the subcommand both work.
    let output = run_cli(
        &["stats", "--home", home_s.as_str(), "--json"],
        None,
        None,
        &[],
    );
    assert_success(&output, "stats --home after subcommand");
    let stats: Value = serde_json::from_slice(&output.stdout).expect("valid stats JSON");
    for part in ["core", "disk", "server"] {
        assert!(
            stats.get(part).is_some_and(Value::is_object),
            "stats missing {part}: {stats}"
        );
    }
    assert_eq!(stats["disk"]["engine"], "sqlite");

    let output = run_cli(
        &["--home", home_s.as_str(), "stats", "--json"],
        None,
        None,
        &[],
    );
    assert_success(&output, "stats --home before subcommand");

    let output = run_cli(&["delete", ns, "k1"], Some(&home), None, &[]);
    assert_success(&output, "delete");
    assert!(!stdout_text(&output).trim().is_empty());
    assert_eq!(api_get(&client, ns, "k1"), GetState::Miss);

    let output = run_cli(&["get", ns, "k1"], Some(&home), None, &[]);
    assert_success(&output, "get miss");
    assert!(stdout_text(&output).to_lowercase().contains("miss"));

    // Binary file upload and non-UTF-8 get output fall back to base64.
    let blob = b"\x00\x01cli-file-bytes\xff\xfe\x80";
    let blob_path = temp.path().join("input.bin");
    fs::write(&blob_path, blob).unwrap();
    let blob_s = blob_path.to_string_lossy().into_owned();
    let output = run_cli(
        &[
            "set",
            ns,
            "k-file",
            "--file",
            blob_s.as_str(),
            "--content-type",
            "application/octet-stream",
            "--ttl-ms",
            "30000",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set --file");
    let got = client
        .get(&GetRequestWire::new(ns, KeySpec::raw("k-file")))
        .expect("api get after file set");
    assert_eq!(got.state, GetState::Fresh);
    assert_eq!(got.entry.expect("entry").decode_value().unwrap(), blob);

    let output = run_cli(&["get", ns, "k-file"], Some(&home), None, &[]);
    assert_success(&output, "get binary");
    assert_eq!(decode_base64(stdout_text(&output).trim()).unwrap(), blob);

    let output = run_cli(&["set", ns, "k-bad"], Some(&home), None, &[]);
    assert_failure(&output, "set without --value or --file");
    assert!(!combined_output(&output).trim().is_empty());

    let output = run_cli(
        &[
            "set",
            ns,
            "k-both",
            "--value",
            "x",
            "--file",
            blob_s.as_str(),
        ],
        Some(&home),
        None,
        &[],
    );
    assert_failure(&output, "set with both --value and --file");
    assert!(!combined_output(&output).trim().is_empty());

    let output = run_cli(&["stop"], Some(&home), None, &[]);
    assert_success(&output, "stop");
    assert!(!stdout_text(&output).trim().is_empty());
    let status = daemon
        .wait_exit(Duration::from_secs(10))
        .expect("daemon exits after stop");
    assert!(status.success());
    assert!(!home.join("daemon.json").exists());
}

#[test]
fn cli_stale_invalidate_erase_and_prune() {
    let temp = TempDir::new("ops");
    let home = temp.path().join("home");
    let _daemon = TestDaemon::start(&home, None);
    let client = api_client(&home, None);
    let ns = "cli:ops";

    let output = run_cli(
        &[
            "set",
            ns,
            "stale",
            "--value",
            "cli-stale-value",
            "--ttl-ms",
            "150",
            "--stale-ms",
            "5000",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set stale entry");
    thread::sleep(Duration::from_millis(250));

    let output = run_cli(&["get", ns, "stale"], Some(&home), None, &[]);
    assert_success(&output, "get inside stale window without --allow-stale");
    assert!(combined_output(&output).to_lowercase().contains("miss"));
    assert!(!stdout_text(&output).contains("cli-stale-value"));

    let output = run_cli(
        &["get", ns, "stale", "--allow-stale"],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "get with --allow-stale");
    assert!(stdout_text(&output).contains("cli-stale-value"));

    let output = run_cli(
        &["get", ns, "stale", "--allow-stale", "--json"],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "get with --allow-stale --json");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid stale JSON");
    assert_eq!(parsed["state"], "stale");
    let encoded = parsed["entry"]["value"].as_str().expect("entry value");
    assert_eq!(decode_base64(encoded).unwrap(), b"cli-stale-value");

    let output = run_cli(
        &[
            "set", ns, "t1", "--value", "t1v", "--ttl-ms", "60000", "--tag", "tagA", "--tag",
            "tagB",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set t1");
    let output = run_cli(
        &[
            "set", ns, "t2", "--value", "t2v", "--ttl-ms", "60000", "--tag", "tagC",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set t2");

    let output = run_cli(&["invalidate", ns, "tagA"], Some(&home), None, &[]);
    assert_success(&output, "invalidate tagA");
    assert!(!stdout_text(&output).trim().is_empty());
    assert_eq!(api_get(&client, ns, "t1"), GetState::Miss);
    assert_eq!(api_get(&client, ns, "t2"), GetState::Fresh);

    let output = run_cli(
        &["invalidate", ns, "tagB", "tagC", "--json"],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "invalidate multiple tags --json");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid invalidate JSON");
    assert!(parsed["generations"]["tagB"].as_u64().is_some());
    assert!(parsed["generations"]["tagC"].as_u64().is_some());
    assert_eq!(api_get(&client, ns, "t2"), GetState::Miss);

    let output = run_cli(
        &[
            "set",
            ns,
            "s1",
            "--value",
            "s1v",
            "--ttl-ms",
            "60000",
            "--subject",
            "subj:1",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set s1");
    let output = run_cli(
        &[
            "set",
            ns,
            "s2",
            "--value",
            "s2v",
            "--ttl-ms",
            "60000",
            "--subject",
            "subj:2",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set s2");
    let output = run_cli(
        &["set", ns, "s3", "--value", "s3v", "--ttl-ms", "60000"],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set s3");

    let output = run_cli(
        &["erase", ns, "--subject", "subj:1"],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "erase --subject");
    assert!(!stdout_text(&output).trim().is_empty());
    assert_eq!(api_get(&client, ns, "s1"), GetState::Miss);
    assert_eq!(api_get(&client, ns, "s2"), GetState::Fresh);

    let output = run_cli(&["erase", ns, "--all"], Some(&home), None, &[]);
    assert_success(&output, "erase --all");
    for key in ["s2", "s3"] {
        assert_eq!(api_get(&client, ns, key), GetState::Miss);
    }

    let output = run_cli(&["erase", ns], Some(&home), None, &[]);
    assert_failure(&output, "erase without selector");
    assert!(!combined_output(&output).trim().is_empty());
    let output = run_cli(
        &["erase", ns, "--all", "--subject", "subj:2"],
        Some(&home),
        None,
        &[],
    );
    assert_failure(&output, "erase with both selectors");
    assert!(!combined_output(&output).trim().is_empty());

    let output = run_cli(
        &[
            "set",
            ns,
            "expired",
            "--value",
            "expired-value",
            "--ttl-ms",
            "150",
            "--persistence",
            "disk",
        ],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "set expired disk entry");
    thread::sleep(Duration::from_millis(250));

    let stats = client.stats().expect("api stats before prune");
    assert!(
        stats.disk.entries >= 1,
        "expected an expired disk entry: {:?}",
        stats.disk
    );

    let output = run_cli(&["prune", "--json"], Some(&home), None, &[]);
    assert_success(&output, "prune --json");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid prune JSON");
    assert!(parsed["erased_entries"]
        .as_u64()
        .is_some_and(|count| count >= 1));

    let stats = client.stats().expect("api stats after prune");
    assert_eq!(stats.disk.entries, 0);

    let output = run_cli(&["prune"], Some(&home), None, &[]);
    assert_success(&output, "second prune");
    assert!(!stdout_text(&output).trim().is_empty());
}

#[test]
fn cli_doctor_stats_env_and_stop() {
    let temp = TempDir::new("doctor");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let home_s = home.to_string_lossy().into_owned();

    let output = run_cli(&["doctor", "--home", home_s.as_str()], None, None, &[]);
    assert_failure(&output, "doctor without a daemon");
    let report = combined_output(&output).to_lowercase();
    for word in ["version", "daemon", "health", "disk", "lock"] {
        assert!(
            report.contains(word),
            "doctor output missing {word}: {report}"
        );
    }
    assert!(report.contains("0.1.0"));

    let output = run_cli(
        &["doctor", "--home", home_s.as_str(), "--json"],
        None,
        None,
        &[],
    );
    assert_failure(&output, "doctor --json without a daemon");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("doctor failure JSON");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["version"], "0.1.0");

    let mut daemon = TestDaemon::start(&home, None);
    let info = read_daemon_info(&home).expect("daemon.json");
    let token = info.token.clone().expect("generated token in daemon.json");

    let output = run_cli(&["doctor", "--home", home_s.as_str()], None, None, &[]);
    assert_success(&output, "doctor with daemon");
    let text = stdout_text(&output);
    let low = text.to_lowercase();
    for word in ["health", "disk", "daemon", "lock"] {
        assert!(low.contains(word), "doctor output missing {word}: {text}");
    }
    assert!(low.contains("lock: held"), "expected lock held: {text}");
    assert!(text.contains("0.1.0"));

    let output = run_cli(
        &["doctor", "--home", home_s.as_str(), "--json"],
        None,
        None,
        &[],
    );
    assert_success(&output, "doctor --json with daemon");
    let report: Value = serde_json::from_slice(&output.stdout).expect("doctor JSON");
    assert_eq!(report["ok"], true);
    assert_eq!(report["health"]["ok"], true);
    assert_eq!(report["daemon"]["running"], true);
    assert_eq!(report["lock"]["state"], "held");
    assert_eq!(report["disk"]["ok"], true);
    assert_eq!(report["version"], "0.1.0");
    assert_eq!(report["home"], home_s);

    let wrong_token = "0".repeat(64);
    let output = run_cli(
        &["stats", "--home", home_s.as_str(), "--json"],
        None,
        Some(&wrong_token),
        &[],
    );
    assert_failure(&output, "stats with wrong token");
    let combined = combined_output(&output);
    let low = combined.to_lowercase();
    assert!(
        low.contains("unauthorized") || low.contains("401"),
        "expected unauthorized error: {combined}"
    );
    assert!(!combined.contains(&token), "real token leaked: {combined}");
    assert!(
        !combined.contains(&wrong_token),
        "supplied token leaked: {combined}"
    );

    let output = run_cli(
        &[
            "--token",
            wrong_token.as_str(),
            "stats",
            "--home",
            home_s.as_str(),
            "--json",
        ],
        None,
        None,
        &[],
    );
    assert_failure(&output, "stats with --token before subcommand");
    assert!(!combined_output(&output).contains(&token));

    // AGENTCACHE_URL + AGENTCACHE_TOKEN work without a discovery file.
    let empty_home = temp.path().join("no-daemon");
    fs::create_dir_all(&empty_home).unwrap();
    let empty_home_s = empty_home.to_string_lossy().into_owned();
    let output = run_cli(
        &["stats", "--home", empty_home_s.as_str(), "--json"],
        None,
        None,
        &[
            ("AGENTCACHE_URL", info.url.as_str()),
            ("AGENTCACHE_TOKEN", token.as_str()),
        ],
    );
    assert_success(&output, "stats with AGENTCACHE_URL");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("stats JSON");
    assert_eq!(parsed["disk"]["engine"], "sqlite");

    let output = run_cli(&["stop", "--token", &wrong_token], Some(&home), None, &[]);
    assert_failure(&output, "stop with wrong token against live daemon");
    assert!(daemon.is_running(), "wrong-token stop must not stop daemon");

    let output = run_cli(&["stop"], Some(&home), None, &[]);
    assert_success(&output, "stop");
    assert!(!stdout_text(&output).trim().is_empty());
    let status = daemon
        .wait_exit(Duration::from_secs(10))
        .expect("daemon exits after stop");
    assert!(status.success());
    assert!(!home.join("daemon.json").exists());
    assert!(!daemon.is_running());

    let output = run_cli(
        &["doctor", "--home", home_s.as_str(), "--json"],
        None,
        None,
        &[],
    );
    assert_failure(&output, "doctor after stop");
    let report: Value = serde_json::from_slice(&output.stdout).expect("doctor JSON after stop");
    assert_eq!(report["lock"]["state"], "free");
    assert_eq!(report["daemon"]["running"], false);
    assert_eq!(report["ok"], false);

    let output = run_cli(&["stop"], Some(&home), None, &[]);
    assert_success(&output, "idempotent stop without a running daemon");
    assert!(
        stdout_text(&output).contains("daemon not running"),
        "expected 'daemon not running' on stdout: {}",
        stdout_text(&output)
    );

    // Stale daemon.json pointing to the now-closed port also stops idempotently.
    write_daemon_info_atomic(&home, &info).expect("restore stale daemon.json");
    let output = run_cli(&["stop"], Some(&home), None, &[]);
    assert_success(&output, "idempotent stop with stale daemon.json");
    assert!(stdout_text(&output).contains("daemon not running"));
}

#[test]
fn cli_stop_requires_admin_token_for_config_daemon() {
    let temp = TempDir::new("config-stop");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let home_s = home.to_string_lossy().into_owned();
    let admin_token = "ab".repeat(32);
    let config_path = temp.path().join("config.json");
    let config = serde_json::json!({
        "principals": [{
            "name": "admin",
            "token": admin_token,
            "namespaces": ["*"],
            "admin": true
        }]
    });
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let mut daemon = TestDaemon::start(&home, Some(&config_path));
    let info = read_daemon_info(&home).expect("daemon.json");
    assert!(
        info.token.is_none(),
        "config mode daemon.json must omit token"
    );

    let output = run_cli(&["stop"], Some(&home), None, &[]);
    assert_failure(&output, "stop without token against config daemon");
    assert!(
        daemon.is_running(),
        "daemon must keep running after failed stop"
    );
    assert!(home.join("daemon.json").exists());

    let output = run_cli(&["doctor", "--home", home_s.as_str()], None, None, &[]);
    assert_success(&output, "doctor against config daemon");

    let output = run_cli(
        &["stop", "--token", admin_token.as_str()],
        Some(&home),
        None,
        &[],
    );
    assert_success(&output, "stop with admin token");
    assert!(!stdout_text(&output).trim().is_empty());
    let status = daemon
        .wait_exit(Duration::from_secs(10))
        .expect("daemon exits after admin stop");
    assert!(status.success());
    assert!(!home.join("daemon.json").exists());
}

#[test]
fn cli_bench_json_and_text_output() {
    let temp = TempDir::new("bench");
    let home = temp.path().join("bench-home");
    let home_s = home.to_string_lossy().into_owned();

    let output = run_cli(
        &[
            "bench",
            "--home",
            home_s.as_str(),
            "--iterations",
            "10",
            "--json",
        ],
        None,
        None,
        &[],
    );
    assert_success(&output, "bench --json");
    let report: Value = serde_json::from_slice(&output.stdout).expect("bench JSON report");
    let benchmarks = report["benchmarks"].as_object().expect("benchmarks object");
    for name in ["l1_hits", "disk_reads", "disk_writes"] {
        let item = benchmarks
            .get(name)
            .unwrap_or_else(|| panic!("missing benchmark {name}: {report}"));
        assert!(
            item["count"].as_u64().is_some_and(|count| count >= 1),
            "{name} count invalid: {item}"
        );
        assert!(
            item["ops_per_sec"]
                .as_f64()
                .is_some_and(|value| value > 0.0),
            "{name} ops_per_sec invalid: {item}"
        );
        for field in ["p50_us", "p95_us", "p99_us"] {
            assert!(
                item[field].as_f64().is_some(),
                "{name} {field} missing: {item}"
            );
        }
    }
    let flight = &report["single_flight"];
    assert_eq!(flight["threads"], 32);
    assert_eq!(flight["loader_runs"], 1);
    assert!(
        flight["elapsed_ms"]
            .as_f64()
            .is_some_and(|value| value > 0.0),
        "single_flight elapsed_ms invalid: {flight}"
    );

    let leftovers: Vec<_> = fs::read_dir(&home)
        .expect("bench home exists")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    assert!(
        leftovers.is_empty(),
        "bench left temporary files behind: {leftovers:?}"
    );

    let output = run_cli(
        &["bench", "--home", home_s.as_str(), "--iterations", "5"],
        None,
        None,
        &[],
    );
    assert_success(&output, "bench text mode");
    let text = stdout_text(&output);
    for needle in [
        "l1_hits",
        "disk_reads",
        "disk_writes",
        "single_flight",
        "ops/sec",
    ] {
        assert!(text.contains(needle), "bench text missing {needle}: {text}");
    }

    let output = run_cli(&["bench", "--iterations", "0"], None, None, &[]);
    assert_failure(&output, "bench with zero iterations");
    assert!(!stderr_text(&output).trim().is_empty());
}

fn run_mcp_until_eof(args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agentcache"));
    command
        .arg("mcp")
        .args(args)
        .env_remove("AGENTCACHE_HOME")
        .env_remove("AGENTCACHE_TOKEN")
        .env_remove("AGENTCACHE_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command.output().expect("run agentcache mcp")
}

struct AutoDaemonCleanup {
    home: PathBuf,
    token: String,
}

impl Drop for AutoDaemonCleanup {
    fn drop(&mut self) {
        let home_s = self.home.to_string_lossy().into_owned();
        let _ = run_cli(
            &[
                "stop",
                "--home",
                home_s.as_str(),
                "--token",
                self.token.as_str(),
            ],
            None,
            None,
            &[],
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline && self.home.join("daemon.json").exists() {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn cli_url_flag_positions_env_override_and_mcp_env_mode() {
    let temp = TempDir::new("url-flag");
    let home = temp.path().join("home");
    let _daemon = TestDaemon::start(&home, None);
    let info = read_daemon_info(&home).expect("daemon.json");
    let token = info.token.clone().expect("generated token");

    let empty_home = temp.path().join("empty-home");
    fs::create_dir_all(&empty_home).unwrap();

    let output = run_cli(
        &[
            "--url",
            info.url.as_str(),
            "--token",
            token.as_str(),
            "set",
            "app",
            "k-url",
            "--value",
            "via-url",
        ],
        Some(&empty_home),
        None,
        &[],
    );
    assert_success(&output, "--url --token before subcommand");

    let output = run_cli(
        &[
            "get",
            "app",
            "k-url",
            "--url",
            info.url.as_str(),
            "--token",
            token.as_str(),
            "--json",
        ],
        Some(&empty_home),
        None,
        &[
            ("AGENTCACHE_URL", "http://127.0.0.1:1"),
            ("AGENTCACHE_TOKEN", "wrong-env-token"),
        ],
    );
    assert_success(&output, "explicit --url/--token beat env vars");
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("get JSON");
    assert_eq!(parsed["state"], "fresh");
    assert_eq!(
        decode_base64(parsed["entry"]["value"].as_str().unwrap()).unwrap(),
        b"via-url"
    );

    // --url without a token never borrows a token from another origin's daemon.json.
    let output = run_cli(
        &["stats", "--url", info.url.as_str(), "--json"],
        Some(&empty_home),
        None,
        &[],
    );
    assert_failure(&output, "--url without token and no matching daemon.json");

    // Global --url works on `mcp` too, and mcp accepts --config and --home.
    let output = run_cli(&["mcp", "--help"], None, None, &[]);
    assert_success(&output, "mcp --help");
    let help = stdout_text(&output);
    assert!(help.contains("--config"), "{help}");
    assert!(help.contains("--url"), "{help}");

    // Ambient AGENTCACHE_URL selects explicit URL mode when --home is omitted,
    // even when AGENTCACHE_HOME points at an unused home directory.
    let ambient_home = temp.path().join("ambient-home-unused");
    fs::create_dir_all(&ambient_home).unwrap();
    let ambient_home_s = ambient_home.to_string_lossy().into_owned();
    let output = run_mcp_until_eof(
        &[],
        &[
            ("AGENTCACHE_URL", info.url.as_str()),
            ("AGENTCACHE_TOKEN", token.as_str()),
            ("AGENTCACHE_HOME", ambient_home_s.as_str()),
        ],
    );
    assert_success(&output, "mcp with ambient AGENTCACHE_URL");
    assert!(!ambient_home.join("daemon.json").exists());
    assert!(!ambient_home.join("daemon-auto.log").exists());
}

#[test]
fn cli_mcp_config_is_forwarded_to_auto_start() {
    let temp = TempDir::new("mcp-config");
    let mcp_home = temp.path().join("mcp-home");
    fs::create_dir_all(&mcp_home).unwrap();
    let admin_token = "cli-mcp-admin-token-0123456789abcdef";
    // Put the config at <home>/config.json so both explicit --config and later
    // recorded/home-config discovery can find it.
    let config_path = mcp_home.join("config.json");
    let config = serde_json::json!({
        "port": 0,
        "limits": {"max_ttl_ms": 123_456},
        "principals": [{
            "name": "admin",
            "token": admin_token,
            "namespaces": ["*"],
            "admin": true
        }]
    });
    fs::write(&config_path, serde_json::to_vec(&config).unwrap()).unwrap();

    let _cleanup = AutoDaemonCleanup {
        home: mcp_home.clone(),
        token: admin_token.to_string(),
    };
    let mcp_home_s = mcp_home.to_string_lossy().into_owned();
    let config_s = config_path.to_string_lossy().into_owned();
    let output = run_mcp_until_eof(
        &["--home", mcp_home_s.as_str(), "--config", config_s.as_str()],
        &[("AGENTCACHE_TOKEN", admin_token)],
    );
    assert_success(&output, "mcp --config auto-start");

    let info = read_daemon_info(&mcp_home).expect("auto-started daemon.json");
    assert!(info.token.is_none(), "config daemon.json omits token");
    let client = api_client(&mcp_home, Some(admin_token));
    client
        .set(&SetRequestWire::new(
            "app",
            KeySpec::raw("within-limit"),
            b"ok",
            60_000,
        ))
        .expect("ttl within configured max");
    assert!(
        client
            .set(&SetRequestWire::new(
                "app",
                KeySpec::raw("over-limit"),
                b"no",
                500_000,
            ))
            .is_err(),
        "config max_ttl_ms must be enforced on MCP-auto-started daemon"
    );
}

#[test]
fn cli_doctor_reports_free_lock_for_stale_discovery() {
    let temp = TempDir::new("doctor-stale-lock");
    let home_a = temp.path().join("home-a");
    let _daemon_a = TestDaemon::start(&home_a, None);
    let info_a = read_daemon_info(&home_a).expect("home A daemon.json");

    let home_b = temp.path().join("home-b");
    fs::create_dir_all(home_b.join("cache")).unwrap();
    fs::write(home_b.join("daemon.lock"), b"").unwrap();
    write_daemon_info_atomic(&home_b, &info_a).expect("stale discovery in home B");

    let home_b_forward = home_b.to_string_lossy().replace('\\', "/");
    let output = run_cli(
        &["doctor", "--home", home_b_forward.as_str(), "--json"],
        None,
        None,
        &[],
    );
    assert_failure(&output, "doctor on stale home with unlocked lock");
    let report: Value = serde_json::from_slice(&output.stdout).expect("doctor JSON");
    assert_eq!(report["health"]["ok"], true, "other daemon health answers");
    assert_eq!(report["lock"]["state"], "free");
    assert_eq!(report["daemon"]["running"], false);
    assert_eq!(report["daemon"]["pid"], info_a.pid);
    assert_eq!(report["ok"], false);
    let lock_path = report["lock"]["path"].as_str().unwrap();
    assert!(lock_path.ends_with("daemon.lock"), "{lock_path}");
    #[cfg(windows)]
    {
        assert!(
            !lock_path.contains('/'),
            "mixed path separators: {lock_path}"
        );
        assert!(
            !report["home"].as_str().unwrap().contains('/'),
            "mixed home path separators: {report}"
        );
    }
}
