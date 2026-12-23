//! Daemon runtime: home lock, disk and cache setup, discovery file, and serving.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::future::{Future, IntoFuture};
use std::io::{self, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agentcache_core::{DiskStore, HybridCache, Policy, SystemClock};
use agentcache_disk::{DiskConfig, SqliteDiskStore};
use agentcache_protocol::{
    read_daemon_info, remove_daemon_info, unix_time_ms, write_daemon_info_atomic, DaemonInfo,
    PROTOCOL_VERSION,
};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};

use crate::auth::Principal;
use crate::config;
use crate::error::DaemonError;
use crate::listener::ManagedListener;
use crate::server::{body_limit_bytes, build_router};
use crate::state::AppState;

/// Name of the per-home exclusive daemon lock file.
pub const DAEMON_LOCK_FILE_NAME: &str = "daemon.lock";

/// Name of the cache directory inside the AgentCache home.
const CACHE_DIR_NAME: &str = "cache";

/// Name of the persistent launch-mode metadata file inside the home directory.
const DAEMON_MODE_FILE_NAME: &str = "daemon-mode.json";

/// Attempts for atomic discovery writes and removals that can hit transient
/// sharing violations on Windows while another process reads `daemon.json`.
const DISCOVERY_ATTEMPTS: u32 = 5;
/// Delay between discovery write/remove attempts.
const DISCOVERY_RETRY_DELAY: Duration = Duration::from_millis(10);

/// Maximum time to wait for in-flight connections after a shutdown signal.
const GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum extra wait for force-closed connection tasks to drop cache handles.
const FORCE_CLOSE_WAIT: Duration = Duration::from_millis(500);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options for [`serve`] and [`serve_with_shutdown`].
#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// AgentCache home directory. Holds `daemon.lock`, `daemon.json`, and `cache/`.
    pub home: PathBuf,
    /// Optional path to a JSON configuration file.
    pub config_path: Option<PathBuf>,
    /// When set, overrides the port from the configuration file (0 selects an ephemeral port).
    pub port_override: Option<u16>,
}

/// Contents of `<home>/daemon-mode.json` (contains no secrets or tokens).
#[derive(Debug, Serialize)]
struct DaemonModeInfo {
    version: u32,
    config_path: Option<String>,
    encryption_enabled: bool,
}

/// Runs the daemon until it receives Ctrl-C, a termination signal, or an
/// authenticated `POST /v1/admin/shutdown`.
///
/// The daemon holds an exclusive lock on `<home>/daemon.lock` for its whole
/// lifetime, writes `<home>/daemon.json` after binding, and removes the
/// discovery file, flushes the disk tier, and releases both locks on graceful
/// shutdown. `<home>/daemon-mode.json` is written on each start and kept.
pub async fn serve(options: ServeOptions) -> Result<(), DaemonError> {
    serve_internal(options, None).await
}

/// Runs the daemon until `shutdown` resolves, Ctrl-C or a termination signal
/// arrives, or an authenticated admin shutdown request is received.
///
/// This is useful for embedding the daemon in tests or supervising runtimes.
/// Cleanup matches [`serve`].
pub async fn serve_with_shutdown<F>(options: ServeOptions, shutdown: F) -> Result<(), DaemonError>
where
    F: Future<Output = ()> + Send + 'static,
{
    let (sender, receiver) = oneshot::channel::<()>();
    tokio::spawn(async move {
        shutdown.await;
        let _ = sender.send(());
    });
    serve_internal(options, Some(receiver)).await
}

struct HomeLock {
    // Held for the lifetime of the daemon; dropping the file releases the lock.
    _file: File,
}

impl HomeLock {
    fn acquire(home: &Path) -> Result<Self, DaemonError> {
        let path = home.join(DAEMON_LOCK_FILE_NAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| {
                DaemonError::io(
                    format!("failed to open home lock file {}", path.display()),
                    error,
                )
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(DaemonError::HomeLocked(path)),
            Err(TryLockError::Error(error)) => Err(DaemonError::io(
                format!("failed to acquire home lock {}", path.display()),
                error,
            )),
        }
    }
}

async fn serve_internal(
    options: ServeOptions,
    external_shutdown: Option<oneshot::Receiver<()>>,
) -> Result<(), DaemonError> {
    let config = match &options.config_path {
        Some(path) => config::load_config_file(path, options.port_override)?,
        None => config::defaults(options.port_override),
    };
    let (generated_token, configured_principals) = if options.config_path.is_some() {
        (None, config.principals)
    } else {
        let (principal, token) = config::generate_local_admin()?;
        (Some(token), vec![principal])
    };
    let principals: Vec<Principal> = configured_principals
        .iter()
        .map(Principal::from_config)
        .collect();
    drop(configured_principals);

    let config_path_absolute = match &options.config_path {
        Some(path) => {
            let absolute = std::path::absolute(path).map_err(|error| {
                DaemonError::io(
                    format!("failed to resolve config path {}", path.display()),
                    error,
                )
            })?;
            Some(absolute.to_string_lossy().into_owned())
        }
        None => None,
    };

    let home = options.home.as_path();
    fs::create_dir_all(home).map_err(|error| {
        DaemonError::io(
            format!("failed to create home directory {}", home.display()),
            error,
        )
    })?;
    #[cfg(unix)]
    {
        // Keep discovery tokens and launch metadata private to the owner.
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(home, fs::Permissions::from_mode(0o700));
    }
    let home_lock = HomeLock::acquire(home)?;

    let cache_dir_path = home.join(CACHE_DIR_NAME);
    let cache_dir = std::path::absolute(&cache_dir_path).map_err(|error| {
        DaemonError::io(
            format!(
                "failed to resolve cache directory {}",
                cache_dir_path.display()
            ),
            error,
        )
    })?;
    fs::create_dir_all(&cache_dir).map_err(|error| {
        DaemonError::io(
            format!("failed to create cache directory {}", cache_dir.display()),
            error,
        )
    })?;

    let encryption_enabled = config.keyring.is_some();
    let disk_config = DiskConfig {
        cache_dir: cache_dir.clone(),
        max_disk_bytes: config.max_disk_bytes,
        blob_threshold_bytes: config.blob_threshold_bytes,
        namespace_quotas: config.namespace_quotas,
        keyring: config.keyring,
    };
    let disk_store = SqliteDiskStore::open(disk_config).map_err(DaemonError::Cache)?;
    let disk: Arc<dyn DiskStore> = Arc::new(disk_store);
    let max_entry_bytes = config.limits.max_entry_bytes;
    let policy = Policy {
        limits: config.limits,
        encryption_enabled,
    };
    let cache = Arc::new(
        HybridCache::open(disk.clone(), policy, Arc::new(SystemClock))
            .map_err(DaemonError::Cache)?,
    );

    let bind_address = SocketAddr::from((Ipv4Addr::LOCALHOST, config.port));
    let listener = TcpListener::bind(bind_address)
        .await
        .map_err(|source| DaemonError::Bind {
            address: bind_address,
            source,
        })?;
    let local_address = listener.local_addr().map_err(|source| DaemonError::Bind {
        address: bind_address,
        source,
    })?;
    let port = local_address.port();
    let url = format!("http://127.0.0.1:{port}");

    let (shutdown_sender, shutdown_receiver) = oneshot::channel::<()>();
    let body_limit = body_limit_bytes(max_entry_bytes);
    let state = Arc::new(AppState::new(
        cache.clone(),
        principals,
        shutdown_sender,
        body_limit,
    ));
    let router = build_router(state.clone());

    let mode = DaemonModeInfo {
        version: PROTOCOL_VERSION,
        config_path: config_path_absolute,
        encryption_enabled,
    };
    write_daemon_mode_with_retry(home, &mode)
        .await
        .map_err(|error| DaemonError::io("failed to write daemon-mode.json", error))?;

    let info = DaemonInfo::new(
        url.clone(),
        port,
        std::process::id(),
        generated_token,
        unix_time_ms(),
        cache_dir.to_string_lossy().into_owned(),
    );
    write_daemon_info_with_retry(home, &info)
        .await
        .map_err(|error| DaemonError::io("failed to write daemon.json", error))?;

    eprintln!("agentcache daemon listening on {url}");

    let (managed_listener, connection_control) = ManagedListener::new(listener);
    // The drain timeout must only start after a shutdown signal arrives.
    // Wrapping `server` in `timeout` directly would shut down every healthy
    // daemon after GRACEFUL_DRAIN_TIMEOUT seconds of normal uptime.
    let (grace_tx, mut grace_rx) = watch::channel(false);
    let mut server = Box::pin(
        axum::serve(managed_listener, router)
            .with_graceful_shutdown(async move {
                while !*grace_rx.borrow() {
                    if grace_rx.changed().await.is_err() {
                        break;
                    }
                }
            })
            .into_future(),
    );
    let shutdown_signal = wait_for_shutdown(shutdown_receiver, external_shutdown);
    tokio::pin!(shutdown_signal);

    let serve_result: Result<(), DaemonError> = tokio::select! {
        result = &mut server => result.map_err(DaemonError::Serve),
        _ = &mut shutdown_signal => {
            let _ = grace_tx.send(true);
            match tokio::time::timeout(GRACEFUL_DRAIN_TIMEOUT, &mut server).await {
                Ok(result) => result.map_err(DaemonError::Serve),
                Err(_) => {
                    // Drain grace period expired (for example on a partial request
                    // body). Close remaining sockets so connection tasks exit.
                    connection_control.force_close();
                    let deadline = tokio::time::Instant::now() + FORCE_CLOSE_WAIT;
                    while connection_control.active_count() > 0 && tokio::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    Ok(())
                }
            }
        }
    };
    drop(connection_control);

    remove_daemon_info_if_ours(home, &info);
    drop(state);
    let flush_result = disk.flush();
    drop(cache);
    drop(disk);
    drop(home_lock);

    serve_result?;
    // Closing the SQLite connection also flushes state. A busy WAL checkpoint
    // at shutdown must not turn a clean stop into exit code 1.
    if let Err(error) = flush_result {
        eprintln!("agentcache warning: disk checkpoint on shutdown did not finish: {error}");
    }
    Ok(())
}

async fn write_daemon_info_with_retry(home: &Path, info: &DaemonInfo) -> io::Result<()> {
    let mut last_error = None;
    for attempt in 0..DISCOVERY_ATTEMPTS {
        match write_daemon_info_atomic(home, info) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < DISCOVERY_ATTEMPTS {
                    tokio::time::sleep(DISCOVERY_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("failed to write daemon.json")))
}

fn write_daemon_mode_atomic(home: &Path, mode: &DaemonModeInfo) -> io::Result<()> {
    fs::create_dir_all(home)?;
    let path = home.join(DAEMON_MODE_FILE_NAME);
    let mut bytes = serde_json::to_vec(mode)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');

    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_path = home.join(format!(
        ".{DAEMON_MODE_FILE_NAME}.{}.{}.tmp",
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    } else {
        #[cfg(unix)]
        {
            if let Ok(directory) = fs::File::open(home) {
                let _ = directory.sync_all();
            }
        }
    }
    result
}

async fn write_daemon_mode_with_retry(home: &Path, mode: &DaemonModeInfo) -> io::Result<()> {
    let mut last_error = None;
    for attempt in 0..DISCOVERY_ATTEMPTS {
        match write_daemon_mode_atomic(home, mode) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < DISCOVERY_ATTEMPTS {
                    tokio::time::sleep(DISCOVERY_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("failed to write daemon-mode.json")))
}

/// Removes the discovery file only when it still describes this daemon.
fn remove_daemon_info_if_ours(home: &Path, ours: &DaemonInfo) {
    let is_ours = read_daemon_info(home)
        .map(|current| current == *ours)
        .unwrap_or(false);
    if !is_ours {
        return;
    }
    for attempt in 0..DISCOVERY_ATTEMPTS {
        match remove_daemon_info(home) {
            Ok(()) => return,
            Err(_) if attempt + 1 < DISCOVERY_ATTEMPTS => {
                std::thread::sleep(DISCOVERY_RETRY_DELAY);
            }
            Err(_) => return,
        }
    }
}

async fn wait_for_shutdown(admin: oneshot::Receiver<()>, external: Option<oneshot::Receiver<()>>) {
    let admin = async move {
        let _ = admin.await;
    };
    let external = async move {
        match external {
            Some(receiver) => {
                let _ = receiver.await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(windows)]
    let ctrl_break = async {
        match tokio::signal::windows::ctrl_break() {
            Ok(mut stream) => {
                let _ = stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(windows))]
    let ctrl_break = std::future::pending::<()>();

    #[cfg(windows)]
    let ctrl_close = async {
        match tokio::signal::windows::ctrl_close() {
            Ok(mut stream) => {
                let _ = stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(windows))]
    let ctrl_close = std::future::pending::<()>();

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut stream) => {
                let _ = stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = admin => {}
        _ = external => {}
        _ = ctrl_c => {}
        _ = ctrl_break => {}
        _ = ctrl_close => {}
        _ = terminate => {}
    }
}
