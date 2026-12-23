//! `agentcache doctor` checks: binary version, daemon discovery, health, cache
//! disk directory, and daemon home lock.

use std::fs;
use std::path::{Path, PathBuf};

use agentcache_client::{CacheClient, ClientConfig};
use agentcache_protocol::{read_daemon_info, DaemonInfo};
use serde::Serialize;

/// Runs the doctor checks for `home` and prints the report.
///
/// Returns `Ok(true)` when the daemon is running and healthy, the cache disk
/// directory exists, and the home lock is held. Returns `Ok(false)` after
/// printing a report that describes the failed checks.
pub fn run(home: &Path, json: bool) -> Result<bool, String> {
    let home_display = path_text(home);
    let discovery_path = home.join("daemon.json");
    let lock_path = home.join("daemon.lock");

    let (info, discovery_detail): (Option<DaemonInfo>, Option<String>) =
        match read_daemon_info(home) {
            Ok(info) => (Some(info), None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                None,
                Some(format!(
                    "daemon discovery file {} not found",
                    path_text(&discovery_path)
                )),
            ),
            Err(error) => (
                None,
                Some(format!(
                    "cannot read daemon discovery file {}: {error}",
                    path_text(&discovery_path)
                )),
            ),
        };

    let mut health = HealthReport {
        ok: false,
        status: None,
        name: None,
        version: None,
        protocol: None,
        message: None,
    };
    let health_detail;
    if let Some(info) = &info {
        match CacheClient::new(ClientConfig::new(info.url.clone(), "")) {
            Ok(client) => match client.health() {
                Ok(response) => {
                    let healthy = response.status == "ok";
                    let message = if healthy {
                        None
                    } else {
                        Some(format!("daemon reported status {:?}", response.status))
                    };
                    health = HealthReport {
                        ok: healthy,
                        status: Some(response.status.clone()),
                        name: Some(response.name.clone()),
                        version: Some(response.version.clone()),
                        protocol: Some(response.protocol),
                        message: message.clone(),
                    };
                    if let Some(message) = message {
                        health_detail = format!("failed ({message})");
                    } else {
                        health_detail = format!(
                            "ok (status={}, name={}, version={}, protocol={})",
                            response.status, response.name, response.version, response.protocol
                        );
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    health.message = Some(message.clone());
                    health_detail = format!("failed ({message})");
                }
            },
            Err(error) => {
                let message = error.to_string();
                health.message = Some(message.clone());
                health_detail = format!("failed ({message})");
            }
        }
    } else {
        let detail = discovery_detail
            .clone()
            .unwrap_or_else(|| "daemon discovery unavailable".to_string());
        let message = format!("not checked: {detail}");
        health.message = Some(message.clone());
        health_detail = format!("unavailable ({message})");
    }

    let healthy = health.ok;
    let lock_state = check_lock(&lock_path);
    let lock_held = lock_state == "held";
    let daemon = match &info {
        Some(info) if healthy && lock_held => DaemonReport {
            running: true,
            discovered: true,
            pid: Some(info.pid),
            url: Some(info.url.clone()),
            detail: "running".to_string(),
        },
        Some(info) if healthy => DaemonReport {
            running: false,
            discovered: true,
            pid: Some(info.pid),
            url: Some(info.url.clone()),
            detail: format!(
                "health check passed but daemon.lock is {lock_state}, not held by a daemon for this home"
            ),
        },
        Some(info) => DaemonReport {
            running: false,
            discovered: true,
            pid: Some(info.pid),
            url: Some(info.url.clone()),
            detail: health
                .message
                .clone()
                .unwrap_or_else(|| "daemon health check failed".to_string()),
        },
        None => DaemonReport {
            running: false,
            discovered: false,
            pid: None,
            url: None,
            detail: discovery_detail
                .clone()
                .unwrap_or_else(|| "daemon discovery unavailable".to_string()),
        },
    };

    let cache_dir = info
        .as_ref()
        .map(|info| PathBuf::from(&info.cache_dir))
        .unwrap_or_else(|| home.join("cache"));
    let disk = DiskReport {
        ok: cache_dir.is_dir(),
        cache_dir: path_text(&cache_dir),
    };

    let lock = LockReport {
        state: lock_state,
        path: path_text(&lock_path),
    };

    let ok = healthy && disk.ok && lock_held;

    if json {
        let report = DoctorReport {
            ok,
            version: env!("CARGO_PKG_VERSION"),
            home: home_display,
            url: daemon.url.clone(),
            daemon,
            health,
            disk,
            lock,
        };
        let encoded = serde_json::to_string_pretty(&report)
            .map_err(|error| format!("cannot serialize doctor report: {error}"))?;
        println!("{encoded}");
    } else {
        println!("agentcache doctor");
        println!("version: {}", env!("CARGO_PKG_VERSION"));
        println!("home: {home_display}");
        if daemon.running {
            println!(
                "daemon: running (pid={}, url={})",
                daemon.pid.unwrap_or_default(),
                daemon.url.as_deref().unwrap_or("")
            );
        } else if daemon.discovered {
            println!(
                "daemon: not running (pid={}, url={}; {})",
                daemon.pid.unwrap_or_default(),
                daemon.url.as_deref().unwrap_or(""),
                daemon.detail
            );
        } else {
            println!("daemon: not running ({})", daemon.detail);
        }
        println!("health: {health_detail}");
        if disk.ok {
            println!("disk: ok (cache_dir={})", disk.cache_dir);
        } else {
            println!("disk: missing (cache_dir={})", disk.cache_dir);
        }
        println!("lock: {} ({})", lock.state, lock.path);
        if ok {
            println!("result: ok");
        } else {
            println!("result: failed");
        }
    }
    Ok(ok)
}

fn check_lock(path: &Path) -> String {
    if !path.exists() {
        return "missing".to_string();
    }
    let file = match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(_) => return "held".to_string(),
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            "free".to_string()
        }
        Err(_) => "held".to_string(),
    }
}

fn path_text(path: &Path) -> String {
    let text = path.display().to_string();
    #[cfg(windows)]
    {
        text.replace('/', "\\")
    }
    #[cfg(not(windows))]
    {
        text
    }
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    version: &'static str,
    home: String,
    url: Option<String>,
    daemon: DaemonReport,
    health: HealthReport,
    disk: DiskReport,
    lock: LockReport,
}

#[derive(Debug, Serialize)]
struct DaemonReport {
    running: bool,
    discovered: bool,
    pid: Option<u32>,
    url: Option<String>,
    detail: String,
}

#[derive(Debug, Serialize)]
struct HealthReport {
    ok: bool,
    status: Option<String>,
    name: Option<String>,
    version: Option<String>,
    protocol: Option<u32>,
    message: Option<String>,
}

#[derive(Debug, Serialize)]
struct DiskReport {
    ok: bool,
    cache_dir: String,
}

#[derive(Debug, Serialize)]
struct LockReport {
    state: String,
    path: String,
}
