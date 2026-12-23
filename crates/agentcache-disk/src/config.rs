//! Disk tier configuration: quotas, key ring, and store configuration.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use agentcache_core::CacheError;
use serde::{Deserialize, Serialize};

/// Default global disk budget in bytes (1 GiB).
pub const DEFAULT_MAX_DISK_BYTES: u64 = 1024 * 1024 * 1024;
/// Default inline payload threshold in bytes (64 KiB).
pub const DEFAULT_BLOB_THRESHOLD_BYTES: u64 = 64 * 1024;
/// AEAD key length in bytes.
pub const KEY_BYTES: usize = 32;
/// Length in hexadecimal characters of an encoded 256-bit key.
pub const KEY_HEX_LEN: usize = 64;

/// Per-namespace quota limits.
///
/// A missing bound (`None`) places no limit on that dimension. When several
/// quota entries match a namespace, the smallest configured bound on each
/// dimension is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NamespaceQuota {
    /// Maximum accounted bytes for matching entries in the namespace.
    pub max_bytes: Option<u64>,
    /// Maximum number of entries in the namespace.
    pub max_entries: Option<u64>,
}

impl NamespaceQuota {
    /// Returns the tighter of two optional limits.
    pub(crate) fn tighten(&mut self, other: &NamespaceQuota) {
        self.max_bytes = match (self.max_bytes, other.max_bytes) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        };
        self.max_entries = match (self.max_entries, other.max_entries) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (Some(left), None) => Some(left),
            (None, Some(right)) => Some(right),
            (None, None) => None,
        };
    }
}

/// Keys used for AEAD encryption at rest.
///
/// `active_key_id` selects the key used for new writes. Every key in `keys`
/// remains usable for reads so that keys can be rotated by keeping the old
/// key and making a new key active.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyRing {
    /// Identifier of the key used for new writes.
    pub active_key_id: String,
    /// Key material keyed by key identifier.
    pub keys: BTreeMap<String, [u8; KEY_BYTES]>,
}

impl fmt::Debug for KeyRing {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KeyRing")
            .field("active_key_id", &self.active_key_id)
            .field("key_ids", &self.keys.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl KeyRing {
    /// Builds a key ring from hexadecimal key strings.
    ///
    /// Each value in `keys` must contain exactly 64 hexadecimal characters
    /// (32 bytes). `active_key_id` must be one of the key identifiers in
    /// `keys`. Error messages never include key material.
    pub fn from_hex(
        active_key_id: &str,
        keys: &BTreeMap<String, String>,
    ) -> Result<Self, CacheError> {
        let mut decoded = BTreeMap::new();
        for (key_id, encoded) in keys {
            if key_id.is_empty() {
                return Err(CacheError::InvalidInput(
                    "encryption key id must not be empty".to_string(),
                ));
            }
            if encoded.len() != KEY_HEX_LEN {
                return Err(CacheError::InvalidInput(format!(
                    "encryption key '{key_id}' must be {KEY_HEX_LEN} hexadecimal characters"
                )));
            }
            let bytes = hex::decode(encoded).map_err(|_| {
                CacheError::InvalidInput(format!(
                    "encryption key '{key_id}' is not valid hexadecimal"
                ))
            })?;
            let key: [u8; KEY_BYTES] = bytes.try_into().map_err(|_| {
                CacheError::InvalidInput(format!(
                    "encryption key '{key_id}' must decode to {KEY_BYTES} bytes"
                ))
            })?;
            decoded.insert(key_id.clone(), key);
        }
        let ring = Self {
            active_key_id: active_key_id.to_string(),
            keys: decoded,
        };
        ring.validate()?;
        Ok(ring)
    }

    /// Validates the internal consistency of the key ring.
    pub fn validate(&self) -> Result<(), CacheError> {
        if self.active_key_id.is_empty() {
            return Err(CacheError::InvalidInput(
                "active encryption key id must not be empty".to_string(),
            ));
        }
        if self.keys.is_empty() {
            return Err(CacheError::InvalidInput(
                "key ring must contain at least one key".to_string(),
            ));
        }
        if self.keys.keys().any(|key_id| key_id.is_empty()) {
            return Err(CacheError::InvalidInput(
                "encryption key ids must not be empty".to_string(),
            ));
        }
        if !self.keys.contains_key(&self.active_key_id) {
            return Err(CacheError::InvalidInput(format!(
                "active encryption key id '{}' is not present in the key ring",
                self.active_key_id
            )));
        }
        Ok(())
    }
}

/// Configuration for [`SqliteDiskStore`](crate::SqliteDiskStore).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskConfig {
    /// Cache directory. The database is `<cache_dir>/cache.db`, the exclusive
    /// process lock is `<cache_dir>/cache.lock`, blob files live in
    /// `<cache_dir>/blobs/`, and quarantined records live in
    /// `<cache_dir>/quarantine/`.
    pub cache_dir: PathBuf,
    /// Global disk budget in accounted bytes.
    pub max_disk_bytes: u64,
    /// Payloads whose plaintext length is less than or equal to this value
    /// are stored inline in SQLite. Larger payloads are stored as blob files.
    pub blob_threshold_bytes: u64,
    /// Namespace quota map. Keys are exact namespaces or scope patterns
    /// (`*`, exact, or a prefix ending in `/*`). The effective quota is the
    /// minimum of all matching values on each dimension.
    pub namespace_quotas: BTreeMap<String, NamespaceQuota>,
    /// Optional key ring. When present, all new value payloads are encrypted
    /// with XChaCha20-Poly1305.
    pub keyring: Option<KeyRing>,
}

impl DiskConfig {
    /// Creates a configuration with default limits.
    ///
    /// Defaults: `max_disk_bytes = 1 GiB`, `blob_threshold_bytes = 64 KiB`,
    /// no namespace quotas, and no key ring (encryption disabled).
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            max_disk_bytes: DEFAULT_MAX_DISK_BYTES,
            blob_threshold_bytes: DEFAULT_BLOB_THRESHOLD_BYTES,
            namespace_quotas: BTreeMap::new(),
            keyring: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_keys(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(id, key)| ((*id).to_string(), (*key).to_string()))
            .collect()
    }

    #[test]
    fn defaults_match_documented_values() {
        let config = DiskConfig::new("cache-root");
        assert_eq!(config.cache_dir, PathBuf::from("cache-root"));
        assert_eq!(config.max_disk_bytes, 1024 * 1024 * 1024);
        assert_eq!(config.blob_threshold_bytes, 64 * 1024);
        assert!(config.namespace_quotas.is_empty());
        assert!(config.keyring.is_none());
    }

    #[test]
    fn quota_serde_accepts_partial_objects() {
        let quota: NamespaceQuota = serde_json::from_str(r#"{"max_bytes": 10}"#).unwrap();
        assert_eq!(quota.max_bytes, Some(10));
        assert_eq!(quota.max_entries, None);
        let quota: NamespaceQuota = serde_json::from_str("{}").unwrap();
        assert_eq!(quota, NamespaceQuota::default());
        let json = serde_json::to_value(NamespaceQuota {
            max_bytes: Some(1),
            max_entries: Some(2),
        })
        .unwrap();
        assert_eq!(json, serde_json::json!({"max_bytes": 1, "max_entries": 2}));
    }

    #[test]
    fn tighten_picks_minimum_per_dimension() {
        let mut quota = NamespaceQuota {
            max_bytes: Some(100),
            max_entries: None,
        };
        quota.tighten(&NamespaceQuota {
            max_bytes: Some(50),
            max_entries: Some(7),
        });
        assert_eq!(
            quota,
            NamespaceQuota {
                max_bytes: Some(50),
                max_entries: Some(7),
            }
        );
        quota.tighten(&NamespaceQuota {
            max_bytes: None,
            max_entries: Some(9),
        });
        assert_eq!(
            quota,
            NamespaceQuota {
                max_bytes: Some(50),
                max_entries: Some(7),
            }
        );
    }

    #[test]
    fn key_ring_from_hex_accepts_valid_keys() {
        let key = "ab".repeat(32);
        let ring = KeyRing::from_hex("k1", &hex_keys(&[("k1", &key)])).unwrap();
        assert_eq!(ring.active_key_id, "k1");
        assert_eq!(ring.keys["k1"], [0xab; 32]);
        assert_eq!(ring.validate(), Ok(()));

        let upper = "AB".repeat(32);
        let ring = KeyRing::from_hex("k1", &hex_keys(&[("k1", &upper)])).unwrap();
        assert_eq!(ring.keys["k1"], [0xab; 32]);
    }

    #[test]
    fn key_ring_from_hex_rejects_invalid_input_without_leaking_keys() {
        let good = "cd".repeat(32);
        let err = KeyRing::from_hex("k1", &hex_keys(&[("k1", "short")])).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert!(!err.message().contains(&good));

        let bad_hex = format!("zz{}", "11".repeat(31));
        let err = KeyRing::from_hex("k1", &hex_keys(&[("k1", &bad_hex)])).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert!(!err.message().contains(&bad_hex));

        let err = KeyRing::from_hex("missing", &hex_keys(&[("k1", &good)])).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert!(err.message().contains("missing"));

        let err = KeyRing::from_hex("k1", &BTreeMap::new()).unwrap_err();
        assert_eq!(err.code(), "invalid_input");

        let err = KeyRing::from_hex("", &hex_keys(&[("", &good)])).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }

    #[test]
    fn key_ring_debug_does_not_print_key_bytes() {
        let key = "ef".repeat(32);
        let ring = KeyRing::from_hex("k1", &hex_keys(&[("k1", &key)])).unwrap();
        let debug = format!("{ring:?}");
        assert!(debug.contains("k1"));
        assert!(!debug.contains("efef"));
        assert!(!debug.contains("239"));
    }
}
