//! Cache policy, limits, and persistence decisions.

use serde::{Deserialize, Serialize};

use crate::error::CacheError;
use crate::model::Sensitivity;

/// Default maximum entry value size: 16 MiB.
pub const DEFAULT_MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
/// Default maximum TTL: 7 days in milliseconds.
pub const DEFAULT_MAX_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Default maximum stale window: 1 day in milliseconds.
pub const DEFAULT_MAX_STALE_MS: u64 = 24 * 60 * 60 * 1000;
/// Default L1 memory budget: 64 MiB.
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
/// Default maximum number of tags per entry or invalidation request.
pub const DEFAULT_MAX_TAGS: u64 = 32;
/// Default maximum number of subjects per entry or erase request.
pub const DEFAULT_MAX_SUBJECTS: u64 = 32;

/// Configurable limits enforced by the core library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Maximum plaintext value size in bytes (default 16 MiB).
    pub max_entry_bytes: u64,
    /// Maximum `ttl_ms` in milliseconds (default 7 days).
    pub max_ttl_ms: u64,
    /// Maximum `stale_ms` in milliseconds (default 1 day).
    pub max_stale_ms: u64,
    /// L1 memory budget in bytes (default 64 MiB). Zero disables L1.
    pub max_memory_bytes: u64,
    /// Maximum number of tags per entry or invalidation request (default 32).
    pub max_tags: u64,
    /// Maximum number of subjects per entry or erase request (default 32).
    pub max_subjects: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entry_bytes: DEFAULT_MAX_ENTRY_BYTES,
            max_ttl_ms: DEFAULT_MAX_TTL_MS,
            max_stale_ms: DEFAULT_MAX_STALE_MS,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_tags: DEFAULT_MAX_TAGS,
            max_subjects: DEFAULT_MAX_SUBJECTS,
        }
    }
}

/// Cache policy: limits plus whether encryption at rest is active.
///
/// `encryption_enabled` must reflect the disk store configuration. The core
/// library consults it only to decide whether restricted entries may be
/// persisted; the disk store performs the actual encryption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Policy {
    /// Limits enforced on requests, entries, and L1.
    pub limits: Limits,
    /// True when the disk store encrypts value bytes at rest.
    pub encryption_enabled: bool,
}

/// Requested persistence mode for a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Persistence {
    /// Persist to disk unless the entry is restricted and encryption is
    /// disabled, in which case it is stored in memory only.
    #[default]
    Auto,
    /// Never write to disk; stored in L1 only. Must fit the L1 memory budget
    /// and removes any older disk row for the key on success. On the wire this
    /// value is `"memory"`.
    #[serde(rename = "memory", alias = "memory_only")]
    MemoryOnly,
    /// Persist to disk. Restricted entries require encryption; otherwise the
    /// request fails with [`CacheError::PolicyViolation`].
    Disk,
}

/// The resolved storage location for an accepted write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PersistenceDecision {
    /// Store only in the L1 memory cache.
    MemoryOnly,
    /// Persist to disk and also admit to L1 when it fits.
    Disk,
}

impl PersistenceDecision {
    /// Returns true when the decision requires writing to disk.
    pub fn persists_to_disk(self) -> bool {
        matches!(self, Self::Disk)
    }
}

impl Policy {
    /// Creates a policy from limits and the encryption flag.
    pub fn new(limits: Limits, encryption_enabled: bool) -> Self {
        Self {
            limits,
            encryption_enabled,
        }
    }

    /// Resolves the requested persistence mode for an entry sensitivity.
    ///
    /// - `Persistence::MemoryOnly` always resolves to memory only.
    /// - `Persistence::Auto` resolves to memory only when sensitivity is
    ///   `restricted` and encryption is disabled; otherwise it resolves to disk.
    /// - `Persistence::Disk` fails with [`CacheError::PolicyViolation`] when
    ///   sensitivity is `restricted` and encryption is disabled.
    pub fn resolve_persistence(
        &self,
        requested: Persistence,
        sensitivity: Sensitivity,
    ) -> Result<PersistenceDecision, CacheError> {
        let restricted_unencrypted =
            sensitivity == Sensitivity::Restricted && !self.encryption_enabled;
        match requested {
            Persistence::MemoryOnly => Ok(PersistenceDecision::MemoryOnly),
            Persistence::Auto => {
                if restricted_unencrypted {
                    Ok(PersistenceDecision::MemoryOnly)
                } else {
                    Ok(PersistenceDecision::Disk)
                }
            }
            Persistence::Disk => {
                if restricted_unencrypted {
                    Err(CacheError::PolicyViolation(
                        "restricted entries require encryption to be persisted to disk".to_string(),
                    ))
                } else {
                    Ok(PersistenceDecision::Disk)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limits_match_specification() {
        let limits = Limits::default();
        assert_eq!(limits.max_entry_bytes, 16 * 1024 * 1024);
        assert_eq!(limits.max_ttl_ms, 7 * 24 * 60 * 60 * 1000);
        assert_eq!(limits.max_stale_ms, 24 * 60 * 60 * 1000);
        assert_eq!(limits.max_memory_bytes, 64 * 1024 * 1024);
        assert_eq!(limits.max_tags, 32);
        assert_eq!(limits.max_subjects, 32);
        assert_eq!(Policy::default().limits, Limits::default());
        assert!(!Policy::default().encryption_enabled);
    }

    #[test]
    fn limits_deserialize_with_defaults_for_missing_fields() {
        let limits: Limits = serde_json::from_str(r#"{"max_entry_bytes":10}"#).unwrap();
        assert_eq!(limits.max_entry_bytes, 10);
        assert_eq!(limits.max_ttl_ms, DEFAULT_MAX_TTL_MS);
        assert_eq!(limits.max_memory_bytes, DEFAULT_MAX_MEMORY_BYTES);
        let policy: Policy = serde_json::from_str(r#"{"encryption_enabled":true}"#).unwrap();
        assert!(policy.encryption_enabled);
        assert_eq!(policy.limits, Limits::default());
    }

    #[test]
    fn persistence_wire_values() {
        assert_eq!(
            serde_json::to_string(&Persistence::Auto).unwrap(),
            "\"auto\""
        );
        assert_eq!(
            serde_json::to_string(&Persistence::MemoryOnly).unwrap(),
            "\"memory\""
        );
        assert_eq!(
            serde_json::to_string(&Persistence::Disk).unwrap(),
            "\"disk\""
        );
        assert_eq!(
            serde_json::from_str::<Persistence>("\"memory\"").unwrap(),
            Persistence::MemoryOnly
        );
        assert_eq!(
            serde_json::from_str::<Persistence>("\"memory_only\"").unwrap(),
            Persistence::MemoryOnly
        );
        assert_eq!(
            serde_json::from_str::<Persistence>("\"auto\"").unwrap(),
            Persistence::Auto
        );
        assert_eq!(
            serde_json::from_str::<Persistence>("\"disk\"").unwrap(),
            Persistence::Disk
        );
        assert!(serde_json::from_str::<Persistence>("\"ram\"").is_err());
        assert_eq!(Persistence::default(), Persistence::Auto);
    }

    #[test]
    fn persistence_decision_matrix() {
        let plain = Policy::new(Limits::default(), false);
        let encrypted = Policy::new(Limits::default(), true);

        for policy in [&plain, &encrypted] {
            assert_eq!(
                policy
                    .resolve_persistence(Persistence::MemoryOnly, Sensitivity::Restricted)
                    .unwrap(),
                PersistenceDecision::MemoryOnly
            );
            for sensitivity in [
                Sensitivity::Public,
                Sensitivity::Internal,
                Sensitivity::Confidential,
            ] {
                assert_eq!(
                    policy
                        .resolve_persistence(Persistence::Auto, sensitivity)
                        .unwrap(),
                    PersistenceDecision::Disk
                );
                assert_eq!(
                    policy
                        .resolve_persistence(Persistence::Disk, sensitivity)
                        .unwrap(),
                    PersistenceDecision::Disk
                );
                assert_eq!(
                    policy
                        .resolve_persistence(Persistence::MemoryOnly, sensitivity)
                        .unwrap(),
                    PersistenceDecision::MemoryOnly
                );
            }
        }

        // Restricted + no encryption.
        assert_eq!(
            plain
                .resolve_persistence(Persistence::Auto, Sensitivity::Restricted)
                .unwrap(),
            PersistenceDecision::MemoryOnly
        );
        let err = plain
            .resolve_persistence(Persistence::Disk, Sensitivity::Restricted)
            .unwrap_err();
        assert_eq!(err.code(), "policy_violation");
        assert_eq!(err.code(), "policy_violation");

        // Restricted + encryption.
        assert_eq!(
            encrypted
                .resolve_persistence(Persistence::Auto, Sensitivity::Restricted)
                .unwrap(),
            PersistenceDecision::Disk
        );
        assert_eq!(
            encrypted
                .resolve_persistence(Persistence::Disk, Sensitivity::Restricted)
                .unwrap(),
            PersistenceDecision::Disk
        );
        assert!(PersistenceDecision::Disk.persists_to_disk());
        assert!(!PersistenceDecision::MemoryOnly.persists_to_disk());
    }
}
