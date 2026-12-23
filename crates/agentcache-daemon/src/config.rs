//! Daemon configuration file parsing and validation.
//!
//! The on-disk JSON shape matches spec section 5. Unknown fields are rejected
//! at every level. Every top-level field is optional; `limits` may be a
//! partial object and the four scalar limit aliases may appear at the top
//! level for convenience.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;

use agentcache_core::{validate_namespace_scope, Limits};
use agentcache_disk::{
    KeyRing, NamespaceQuota, DEFAULT_BLOB_THRESHOLD_BYTES, DEFAULT_MAX_DISK_BYTES,
};
use serde::Deserialize;

use crate::auth::token_digest;
use crate::error::DaemonError;

/// Default listen port: 0 selects an ephemeral port.
pub(crate) const DEFAULT_PORT: u16 = 0;

/// A validated principal from the configuration file.
///
/// The bearer token is kept only long enough to build the runtime digest.
#[derive(Clone)]
pub(crate) struct ConfiguredPrincipal {
    pub name: String,
    pub token: String,
    pub namespaces: Vec<String>,
    pub admin: bool,
}

impl fmt::Debug for ConfiguredPrincipal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfiguredPrincipal")
            .field("name", &self.name)
            .field("token", &"<redacted>")
            .field("namespaces", &self.namespaces)
            .field("admin", &self.admin)
            .finish()
    }
}

/// Fully resolved daemon configuration.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedConfig {
    pub port: u16,
    pub limits: Limits,
    pub max_disk_bytes: u64,
    pub blob_threshold_bytes: u64,
    pub namespace_quotas: BTreeMap<String, NamespaceQuota>,
    pub keyring: Option<KeyRing>,
    pub principals: Vec<ConfiguredPrincipal>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsFile {
    #[serde(default)]
    max_entry_bytes: Option<u64>,
    #[serde(default)]
    max_ttl_ms: Option<u64>,
    #[serde(default)]
    max_stale_ms: Option<u64>,
    #[serde(default)]
    max_memory_bytes: Option<u64>,
    #[serde(default)]
    max_tags: Option<u64>,
    #[serde(default)]
    max_subjects: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrincipalFile {
    name: String,
    token: String,
    namespaces: Vec<String>,
    admin: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct QuotaFile {
    #[serde(default)]
    max_bytes: Option<u64>,
    #[serde(default)]
    max_entries: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EncryptionFile {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    active_key: Option<String>,
    #[serde(default)]
    keys: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    limits: Option<LimitsFile>,
    #[serde(default)]
    max_entry_bytes: Option<u64>,
    #[serde(default)]
    max_ttl_ms: Option<u64>,
    #[serde(default)]
    max_stale_ms: Option<u64>,
    #[serde(default)]
    max_memory_bytes: Option<u64>,
    #[serde(default)]
    max_disk_bytes: Option<u64>,
    #[serde(default)]
    blob_threshold_bytes: Option<u64>,
    #[serde(default)]
    principals: Option<Vec<PrincipalFile>>,
    #[serde(default)]
    namespace_quotas: Option<BTreeMap<String, QuotaFile>>,
    #[serde(default)]
    encryption: Option<EncryptionFile>,
}

/// Returns the built-in configuration used when no `--config` is given.
pub(crate) fn defaults(port_override: Option<u16>) -> ResolvedConfig {
    ResolvedConfig {
        port: port_override.unwrap_or(DEFAULT_PORT),
        limits: Limits::default(),
        max_disk_bytes: DEFAULT_MAX_DISK_BYTES,
        blob_threshold_bytes: DEFAULT_BLOB_THRESHOLD_BYTES,
        namespace_quotas: BTreeMap::new(),
        keyring: None,
        principals: Vec::new(),
    }
}

/// Parses a configuration file from JSON text.
fn parse_config_text(text: &str) -> Result<ConfigFile, DaemonError> {
    let value: serde_json::Value = serde_json::from_str(text)
        .map_err(|error| DaemonError::Config(format!("invalid config JSON: {error}")))?;
    if !value.is_object() {
        return Err(DaemonError::Config(
            "invalid config JSON: config file must contain a JSON object".to_string(),
        ));
    }
    serde_json::from_value::<ConfigFile>(value)
        .map_err(|error| DaemonError::Config(format!("invalid config JSON: {error}")))
}

/// Loads, parses, and validates a configuration file.
pub(crate) fn load_config_file(
    path: &Path,
    port_override: Option<u16>,
) -> Result<ResolvedConfig, DaemonError> {
    let text = std::fs::read_to_string(path).map_err(|error| {
        DaemonError::Config(format!(
            "cannot read config file {}: {error}",
            path.display()
        ))
    })?;
    let file = parse_config_text(&text).map_err(|error| with_path(error, path))?;
    file.resolve(port_override)
        .map_err(|error| with_path(error, path))
}

fn with_path(error: DaemonError, path: &Path) -> DaemonError {
    match error {
        DaemonError::Config(message) => {
            DaemonError::Config(format!("{}: {message}", path.display()))
        }
        other => other,
    }
}

impl ConfigFile {
    fn resolve(self, port_override: Option<u16>) -> Result<ResolvedConfig, DaemonError> {
        let mut limits = Limits::default();
        if let Some(file_limits) = self.limits {
            if let Some(value) = file_limits.max_entry_bytes {
                limits.max_entry_bytes = value;
            }
            if let Some(value) = file_limits.max_ttl_ms {
                limits.max_ttl_ms = value;
            }
            if let Some(value) = file_limits.max_stale_ms {
                limits.max_stale_ms = value;
            }
            if let Some(value) = file_limits.max_memory_bytes {
                limits.max_memory_bytes = value;
            }
            if let Some(value) = file_limits.max_tags {
                limits.max_tags = value;
            }
            if let Some(value) = file_limits.max_subjects {
                limits.max_subjects = value;
            }
        }
        // Top-level aliases override the nested limits object.
        if let Some(value) = self.max_entry_bytes {
            limits.max_entry_bytes = value;
        }
        if let Some(value) = self.max_ttl_ms {
            limits.max_ttl_ms = value;
        }
        if let Some(value) = self.max_stale_ms {
            limits.max_stale_ms = value;
        }
        if let Some(value) = self.max_memory_bytes {
            limits.max_memory_bytes = value;
        }
        if limits.max_entry_bytes == 0 {
            return Err(DaemonError::Config(
                "limits.max_entry_bytes must be greater than 0".to_string(),
            ));
        }
        if limits.max_ttl_ms == 0 {
            return Err(DaemonError::Config(
                "limits.max_ttl_ms must be greater than 0".to_string(),
            ));
        }

        let namespace_quotas = resolve_quotas(self.namespace_quotas)?;
        let keyring = resolve_keyring(self.encryption)?;
        let principals = resolve_principals(self.principals.unwrap_or_default())?;

        Ok(ResolvedConfig {
            port: port_override.or(self.port).unwrap_or(DEFAULT_PORT),
            limits,
            max_disk_bytes: self.max_disk_bytes.unwrap_or(DEFAULT_MAX_DISK_BYTES),
            blob_threshold_bytes: self
                .blob_threshold_bytes
                .unwrap_or(DEFAULT_BLOB_THRESHOLD_BYTES),
            namespace_quotas,
            keyring,
            principals,
        })
    }
}

fn resolve_quotas(
    quotas: Option<BTreeMap<String, QuotaFile>>,
) -> Result<BTreeMap<String, NamespaceQuota>, DaemonError> {
    let Some(quotas) = quotas else {
        return Ok(BTreeMap::new());
    };
    let mut resolved = BTreeMap::new();
    for (pattern, quota) in quotas {
        validate_namespace_scope(&pattern).map_err(|error| {
            DaemonError::Config(format!(
                "invalid namespace_quotas key '{pattern}': {}",
                error.message()
            ))
        })?;
        resolved.insert(
            pattern,
            NamespaceQuota {
                max_bytes: quota.max_bytes,
                max_entries: quota.max_entries,
            },
        );
    }
    Ok(resolved)
}

fn resolve_keyring(encryption: Option<EncryptionFile>) -> Result<Option<KeyRing>, DaemonError> {
    let Some(encryption) = encryption else {
        return Ok(None);
    };
    if !encryption.enabled.unwrap_or(false) {
        return Ok(None);
    }
    let active_key = encryption.active_key.ok_or_else(|| {
        DaemonError::Config(
            "encryption.active_key is required when encryption is enabled".to_string(),
        )
    })?;
    let keys = encryption.keys.ok_or_else(|| {
        DaemonError::Config("encryption.keys is required when encryption is enabled".to_string())
    })?;
    KeyRing::from_hex(&active_key, &keys)
        .map(Some)
        .map_err(|error| {
            DaemonError::Config(format!(
                "invalid encryption configuration: {}",
                error.message()
            ))
        })
}

fn resolve_principals(
    principals: Vec<PrincipalFile>,
) -> Result<Vec<ConfiguredPrincipal>, DaemonError> {
    let mut names = HashSet::new();
    let mut token_digests = HashSet::new();
    let mut resolved = Vec::with_capacity(principals.len());
    for principal in principals {
        let PrincipalFile {
            name,
            token,
            namespaces,
            admin,
        } = principal;
        if name.is_empty() {
            return Err(DaemonError::Config(
                "principal name must not be empty".to_string(),
            ));
        }
        if name.chars().any(char::is_control) {
            return Err(DaemonError::Config(format!(
                "principal name '{name}' must not contain control characters"
            )));
        }
        if !names.insert(name.clone()) {
            return Err(DaemonError::Config(format!(
                "duplicate principal name '{name}'"
            )));
        }
        if token.is_empty() {
            return Err(DaemonError::Config(format!(
                "principal '{name}' token must not be empty"
            )));
        }
        if !token.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
            return Err(DaemonError::Config(format!(
                "principal '{name}' token must be ASCII printable non-space characters (0x21..=0x7e: no whitespace, controls, or DEL)"
            )));
        }
        if !token_digests.insert(token_digest(&token)) {
            return Err(DaemonError::Config(format!(
                "principal '{name}' has a token that is already used by another principal"
            )));
        }
        for scope in &namespaces {
            validate_namespace_scope(scope).map_err(|error| {
                DaemonError::Config(format!(
                    "principal '{name}' has invalid namespace scope '{scope}': {}",
                    error.message()
                ))
            })?;
        }
        resolved.push(ConfiguredPrincipal {
            name,
            token,
            namespaces,
            admin,
        });
    }
    Ok(resolved)
}

/// Generates the built-in admin principal and bearer token for generated-token mode.
pub(crate) fn generate_local_admin() -> Result<(ConfiguredPrincipal, String), DaemonError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| DaemonError::Random(format!("OS random source failed: {error}")))?;
    let token = hex::encode(bytes);
    let principal = ConfiguredPrincipal {
        name: "local-admin".to_string(),
        token: token.clone(),
        namespaces: vec!["*".to_string()],
        admin: true,
    };
    Ok((principal, token))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(text: &str) -> Result<ResolvedConfig, DaemonError> {
        parse_config_text(text)?.resolve(None)
    }

    fn config_error(text: &str) -> String {
        match resolve(text) {
            Err(DaemonError::Config(message)) => message,
            other => panic!("expected config error, got {other:?}"),
        }
    }

    fn principal_json(name: &str, token: &str, scopes: &str, admin: bool) -> String {
        format!(r#"{{"name":"{name}","token":"{token}","namespaces":{scopes},"admin":{admin}}}"#)
    }

    fn key_hex(byte: u8) -> String {
        format!("{byte:02x}").repeat(32)
    }

    #[test]
    fn empty_config_uses_specification_defaults() {
        let config = resolve("{}").unwrap();
        assert_eq!(config.port, 0);
        assert_eq!(config.limits, Limits::default());
        assert_eq!(config.limits.max_entry_bytes, 16 * 1024 * 1024);
        assert_eq!(config.limits.max_ttl_ms, 7 * 24 * 60 * 60 * 1000);
        assert_eq!(config.limits.max_stale_ms, 24 * 60 * 60 * 1000);
        assert_eq!(config.limits.max_memory_bytes, 64 * 1024 * 1024);
        assert_eq!(config.limits.max_tags, 32);
        assert_eq!(config.limits.max_subjects, 32);
        assert_eq!(config.max_disk_bytes, 1024 * 1024 * 1024);
        assert_eq!(config.blob_threshold_bytes, 64 * 1024);
        assert!(config.namespace_quotas.is_empty());
        assert!(config.keyring.is_none());
        assert!(config.principals.is_empty());

        let builtin = defaults(None);
        assert_eq!(builtin.port, 0);
        assert_eq!(builtin.limits, Limits::default());
        assert_eq!(builtin.max_disk_bytes, 1024 * 1024 * 1024);
        assert_eq!(builtin.blob_threshold_bytes, 64 * 1024);
    }

    #[test]
    fn port_override_wins_over_config_port() {
        let config = resolve(r#"{"port": 41234}"#).unwrap();
        assert_eq!(config.port, 41234);
        let file = parse_config_text(r#"{"port": 41234}"#).unwrap();
        assert_eq!(file.resolve(Some(5000)).unwrap().port, 5000);
        assert_eq!(defaults(Some(0)).port, 0);
        assert!(!config_error(r#"{"port": -1}"#).is_empty());
        assert!(config_error(r#"{"port": 70000}"#).contains("invalid config JSON"));
        assert!(config_error(r#"{"port": "8080"}"#).contains("invalid config JSON"));
    }

    #[test]
    fn nested_limits_are_partial_and_defaults_fill_the_rest() {
        let config = resolve(
            r#"{
                "limits": {
                    "max_entry_bytes": 1024,
                    "max_ttl_ms": 5000,
                    "max_stale_ms": 100,
                    "max_memory_bytes": 0,
                    "max_tags": 2,
                    "max_subjects": 3
                }
            }"#,
        )
        .unwrap();
        assert_eq!(config.limits.max_entry_bytes, 1024);
        assert_eq!(config.limits.max_ttl_ms, 5000);
        assert_eq!(config.limits.max_stale_ms, 100);
        assert_eq!(config.limits.max_memory_bytes, 0);
        assert_eq!(config.limits.max_tags, 2);
        assert_eq!(config.limits.max_subjects, 3);

        let partial = resolve(r#"{"limits": {"max_entry_bytes": 2048}}"#).unwrap();
        assert_eq!(partial.limits.max_entry_bytes, 2048);
        assert_eq!(partial.limits.max_ttl_ms, Limits::default().max_ttl_ms);
        assert_eq!(
            partial.limits.max_memory_bytes,
            Limits::default().max_memory_bytes
        );
        assert_eq!(partial.limits.max_tags, 32);
    }

    #[test]
    fn top_level_limit_aliases_override_nested_limits() {
        let config = resolve(
            r#"{
                "limits": {"max_entry_bytes": 10, "max_ttl_ms": 20, "max_stale_ms": 30, "max_memory_bytes": 40},
                "max_entry_bytes": 11,
                "max_ttl_ms": 21,
                "max_stale_ms": 0,
                "max_memory_bytes": 0
            }"#,
        )
        .unwrap();
        assert_eq!(config.limits.max_entry_bytes, 11);
        assert_eq!(config.limits.max_ttl_ms, 21);
        assert_eq!(config.limits.max_stale_ms, 0);
        assert_eq!(config.limits.max_memory_bytes, 0);

        let aliases_only = resolve(
            r#"{"max_entry_bytes": 1024, "max_ttl_ms": 5, "max_stale_ms": 6, "max_memory_bytes": 7}"#,
        )
        .unwrap();
        assert_eq!(aliases_only.limits.max_entry_bytes, 1024);
        assert_eq!(aliases_only.limits.max_ttl_ms, 5);
        assert_eq!(aliases_only.limits.max_stale_ms, 6);
        assert_eq!(aliases_only.limits.max_memory_bytes, 7);
        assert_eq!(aliases_only.limits.max_tags, 32);
    }

    #[test]
    fn invalid_limits_are_rejected() {
        assert!(config_error(r#"{"limits": {"max_entry_bytes": 0}}"#).contains("max_entry_bytes"));
        assert!(config_error(r#"{"max_entry_bytes": 0}"#).contains("max_entry_bytes"));
        assert!(config_error(r#"{"limits": {"max_ttl_ms": 0}}"#).contains("max_ttl_ms"));
        assert!(config_error(r#"{"max_ttl_ms": 0}"#).contains("max_ttl_ms"));
        // max_memory_bytes == 0 disables L1 and max_stale_ms == 0 disables stale serving.
        assert!(resolve(r#"{"max_memory_bytes": 0, "max_stale_ms": 0}"#).is_ok());
        assert!(config_error(r#"{"limits": {"bogus": 1}}"#).contains("unknown field"));
        assert!(
            config_error(r#"{"limits": {"encryption_enabled": true}}"#).contains("unknown field")
        );
    }

    #[test]
    fn unknown_top_level_fields_are_rejected() {
        let message = config_error(r#"{"unknown_field": 1}"#);
        assert!(message.contains("unknown field"));
        assert!(message.contains("unknown_field"));
        assert!(
            config_error(r#"{"limits": {"max_tags": 1}, "extra": {}}"#).contains("unknown field")
        );
    }

    #[test]
    fn invalid_json_and_non_object_config_are_rejected() {
        assert!(config_error("{not json").contains("invalid config JSON"));
        assert!(config_error("[]").contains("invalid config JSON"));
        assert!(config_error(r#""string""#).contains("invalid config JSON"));
        assert!(config_error(r#"{"port": 0} trailing"#).contains("invalid config JSON"));
    }

    #[test]
    fn disk_settings_parse() {
        let config = resolve(r#"{"max_disk_bytes": 12345, "blob_threshold_bytes": 4096}"#).unwrap();
        assert_eq!(config.max_disk_bytes, 12345);
        assert_eq!(config.blob_threshold_bytes, 4096);
        assert!(config_error(r#"{"max_disk_bytes": -1}"#).contains("invalid config JSON"));
        assert!(config_error(r#"{"blob_threshold_bytes": "big"}"#).contains("invalid config JSON"));
    }

    #[test]
    fn namespace_quotas_parse_and_validate_patterns() {
        let config = resolve(
            r#"{
                "namespace_quotas": {
                    "tenant:acme/*": {"max_bytes": 10485760, "max_entries": 1000},
                    "exact": {"max_bytes": 5},
                    "*": {"max_entries": 7},
                    "empty": {}
                }
            }"#,
        )
        .unwrap();
        assert_eq!(config.namespace_quotas.len(), 4);
        let quota = config.namespace_quotas.get("tenant:acme/*").unwrap();
        assert_eq!(quota.max_bytes, Some(10_485_760));
        assert_eq!(quota.max_entries, Some(1000));
        let exact = config.namespace_quotas.get("exact").unwrap();
        assert_eq!(exact.max_bytes, Some(5));
        assert_eq!(exact.max_entries, None);
        let wildcard = config.namespace_quotas.get("*").unwrap();
        assert_eq!(wildcard.max_bytes, None);
        assert_eq!(wildcard.max_entries, Some(7));

        for bad in ["", "/*", "bad scope", "bad*", "a/", "a..b", "a//*"] {
            let text = format!(r#"{{"namespace_quotas": {{"{bad}": {{"max_bytes": 1}}}}}}"#);
            let message = config_error(&text);
            assert!(
                message.contains("invalid namespace_quotas key"),
                "pattern {bad:?} should be rejected: {message}"
            );
        }
        assert!(
            config_error(r#"{"namespace_quotas": {"a": {"max_bites": 1}}}"#)
                .contains("unknown field")
        );
        assert!(
            config_error(r#"{"namespace_quotas": {"a": {"max_bytes": -1}}}"#)
                .contains("invalid config JSON")
        );
    }

    #[test]
    fn principals_parse_with_all_fields() {
        let text = format!(
            r#"{{"principals": [{}, {}, {}]}}"#,
            principal_json("alice", "tok-a", r#"["tenant:acme/*", "shared"]"#, false),
            principal_json("bob", "tok-b", r#"["*"]"#, true),
            principal_json("root", "tok-c", r#"[]"#, true),
        );
        let config = resolve(&text).unwrap();
        assert_eq!(config.principals.len(), 3);
        assert_eq!(config.principals[0].name, "alice");
        assert_eq!(config.principals[1].token, "tok-b");
        assert!(config.principals[1].admin);
        assert_eq!(
            config.principals[0].namespaces,
            vec!["tenant:acme/*", "shared"]
        );
        let debug = format!("{:?}", config.principals);
        assert!(debug.contains("alice"));
        assert!(!debug.contains("tok-a"));
        assert!(!debug.contains("tok-b"));
    }

    #[test]
    fn principals_reject_missing_unknown_and_invalid_fields() {
        assert!(
            config_error(r#"{"principals": [{"name":"a","token":"t","namespaces":["*"]}]}"#)
                .contains("invalid config JSON")
        );
        assert!(config_error(
            r#"{"principals": [{"name":"a","token":"t","namespaces":["*"],"admin":false,"extra":1}]}"#
        )
        .contains("unknown field"));
        assert!(
            config_error(r#"{"principals": [{"name":"a","token":"t","admin":false}]}"#)
                .contains("invalid config JSON")
        );
        assert!(config_error(r#"{"principals": {}}"#).contains("invalid config JSON"));
    }

    #[test]
    fn principal_names_must_be_non_empty_and_unique() {
        let duplicate = format!(
            r#"{{"principals": [{}, {}]}}"#,
            principal_json("alice", "tok-a", r#"["*"]"#, false),
            principal_json("alice", "tok-b", r#"["*"]"#, false),
        );
        assert!(config_error(&duplicate).contains("duplicate principal name"));
        let empty_name = format!(
            r#"{{"principals": [{}]}}"#,
            principal_json("", "tok-a", r#"["*"]"#, false)
        );
        assert!(config_error(&empty_name).contains("name must not be empty"));
        let control_name = format!(
            r#"{{"principals": [{}]}}"#,
            principal_json("a\\nb", "tok-a", r#"["*"]"#, false)
        );
        assert!(config_error(&control_name).contains("control characters"));
    }

    #[test]
    fn principal_tokens_must_be_non_empty_unique_and_bearer_safe() {
        let duplicate = format!(
            r#"{{"principals": [{}, {}]}}"#,
            principal_json("alice", "same-token", r#"["*"]"#, false),
            principal_json("bob", "same-token", r#"["*"]"#, false),
        );
        let message = config_error(&duplicate);
        assert!(message.contains("already used"));
        assert!(!message.contains("same-token"));

        let empty = format!(
            r#"{{"principals": [{}]}}"#,
            principal_json("alice", "", r#"["*"]"#, false)
        );
        assert!(config_error(&empty).contains("token must not be empty"));

        for bad_token in ["has space", "has\\ttab", "has\\nnewline", "caf\\u00e9"] {
            let text = format!(
                r#"{{"principals": [{}]}}"#,
                principal_json("alice", bad_token, r#"["*"]"#, false)
            );
            let message = config_error(&text);
            assert!(
                message.contains("token must be ASCII"),
                "token {bad_token:?} should be rejected: {message}"
            );
            assert!(!message.contains(bad_token));
        }
    }

    #[test]
    fn principal_tokens_reject_every_control_space_del_and_non_ascii_byte() {
        let mut rejected_bytes: Vec<u32> = (0x00u32..=0x20).collect();
        rejected_bytes.push(0x7f);
        for value in rejected_bytes {
            let character = char::from_u32(value).unwrap();
            let token = format!("tok{character}abc");
            let text = serde_json::json!({
                "principals": [{"name": "admin", "token": token, "namespaces": ["*"], "admin": true}]
            })
            .to_string();
            let message = config_error(&text);
            assert!(
                message.contains("principal 'admin' token"),
                "byte 0x{value:02x} must name the token field: {message}"
            );
            assert!(message.contains("0x21..=0x7e"), "message: {message}");
            assert!(!message.contains(&token), "message must not echo token");
        }

        for bad in [
            "caf\u{e9}",
            "tok\u{80}abc",
            "tok\u{2028}sep",
            "tok\u{feff}bom",
        ] {
            let text = serde_json::json!({
                "principals": [{"name": "admin", "token": bad, "namespaces": ["*"], "admin": true}]
            })
            .to_string();
            assert!(config_error(&text).contains("0x21..=0x7e"), "token {bad:?}");
        }
    }

    #[test]
    fn principal_tokens_accept_all_printable_non_space_ascii() {
        let all_printable: String = (0x21u8..=0x7e).map(char::from).collect();
        for token in [
            all_printable.as_str(),
            "!#%A-Za-z0-9",
            "~!@#$%^&*()-_=+[]{}:,.?/",
        ] {
            let text = serde_json::json!({
                "principals": [{"name": "admin", "token": token, "namespaces": ["*"], "admin": true}]
            })
            .to_string();
            let config = resolve(&text).unwrap();
            assert_eq!(config.principals[0].token, token);
        }
    }

    #[test]
    fn principal_scopes_are_validated() {
        for bad in ["", "/*", "bad scope", "bad*", "a/../*", "a//*"] {
            let text = format!(
                r#"{{"principals": [{}]}}"#,
                principal_json("alice", "tok", &format!(r#"["{bad}"]"#), false)
            );
            let message = config_error(&text);
            assert!(
                message.contains("invalid namespace scope"),
                "scope {bad:?} should be rejected: {message}"
            );
        }
        for good in [
            "*",
            "tenant:acme",
            "tenant:acme/*",
            "a/b/c/*",
            "Tenant_1.a-b:c",
        ] {
            let text = format!(
                r#"{{"principals": [{}]}}"#,
                principal_json("alice", "tok", &format!(r#"["{good}"]"#), false)
            );
            assert!(resolve(&text).is_ok(), "scope {good:?} should be accepted");
        }
    }

    #[test]
    fn encryption_enabled_builds_keyring_and_redacts_keys() {
        let key = key_hex(0xab);
        let text = format!(
            r#"{{"encryption": {{"enabled": true, "active_key": "k1", "keys": {{"k1": "{key}", "old": "{}"}}}}}}"#,
            key_hex(0x01)
        );
        let config = resolve(&text).unwrap();
        let ring = config.keyring.as_ref().expect("keyring");
        assert_eq!(ring.active_key_id, "k1");
        assert_eq!(ring.keys.len(), 2);
        assert_eq!(ring.keys["k1"], [0xab; 32]);
        let debug = format!("{:?}", config.keyring);
        assert!(debug.contains("k1"));
        assert!(!debug.to_lowercase().contains(&"ab".repeat(32)));
        assert!(!debug.to_lowercase().contains(&"01".repeat(32)));
    }

    #[test]
    fn encryption_disabled_ignores_keys_and_never_builds_keyring() {
        let config = resolve(
            r#"{"encryption": {"enabled": false, "active_key": "k1", "keys": {"k1": "not-hex"}}}"#,
        )
        .unwrap();
        assert!(config.keyring.is_none());

        let without_enabled = resolve(r#"{"encryption": {}}"#).unwrap();
        assert!(without_enabled.keyring.is_none());

        let keys_only =
            resolve(r#"{"encryption": {"active_key": "k1", "keys": {"k1": "not-hex"}}}"#).unwrap();
        assert!(keys_only.keyring.is_none());
    }

    #[test]
    fn encryption_enabled_rejects_invalid_keys_without_leaking_material() {
        let good = key_hex(0xcd);
        let bad_cases = [
            r#"{"encryption": {"enabled": true, "active_key": "k1", "keys": {"k1": "short"}}}"#
                .to_string(),
            format!(
                r#"{{"encryption": {{"enabled": true, "active_key": "k1", "keys": {{"k1": "zz{}"}}}}}}"#,
                "11".repeat(31)
            ),
            format!(
                r#"{{"encryption": {{"enabled": true, "active_key": "missing", "keys": {{"k1": "{good}"}}}}}}"#
            ),
            r#"{"encryption": {"enabled": true, "active_key": "k1", "keys": {}}}"#.to_string(),
            r#"{"encryption": {"enabled": true, "active_key": "k1"}}"#.to_string(),
            r#"{"encryption": {"enabled": true, "keys": {"k1": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}}"#.to_string(),
            r#"{"encryption": {"enabled": true}}"#.to_string(),
        ];
        for text in bad_cases {
            let message = config_error(&text);
            assert!(
                message.contains("encryption"),
                "expected encryption error for {text}: {message}"
            );
            assert!(!message.contains(&good));
        }

        let bad_hex = format!("zz{}", "11".repeat(31));
        let message = config_error(&format!(
            r#"{{"encryption": {{"enabled": true, "active_key": "k1", "keys": {{"k1": "{bad_hex}"}}}}}}"#
        ));
        assert!(!message.contains(&bad_hex));

        assert!(config_error(
            r#"{"encryption": {"enabled": true, "active_key": "k1", "keys": {"k1": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}, "extra": 1}}"#
        )
        .contains("unknown field"));
    }

    #[test]
    fn full_config_parses_all_sections_together() {
        let key = key_hex(0x5a);
        let text = format!(
            r#"{{
                "port": 0,
                "limits": {{"max_entry_bytes": 1024, "max_tags": 4}},
                "max_ttl_ms": 2000,
                "max_disk_bytes": 999,
                "blob_threshold_bytes": 100,
                "principals": [{}],
                "namespace_quotas": {{"tenant:acme/*": {{"max_bytes": 500, "max_entries": 3}}}},
                "encryption": {{"enabled": true, "active_key": "k1", "keys": {{"k1": "{key}"}}}}
            }}"#,
            principal_json("admin", "secret-token", r#"["*"]"#, true)
        );
        let config = resolve(&text).unwrap();
        assert_eq!(config.limits.max_entry_bytes, 1024);
        assert_eq!(config.limits.max_tags, 4);
        assert_eq!(config.limits.max_ttl_ms, 2000);
        assert_eq!(config.max_disk_bytes, 999);
        assert_eq!(config.blob_threshold_bytes, 100);
        assert_eq!(config.principals.len(), 1);
        assert!(config.keyring.is_some());
        assert_eq!(
            config.namespace_quotas["tenant:acme/*"].max_entries,
            Some(3)
        );
        let debug = format!("{config:?}");
        assert!(!debug.contains("secret-token"));
    }

    #[test]
    fn generated_local_admin_is_random_admin_with_wildcard_scope() {
        let (principal, token) = generate_local_admin().unwrap();
        assert_eq!(principal.name, "local-admin");
        assert_eq!(principal.namespaces, vec!["*"]);
        assert!(principal.admin);
        assert_eq!(principal.token, token);
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|character| character.is_ascii_hexdigit()));
        assert!(token
            .chars()
            .all(|character| !character.is_ascii_uppercase()));
        let (_, second) = generate_local_admin().unwrap();
        assert_ne!(token, second);
        let debug = format!("{principal:?}");
        assert!(!debug.contains(&token));
    }

    #[test]
    fn load_config_file_reports_path_and_errors() {
        let dir = std::env::temp_dir().join(format!(
            "agentcache-daemon-config-test-{}-{}",
            std::process::id(),
            agentcache_protocol::unix_time_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.json");
        let message = load_config_file(&missing, None).unwrap_err().to_string();
        assert!(message.contains("cannot read config file"));

        let bad = dir.join("bad.json");
        std::fs::write(&bad, r#"{"limits": {"max_ttl_ms": 0}}"#).unwrap();
        let message = load_config_file(&bad, None).unwrap_err().to_string();
        assert!(message.contains("bad.json"));
        assert!(message.contains("max_ttl_ms"));

        let good = dir.join("good.json");
        std::fs::write(&good, r#"{"port": 1234}"#).unwrap();
        let resolved = load_config_file(&good, Some(4321)).unwrap();
        assert_eq!(resolved.port, 4321);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
