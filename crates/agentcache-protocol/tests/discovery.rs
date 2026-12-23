use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;

use agentcache_protocol::{daemon_info_path, default_home, read_daemon_info, DaemonInfo, ENV_HOME};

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

#[test]
fn default_home_follows_environment_precedence() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let explicit = env::temp_dir().join("agentcache-home-explicit");
    let home = env::temp_dir().join("agentcache-home-posix");
    let profile = env::temp_dir().join("agentcache-home-profile");
    let guard = EnvGuard::new(&[ENV_HOME, "HOME", "USERPROFILE"]);

    guard.set(ENV_HOME, Some(explicit.to_str().unwrap()));
    guard.set("HOME", Some("/ignored/home"));
    guard.set("USERPROFILE", Some("/ignored/profile"));
    assert_eq!(default_home(), explicit);

    // An empty AGENTCACHE_HOME falls back to the user home directory. When
    // both variables are set, the platform-native one wins.
    guard.set(ENV_HOME, Some(""));
    guard.set("HOME", Some(home.to_str().unwrap()));
    guard.set("USERPROFILE", Some(profile.to_str().unwrap()));
    #[cfg(windows)]
    let (primary, fallback) = (profile.clone(), home.clone());
    #[cfg(not(windows))]
    let (primary, fallback) = (home.clone(), profile.clone());
    assert_eq!(default_home(), primary.join(".agentcache"));

    // Missing the platform-native variable falls back to the other one.
    #[cfg(windows)]
    guard.set("USERPROFILE", None);
    #[cfg(not(windows))]
    guard.set("HOME", None);
    assert_eq!(default_home(), fallback.join(".agentcache"));

    // Without any home variable, a relative default is used.
    guard.set("HOME", None);
    guard.set("USERPROFILE", None);
    assert_eq!(default_home(), PathBuf::from(".agentcache"));
}

#[test]
fn daemon_info_path_is_under_home() {
    let home = env::temp_dir().join("agentcache-home-path-check");
    assert_eq!(daemon_info_path(&home), home.join("daemon.json"));
    assert_eq!(
        read_daemon_info(&home).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn daemon_info_deserializes_generated_and_config_shapes() {
    let generated: DaemonInfo = serde_json::from_str(
        r#"{
            "version": 1,
            "url": "http://127.0.0.1:40000",
            "port": 40000,
            "pid": 123,
            "token": "abcdef",
            "started_at_ms": 1700000000000,
            "cache_dir": "/home/u/.agentcache/cache"
        }"#,
    )
    .unwrap();
    assert_eq!(generated.token.as_deref(), Some("abcdef"));
    assert_eq!(generated.port, 40000);

    let config: DaemonInfo = serde_json::from_str(
        r#"{
            "version": 1,
            "url": "http://127.0.0.1:40001",
            "port": 40001,
            "pid": 124,
            "started_at_ms": 1700000000001,
            "cache_dir": "/home/u/.agentcache/cache",
            "extra_unknown": {"ignored": true}
        }"#,
    )
    .unwrap();
    assert_eq!(config.token, None);
    assert_eq!(config.version, 1);
}
