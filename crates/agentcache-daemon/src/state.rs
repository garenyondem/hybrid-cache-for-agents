//! Shared daemon state: cache, principals, leases, and counters.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use agentcache_core::HybridCache;
use agentcache_protocol::ServerStats;
use tokio::sync::oneshot;

use crate::auth::Principal;
use crate::leases::LeaseTable;
use crate::server::ApiError;

/// Server-side counters reported in `GET /v1/stats`.
#[derive(Debug, Default)]
pub(crate) struct ServerCounters {
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub unauthorized: AtomicU64,
    pub forbidden: AtomicU64,
    pub rate_limited: AtomicU64,
    pub leases_acquired: AtomicU64,
    pub lease_waits: AtomicU64,
    pub lease_releases: AtomicU64,
}

impl ServerCounters {
    pub fn snapshot(&self, active_leases: u64) -> ServerStats {
        ServerStats {
            requests: self.requests.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            unauthorized: self.unauthorized.load(Ordering::Relaxed),
            forbidden: self.forbidden.load(Ordering::Relaxed),
            rate_limited: self.rate_limited.load(Ordering::Relaxed),
            leases_acquired: self.leases_acquired.load(Ordering::Relaxed),
            lease_waits: self.lease_waits.load(Ordering::Relaxed),
            lease_releases: self.lease_releases.load(Ordering::Relaxed),
            active_leases,
        }
    }
}

/// State shared by all HTTP handlers.
pub(crate) struct AppState {
    pub cache: Arc<HybridCache>,
    pub principals: Vec<Principal>,
    pub leases: Mutex<LeaseTable>,
    pub barrier: Mutex<()>,
    pub counters: ServerCounters,
    pub shutdown: Mutex<Option<oneshot::Sender<()>>>,
    pub body_limit: usize,
}

impl AppState {
    pub fn new(
        cache: Arc<HybridCache>,
        principals: Vec<Principal>,
        shutdown: oneshot::Sender<()>,
        body_limit: usize,
    ) -> Self {
        Self {
            cache,
            principals,
            leases: Mutex::new(LeaseTable::default()),
            barrier: Mutex::new(()),
            counters: ServerCounters::default(),
            shutdown: Mutex::new(Some(shutdown)),
            body_limit,
        }
    }

    /// Requests graceful shutdown through the server's shutdown channel.
    ///
    /// Only the first call sends the signal; later calls are no-ops.
    pub fn trigger_shutdown(&self) {
        if let Some(sender) = lock_unpoisoned(&self.shutdown).take() {
            let _ = sender.send(());
        }
    }

    /// Records a forbidden response and returns its error.
    pub fn forbid(&self, message: impl Into<String>) -> ApiError {
        self.counters.forbidden.fetch_add(1, Ordering::Relaxed);
        ApiError::forbidden(message)
    }

    /// Records a rate-limited response and returns its error.
    pub fn rate_limit(&self, message: impl Into<String>) -> ApiError {
        self.counters.rate_limited.fetch_add(1, Ordering::Relaxed);
        ApiError::rate_limited(message)
    }
}

/// Locks a mutex, recovering the guard if a previous holder panicked.
pub(crate) fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
