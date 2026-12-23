//! Daemon selection, discovery, and auto-start for the MCP server.
//!
//! Connection precedence:
//!
//! 1. `options.url` is always explicit. Ambient `AGENTCACHE_URL` is explicit
//!    only when `options.home` is `None`. Explicit mode never auto-starts and
//!    builds `CacheClient::new` with `options.token` or `AGENTCACHE_TOKEN`.
//! 2. Otherwise home mode reads `<home>/daemon.json` directly (never via
//!    `CacheClient::discover`, so `AGENTCACHE_URL` is ignored) and checks
//!    `/health` plus an authenticated `POST /v1/get` read probe.
//! 3. Only when `/health` fails on the recorded URL (or `daemon.json` is absent)
//!    does auto-start spawn `<binary> serve --home <home>` with a resolved
//!    `--config`, redirect output to `<home>/daemon-auto.log`, and poll for up
//!    to 10 seconds, tolerating early child exit from concurrent starters.

// Windows child processes inherit inheritable standard handles even when
// their own standard streams are redirected. The MCP server's stdout is a
// pipe owned by the host, so passing it to a long-lived auto-started daemon
// would keep that pipe open after the MCP process exits. Clear the inherit
// flag on this process's standard handles only while spawning the daemon.
#[cfg(windows)]
#[allow(unsafe_code)]
mod win_handle_inheritance {
    use std::ffi::c_void;

    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5;
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn GetHandleInformation(h_object: *mut c_void, lpdw_flags: *mut u32) -> i32;
        fn SetHandleInformation(h_object: *mut c_void, dw_mask: u32, dw_flags: u32) -> i32;
    }

    /// Temporarily clears `HANDLE_FLAG_INHERIT` on stdin, stdout, and stderr.
    pub(crate) struct StdHandleInheritGuard {
        saved: Vec<(u32, u32)>,
    }

    impl StdHandleInheritGuard {
        pub(crate) fn disable() -> Self {
            let mut saved = Vec::new();
            for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: These Win32 calls only query and update the inherit
                // flag on this process's existing standard handles. Invalid or
                // absent handles are skipped, and saved flags are restored on
                // drop.
                unsafe {
                    let handle = GetStdHandle(std_id);
                    if handle.is_null() || handle as isize == -1 {
                        continue;
                    }
                    let mut flags = 0u32;
                    if GetHandleInformation(handle, &mut flags) == 0 {
                        continue;
                    }
                    if flags & HANDLE_FLAG_INHERIT != 0
                        && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) != 0
                    {
                        saved.push((std_id, flags));
                    }
                }
            }
            Self { saved }
        }
    }

    impl Drop for StdHandleInheritGuard {
        fn drop(&mut self) {
            for (std_id, flags) in &self.saved {
                // SAFETY: Restores the inherit flag recorded by `disable` on
                // the same standard handle. Failure is ignored during unwind.
                unsafe {
                    let handle = GetStdHandle(*std_id);
                    if !handle.is_null() && handle as isize != -1 {
                        SetHandleInformation(
                            handle,
                            HANDLE_FLAG_INHERIT,
                            flags & HANDLE_FLAG_INHERIT,
                        );
                    }
                }
            }
        }
    }
}

use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use agentcache_client::{CacheClient, ClientConfig, ClientError};
use agentcache_protocol::{
    daemon_info_path, default_home, read_daemon_info, remove_daemon_info, GetRequestWire, KeySpec,
    ENV_TOKEN, ENV_URL,
};
use serde::Deserialize;

use crate::{McpError, McpOptions};

/// File name of the auto-start daemon log inside the AgentCache home.
pub(crate) const AUTO_START_LOG_NAME: &str = "daemon-auto.log";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(75);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Outcome of checking `<home>/daemon.json` without touching `AGENTCACHE_URL`.
enum HomeConnection {
    /// Healthy daemon and an authenticated read succeeded.
    Ready(CacheClient),
    /// `/health` returned ok, so a daemon is running and must never be replaced.
    HealthyFailure { message: String, auth: bool },
    /// No `/health` ok response on the recorded URL; auto-start may proceed.
    Unavailable(String),
}

#[derive(Deserialize)]
struct DaemonMode {
    #[serde(default)]
    config_path: Option<PathBuf>,
    #[serde(default)]
    encryption_enabled: bool,
}

/// Resolves a usable [`CacheClient`] from `options`, auto-starting a local
/// daemon when no explicit URL is given and no healthy daemon is running.
pub(crate) fn resolve_client(options: &McpOptions) -> Result<CacheClient, McpError> {
    let token_override = non_empty(options.token.clone()).or_else(|| env_non_empty(ENV_TOKEN));
    let explicit_url = match options.url.as_deref() {
        Some(url) => Some(url.to_string()),
        None if options.home.is_none() => env_non_empty(ENV_URL),
        None => None,
    };
    if let Some(url) = explicit_url.as_deref() {
        return connect_explicit_url(url, token_override.as_deref());
    }

    let home = options.home.clone().unwrap_or_else(default_home);
    // In home mode only explicit `--token` overrides the home's own
    // `daemon.json` token; ambient `AGENTCACHE_TOKEN` is the fallback for
    // config-mode homes where `daemon.json` carries no token.
    let home_explicit_token = non_empty(options.token.clone());
    match check_home(&home, home_explicit_token.as_deref()) {
        HomeConnection::Ready(client) => Ok(client),
        HomeConnection::HealthyFailure { message, .. } => Err(McpError::new(message)),
        HomeConnection::Unavailable(_) => auto_start_daemon(
            &home,
            options.binary_path.as_deref(),
            home_explicit_token.as_deref(),
            options.config.as_deref(),
        ),
    }
}

fn connect_explicit_url(url: &str, token: Option<&str>) -> Result<CacheClient, McpError> {
    if url.is_empty() {
        return Err(McpError::new("explicit daemon URL must not be empty"));
    }
    let token = token.ok_or_else(|| {
        McpError::new(format!(
            "an explicit daemon URL requires a token; pass --token or set {ENV_TOKEN}"
        ))
    })?;
    CacheClient::new(ClientConfig::new(url, token))
        .map_err(|error| McpError::new(format!("invalid daemon connection settings: {error}")))
}

fn check_home(home: &Path, token_override: Option<&str>) -> HomeConnection {
    let info = match read_daemon_info(home) {
        Ok(info) => info,
        Err(error) => {
            return HomeConnection::Unavailable(format!(
                "cannot read daemon discovery file {}: {error}",
                daemon_info_path(home).display()
            ));
        }
    };
    let token = non_empty(token_override.map(ToOwned::to_owned))
        .or_else(|| non_empty(info.token.clone()))
        .or_else(|| env_non_empty(ENV_TOKEN));
    let probe_client = match CacheClient::new(
        ClientConfig::new(&info.url, token.clone().unwrap_or_default()).with_timeout(PROBE_TIMEOUT),
    ) {
        Ok(client) => client,
        Err(error) => {
            return HomeConnection::Unavailable(format!(
                "invalid daemon URL in {}: {error}",
                daemon_info_path(home).display()
            ));
        }
    };

    match probe_client.health() {
        Ok(health) if health.status == "ok" => {}
        Ok(health) => {
            return HomeConnection::Unavailable(format!(
                "daemon health check returned status {:?}",
                health.status
            ));
        }
        Err(error) => {
            return HomeConnection::Unavailable(format!("daemon health check failed: {error}"));
        }
    }

    // `/health` is ok: a daemon is already serving on this recorded URL.
    let Some(token) = token else {
        return HomeConnection::HealthyFailure {
            auth: true,
            message: format!(
                "a daemon is running at {} for home {} but daemon.json does not contain a token and no token was supplied; pass --token or set {ENV_TOKEN}",
                info.url,
                home.display()
            ),
        };
    };
    let probe =
        GetRequestWire::new("agentcache-probe", KeySpec::raw("probe")).with_allow_stale(false);
    if let Err(error) = probe_client.get(&probe) {
        let auth = is_auth_error(&error);
        let message = if auth {
            format!(
                "a daemon is running at {} for home {} but the supplied token was rejected ({error}); pass a valid --token or set {ENV_TOKEN}",
                info.url,
                home.display()
            )
        } else {
            format!(
                "a daemon is healthy at {} for home {} but the authenticated read probe failed: {error}",
                info.url,
                home.display()
            )
        };
        return HomeConnection::HealthyFailure { auth, message };
    }

    match CacheClient::new(ClientConfig::new(&info.url, token)) {
        Ok(client) => HomeConnection::Ready(client),
        Err(error) => HomeConnection::HealthyFailure {
            auth: false,
            message: format!("invalid daemon connection settings: {error}"),
        },
    }
}

fn is_auth_error(error: &ClientError) -> bool {
    matches!(error.status, Some(401 | 403))
        || matches!(error.code.as_str(), "unauthorized" | "forbidden")
}

/// Resolves `--config` for auto-start: explicit option, then
/// `daemon-mode.json`, then `<home>/config.json`, then generated-token mode.
pub(crate) fn resolve_auto_start_config(
    home: &Path,
    explicit: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    if let Some(config) = explicit {
        if !config.exists() {
            return Err(format!("--config file {} does not exist", config.display()));
        }
        return Ok(Some(config.to_path_buf()));
    }

    let mode_path = home.join("daemon-mode.json");
    match fs::read(&mode_path) {
        Ok(bytes) => {
            let mode: DaemonMode = serde_json::from_slice(&bytes)
                .map_err(|error| format!("cannot parse {}: {error}", mode_path.display()))?;
            if let Some(config) = mode.config_path.filter(|path| !path.as_os_str().is_empty()) {
                if !config.exists() {
                    return Err(format!(
                        "home previously used --config {} which no longer exists; pass --config with an existing config file",
                        config.display()
                    ));
                }
                return Ok(Some(config));
            }
            if mode.encryption_enabled {
                return Err(format!(
                    "home {} previously ran with encryption enabled (daemon-mode.json) but no config path was recorded; pass --config (refusing to start an unencrypted daemon on an encrypted home)",
                    home.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot read {}: {error}", mode_path.display())),
    }

    let fallback = home.join("config.json");
    if fallback.is_file() {
        return Ok(Some(fallback));
    }
    Ok(None)
}

/// Returns the command-line arguments used to spawn the daemon:
/// `serve --home <home>` plus `--config <path>` when configured.
pub(crate) fn auto_start_args(home: &Path, config: Option<&Path>) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("serve"),
        OsString::from("--home"),
        home.as_os_str().to_os_string(),
    ];
    if let Some(config) = config {
        args.push(OsString::from("--config"));
        args.push(config.as_os_str().to_os_string());
    }
    args
}

/// Returns the log file path for auto-started daemons: `<home>/daemon-auto.log`.
pub(crate) fn auto_start_log_path(home: &Path) -> PathBuf {
    home.join(AUTO_START_LOG_NAME)
}

pub(crate) fn auto_start_daemon(
    home: &Path,
    binary_override: Option<&Path>,
    token_override: Option<&str>,
    config_override: Option<&Path>,
) -> Result<CacheClient, McpError> {
    fs::create_dir_all(home).map_err(|error| {
        McpError::new(format!(
            "cannot create AgentCache home directory {}: {error}",
            home.display()
        ))
    })?;
    match check_home(home, token_override) {
        HomeConnection::Ready(client) => return Ok(client),
        HomeConnection::HealthyFailure { message, .. } => return Err(McpError::new(message)),
        HomeConnection::Unavailable(_) => {}
    }
    let resolved_config =
        resolve_auto_start_config(home, config_override).map_err(McpError::new)?;
    let binary = match binary_override {
        Some(path) => path.to_path_buf(),
        None => env::current_exe().map_err(|error| {
            McpError::new(format!(
                "cannot locate the current executable for daemon auto-start: {error}"
            ))
        })?,
    };
    let log_path = auto_start_log_path(home);
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| {
            McpError::new(format!(
                "cannot open daemon auto-start log {}: {error}",
                log_path.display()
            ))
        })?;
    let log_err = log_file.try_clone().map_err(|error| {
        McpError::new(format!(
            "cannot open daemon auto-start log {}: {error}",
            log_path.display()
        ))
    })?;

    let mut command = Command::new(&binary);
    command.args(auto_start_args(home, resolved_config.as_deref()));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    configure_detached(&mut command);
    #[cfg(windows)]
    let inherit_guard = win_handle_inheritance::StdHandleInheritGuard::disable();
    let spawn_result = command.spawn();
    #[cfg(windows)]
    drop(inherit_guard);
    let mut child = spawn_result.map_err(|error| {
        McpError::new(format!(
            "failed to start AgentCache daemon ({} serve --home {}): {error}; log: {}",
            binary.display(),
            home.display(),
            log_path.display()
        ))
    })?;
    let child_id = child.id();
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let mut last_wait_error: Option<String> = None;
    let mut child_exit: Option<String> = None;

    let last_failure = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if child_exit.is_none() {
                    child_exit = Some(status.to_string());
                }
            }
            Ok(None) => {}
            Err(error) => {
                last_wait_error = Some(format!("cannot check daemon process state: {error}"));
            }
        }
        // Early child exit is expected when a concurrent starter wins
        // daemon.lock, so keep polling fresh <home>/daemon.json until deadline.
        match check_home(home, token_override) {
            HomeConnection::Ready(client) => return Ok(client),
            HomeConnection::HealthyFailure {
                message,
                auth: true,
            } => {
                // A daemon is healthy but rejected the token. Tokens do not
                // change on a live daemon, so fail fast and clean up only our
                // own spawned child if it is the one running for this home.
                cleanup_failed_start(&mut child, child_id, home);
                return Err(McpError::new(format!(
                    "token/config mismatch: {message}; see log {}",
                    log_path.display()
                )));
            }
            HomeConnection::HealthyFailure { message, .. } => break message,
            HomeConnection::Unavailable(message) => {
                if Instant::now() >= deadline {
                    break message;
                }
            }
        }
        if Instant::now() >= deadline {
            break String::from("daemon did not become ready before the startup deadline");
        }
        std::thread::sleep(STARTUP_POLL_INTERVAL);
    };

    cleanup_failed_start(&mut child, child_id, home);

    let mut summary = last_failure;
    if let Some(status) = child_exit {
        summary.push_str(&format!(
            "; spawned daemon exited before becoming ready ({status})"
        ));
    }
    if let Some(error) = last_wait_error {
        summary.push_str(&format!("; {error}"));
    }
    Err(McpError::new(format!(
        "timed out after {} seconds waiting for the AgentCache daemon to start: {summary}; see log {}",
        STARTUP_TIMEOUT.as_secs(),
        log_path.display()
    )))
}

fn cleanup_failed_start(child: &mut Child, child_id: u32, home: &Path) {
    // Only touch the child handle we own and daemon.json records belonging to
    // that child's PID. A concurrent winner's live daemon is left untouched.
    if matches!(child.try_wait(), Ok(None)) {
        terminate(child);
    }
    cleanup_stale_daemon_info(home, child_id, false);
}

fn cleanup_stale_daemon_info(home: &Path, child_id: u32, child_running: bool) {
    let Ok(info) = read_daemon_info(home) else {
        return;
    };
    let our_dead_child = info.pid == child_id && !child_running;
    if !our_dead_child && !known_pid_not_running(info.pid) {
        return;
    }
    if read_daemon_info(home)
        .is_ok_and(|current| current.pid == info.pid && current.url == info.url)
    {
        let _ = remove_daemon_info(home);
    }
}

fn known_pid_not_running(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        !Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

fn terminate(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
fn configure_detached(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn configure_detached(_command: &mut Command) {}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

fn env_non_empty(name: &str) -> Option<String> {
    non_empty(env::var(name).ok())
}
