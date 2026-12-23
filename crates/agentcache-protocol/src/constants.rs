//! Protocol constants, limits, and HTTP API paths.
//!
//! These values are shared by the daemon, the Rust client, and tests. They
//! describe the v0.1 wire contract.

/// Wire protocol version reported in `/health` and discovery files.
pub const PROTOCOL_VERSION: u32 = 1;

/// Server name reported in `/health`.
pub const SERVER_NAME: &str = "agentcache";

/// Server version reported in `/health`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default AgentCache home directory name under the user home directory.
pub const DEFAULT_AGENTCACHE_HOME_DIR: &str = ".agentcache";

/// Discovery file name inside the AgentCache home directory.
pub const DAEMON_INFO_FILE_NAME: &str = "daemon.json";

/// Default entry content type.
pub const DEFAULT_CONTENT_TYPE: &str = agentcache_core::DEFAULT_CONTENT_TYPE;

/// Default load-lease duration in milliseconds.
pub const DEFAULT_LEASE_MS: u64 = 30_000;

/// Maximum load-lease duration in milliseconds.
pub const MAX_LEASE_MS: u64 = 300_000;

/// Minimum retry hint in a lease wait response, in milliseconds.
pub const MIN_RETRY_AFTER_MS: u64 = 25;

/// Maximum retry hint in a lease wait response, in milliseconds.
pub const MAX_RETRY_AFTER_MS: u64 = 100;

/// Maximum number of active load leases per daemon.
pub const MAX_LEASES: usize = 10_000;

/// Extra request-body allowance above the maximum entry size (1 MiB).
pub const REQUEST_BODY_OVERHEAD_BYTES: u64 = 1024 * 1024;

/// Absolute request-body limit in bytes (64 MiB).
pub const MAX_REQUEST_BODY_BYTES: u64 = 64 * 1024 * 1024;

/// Environment variable that selects the AgentCache home directory.
pub const ENV_HOME: &str = "AGENTCACHE_HOME";

/// Environment variable that overrides the daemon base URL for clients.
pub const ENV_URL: &str = "AGENTCACHE_URL";

/// Environment variable that overrides the bearer token for clients.
pub const ENV_TOKEN: &str = "AGENTCACHE_TOKEN";

/// HTTP path for the unauthenticated health check.
pub const API_PATH_HEALTH: &str = "/health";

/// HTTP path for cache reads.
pub const API_PATH_GET: &str = "/v1/get";

/// HTTP path for cache writes.
pub const API_PATH_SET: &str = "/v1/set";

/// HTTP path for cache deletes.
pub const API_PATH_DELETE: &str = "/v1/delete";

/// HTTP path for tag invalidation.
pub const API_PATH_INVALIDATE: &str = "/v1/invalidate";

/// HTTP path for subject and namespace erasure.
pub const API_PATH_ERASE: &str = "/v1/erase";

/// HTTP path for expired-entry pruning.
pub const API_PATH_PRUNE: &str = "/v1/prune";

/// HTTP path for statistics.
pub const API_PATH_STATS: &str = "/v1/stats";

/// HTTP path for lease acquisition.
pub const API_PATH_LEASE_ACQUIRE: &str = "/v1/lease/acquire";

/// HTTP path for lease release.
pub const API_PATH_LEASE_RELEASE: &str = "/v1/lease/release";

/// HTTP path for administrative shutdown.
pub const API_PATH_ADMIN_SHUTDOWN: &str = "/v1/admin/shutdown";

/// Returns the request-body limit for a cache with `max_entry_bytes`.
///
/// Base64 expands a value to about 4/3 of its size. The limit is
/// `ceil(max_entry_bytes * 4 / 3) + 1 MiB`, capped at 64 MiB.
pub fn max_request_body_bytes(max_entry_bytes: u64) -> u64 {
    max_entry_bytes
        .saturating_mul(4)
        .saturating_add(2)
        .checked_div(3)
        .unwrap_or(0)
        .saturating_add(REQUEST_BODY_OVERHEAD_BYTES)
        .min(MAX_REQUEST_BODY_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_the_specification() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(SERVER_NAME, "agentcache");
        assert_eq!(SERVER_VERSION, "0.1.0");
        assert_eq!(DEFAULT_AGENTCACHE_HOME_DIR, ".agentcache");
        assert_eq!(DAEMON_INFO_FILE_NAME, "daemon.json");
        assert_eq!(DEFAULT_CONTENT_TYPE, "application/octet-stream");
        assert_eq!(DEFAULT_LEASE_MS, 30_000);
        assert_eq!(MAX_LEASE_MS, 300_000);
        assert_eq!(MIN_RETRY_AFTER_MS, 25);
        assert_eq!(MAX_RETRY_AFTER_MS, 100);
    }

    #[test]
    fn request_body_limit_adds_base64_and_overhead_and_caps_at_64_mib() {
        assert_eq!(max_request_body_bytes(0), 1024 * 1024);
        assert_eq!(max_request_body_bytes(16 * 1024 * 1024), 23_418_198);
        assert_eq!(max_request_body_bytes(1024), 1_049_942);
        assert_eq!(max_request_body_bytes(64 * 1024 * 1024), 64 * 1024 * 1024);
        assert_eq!(max_request_body_bytes(u64::MAX), 64 * 1024 * 1024);
    }
}
