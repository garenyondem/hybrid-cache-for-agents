//! Daemon discovery file (`<home>/daemon.json`) and home resolution helpers.

use std::env;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::constants::{
    DAEMON_INFO_FILE_NAME, DEFAULT_AGENTCACHE_HOME_DIR, ENV_HOME, PROTOCOL_VERSION,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

/// Contents of `<home>/daemon.json`.
///
/// The file uses `snake_case` field names. Unknown fields are ignored when
/// reading, and `token` is omitted from the output when it is `None`.
/// `Debug` redacts `token`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    /// Wire protocol version; `1` for v0.1.
    #[serde(default = "default_protocol_version")]
    pub version: u32,
    /// Base URL of the daemon, for example `http://127.0.0.1:41234`.
    pub url: String,
    /// TCP port the daemon listens on.
    pub port: u16,
    /// Process identifier of the daemon.
    pub pid: u32,
    /// Bearer token in generated-token mode; `None` when tokens come from config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Daemon start time in milliseconds since the Unix epoch.
    pub started_at_ms: u64,
    /// Absolute path of the cache directory.
    pub cache_dir: String,
}

impl fmt::Debug for DaemonInfo {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonInfo")
            .field("version", &self.version)
            .field("url", &self.url)
            .field("port", &self.port)
            .field("pid", &self.pid)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("started_at_ms", &self.started_at_ms)
            .field("cache_dir", &self.cache_dir)
            .finish()
    }
}

impl DaemonInfo {
    /// Creates discovery information with [`PROTOCOL_VERSION`].
    pub fn new(
        url: impl Into<String>,
        port: u16,
        pid: u32,
        token: Option<String>,
        started_at_ms: u64,
        cache_dir: impl Into<String>,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            url: url.into(),
            port,
            pid,
            token,
            started_at_ms,
            cache_dir: cache_dir.into(),
        }
    }
}

/// Returns the current Unix time in milliseconds, or `0` if the clock is before
/// the Unix epoch.
pub fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Resolves the AgentCache home directory.
///
/// Precedence: non-empty `AGENTCACHE_HOME`, then the user home directory plus
/// `.agentcache`. The user home directory is `USERPROFILE` on Windows (falling
/// back to `HOME`) and `HOME` on other platforms (falling back to
/// `USERPROFILE`). If no variable is set, the relative path `.agentcache` is
/// returned.
pub fn default_home() -> PathBuf {
    if let Some(home) = env_non_empty(ENV_HOME) {
        return PathBuf::from(home);
    }
    #[cfg(windows)]
    let user_home = env_non_empty("USERPROFILE").or_else(|| env_non_empty("HOME"));
    #[cfg(not(windows))]
    let user_home = env_non_empty("HOME").or_else(|| env_non_empty("USERPROFILE"));
    match user_home {
        Some(home) => PathBuf::from(home).join(DEFAULT_AGENTCACHE_HOME_DIR),
        None => PathBuf::from(DEFAULT_AGENTCACHE_HOME_DIR),
    }
}

fn env_non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

/// Returns the discovery file path for `home`: `<home>/daemon.json`.
pub fn daemon_info_path(home: &Path) -> PathBuf {
    home.join(DAEMON_INFO_FILE_NAME)
}

/// Reads and parses `<home>/daemon.json`.
///
/// A missing file returns an error with [`io::ErrorKind::NotFound`]. Invalid
/// UTF-8 or JSON returns [`io::ErrorKind::InvalidData`].
pub fn read_daemon_info(home: &Path) -> io::Result<DaemonInfo> {
    let path = daemon_info_path(home);
    let bytes = fs::read(&path)?;
    let text = String::from_utf8(bytes).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid UTF-8: {error}", path.display()),
        )
    })?;
    serde_json::from_str(&text).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not valid daemon info JSON: {error}", path.display()),
        )
    })
}

/// Writes `<home>/daemon.json` atomically.
///
/// The function creates `home` if necessary. It writes a temporary file in the
/// same directory and renames it over `daemon.json`. On Unix, the temporary
/// file is created with mode `0600` so other users cannot read the token.
pub fn write_daemon_info_atomic(home: &Path, info: &DaemonInfo) -> io::Result<()> {
    fs::create_dir_all(home)?;
    let path = daemon_info_path(home);
    let mut bytes = serde_json::to_vec_pretty(info)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');

    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = home.join(format!(
        ".{DAEMON_INFO_FILE_NAME}.{}.{}.tmp",
        std::process::id(),
        counter
    ));

    let result = (|| -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, &path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    } else {
        #[cfg(unix)]
        {
            // Best-effort directory sync so the rename survives a crash.
            if let Ok(directory) = fs::File::open(home) {
                let _ = directory.sync_all();
            }
        }
    }
    result
}

/// Removes `<home>/daemon.json`.
///
/// A missing file is not an error, so shutdown paths can call this repeatedly.
pub fn remove_daemon_info(home: &Path) -> io::Result<()> {
    match fs::remove_file(daemon_info_path(home)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(label: &str) -> PathBuf {
        let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        env::temp_dir().join(format!(
            "agentcache-protocol-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn daemon_info_uses_snake_case_and_omits_missing_token() {
        let info = DaemonInfo::new(
            "http://127.0.0.1:41234",
            41234,
            99,
            Some("secret".to_string()),
            unix_time_ms(),
            "/tmp/cache",
        );
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["version"], 1);
        assert_eq!(value["url"], "http://127.0.0.1:41234");
        assert_eq!(value["port"], 41234);
        assert_eq!(value["pid"], 99);
        assert_eq!(value["token"], "secret");
        assert_eq!(value["started_at_ms"], info.started_at_ms);
        assert_eq!(value["cache_dir"], "/tmp/cache");

        let mut without_token = info.clone();
        without_token.token = None;
        let value = serde_json::to_value(&without_token).unwrap();
        assert!(value.get("token").is_none());

        let mut with_unknown = value;
        with_unknown["future_field"] = serde_json::json!(true);
        let parsed: DaemonInfo = serde_json::from_value(with_unknown).unwrap();
        assert_eq!(parsed, without_token);

        let mut missing_version = serde_json::to_value(&without_token).unwrap();
        missing_version.as_object_mut().unwrap().remove("version");
        let parsed: DaemonInfo = serde_json::from_value(missing_version).unwrap();
        assert_eq!(parsed.version, PROTOCOL_VERSION);
    }

    #[test]
    fn debug_redacts_token_but_keeps_serialization_and_equality() {
        let secret = "secret-admin-token-abcdef0123456789";
        let info = DaemonInfo::new(
            "http://127.0.0.1:12345",
            12345,
            4242,
            Some(secret.to_string()),
            1_700_000_000_000,
            "/tmp/cache",
        );
        let debug = format!("{info:?}");
        assert!(!debug.contains(secret), "token leaked in Debug: {debug}");
        assert!(debug.contains("<redacted>"), "missing redaction: {debug}");

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains(secret), "serialization must keep token");
        let parsed: DaemonInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, info);

        let without_token = DaemonInfo {
            token: None,
            ..info
        };
        assert_eq!(without_token.token, None);
        assert!(format!("{without_token:?}").contains("token: None"));
    }

    #[test]
    fn atomic_write_read_and_remove_round_trip() {
        let home = temp_home("roundtrip");
        let _ = fs::remove_dir_all(&home);
        assert_eq!(daemon_info_path(&home), home.join("daemon.json"));

        let info = DaemonInfo::new(
            "http://127.0.0.1:1234",
            1234,
            42,
            Some("tok".to_string()),
            777,
            home.join("cache").to_string_lossy(),
        );
        write_daemon_info_atomic(&home, &info).unwrap();
        assert_eq!(read_daemon_info(&home).unwrap(), info);

        // No temporary files remain.
        let leftovers: Vec<_> = fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());

        // Overwrite replaces the old contents atomically.
        let mut updated = info.clone();
        updated.port = 5678;
        updated.url = "http://127.0.0.1:5678".to_string();
        write_daemon_info_atomic(&home, &updated).unwrap();
        assert_eq!(read_daemon_info(&home).unwrap(), updated);

        remove_daemon_info(&home).unwrap();
        remove_daemon_info(&home).unwrap();
        assert_eq!(
            read_daemon_info(&home).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn corrupt_discovery_file_is_invalid_data() {
        let home = temp_home("corrupt");
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        fs::write(daemon_info_path(&home), b"{not json").unwrap();
        assert_eq!(
            read_daemon_info(&home).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(daemon_info_path(&home), b"[]").unwrap();
        assert_eq!(
            read_daemon_info(&home).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_file_permissions_are_restrictive_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let home = temp_home("perms");
        let _ = fs::remove_dir_all(&home);
        let info = DaemonInfo::new(
            "http://127.0.0.1:1",
            1,
            1,
            Some("secret".to_string()),
            1,
            home.to_string_lossy(),
        );
        write_daemon_info_atomic(&home, &info).unwrap();
        let mode = fs::metadata(daemon_info_path(&home))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(&home);
    }
}
