//! Entry model: provenance, metadata, values, and entry state classification.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::CacheError;
use crate::generation::GenerationTracker;

/// Default content type for entries that do not specify one.
pub const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";
/// Length in hexadecimal characters of an entry version (16 random bytes).
pub const VERSION_HEX_LEN: usize = 32;
/// Length in hexadecimal characters of an entry checksum (SHA-256).
pub const CHECKSUM_HEX_LEN: usize = 64;
/// Maximum `Provenance::source` length in bytes.
pub const MAX_PROVENANCE_SOURCE_BYTES: usize = 256;
/// Maximum `Provenance::producer` length in bytes.
pub const MAX_PROVENANCE_PRODUCER_BYTES: usize = 128;
/// Maximum `Provenance::uri` length in bytes.
pub const MAX_PROVENANCE_URI_BYTES: usize = 512;

/// Trust level of the origin of a cached value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Verified trusted source.
    Trusted,
    /// Internal system source.
    Internal,
    /// External third-party source.
    External,
    /// Unverified source. This is the default.
    #[default]
    Untrusted,
}

/// Data sensitivity classification of a cached value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    /// Public data.
    Public,
    /// Internal data. This is the default.
    #[default]
    Internal,
    /// Confidential data.
    Confidential,
    /// Restricted data. Persisting restricted data to disk requires encryption.
    Restricted,
}

/// Provenance and trust metadata attached to an entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Provenance {
    /// Source of the value, at most 256 bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Producer of the value, at most 128 bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub producer: Option<String>,
    /// URI describing the value, at most 512 bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// Time the value was retrieved from its source, in milliseconds since the
    /// Unix epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retrieved_at_ms: Option<u64>,
    /// Trust level of the value. Defaults to [`Trust::Untrusted`].
    pub trust: Trust,
    /// Sensitivity classification of the value. Defaults to
    /// [`Sensitivity::Internal`].
    pub sensitivity: Sensitivity,
}

impl Provenance {
    /// Validates the length bounds of the provenance fields.
    pub fn validate(&self) -> Result<(), CacheError> {
        if let Some(source) = &self.source {
            if source.len() > MAX_PROVENANCE_SOURCE_BYTES {
                return Err(CacheError::invalid_input(format!(
                    "provenance.source must be at most {MAX_PROVENANCE_SOURCE_BYTES} bytes"
                )));
            }
        }
        if let Some(producer) = &self.producer {
            if producer.len() > MAX_PROVENANCE_PRODUCER_BYTES {
                return Err(CacheError::invalid_input(format!(
                    "provenance.producer must be at most {MAX_PROVENANCE_PRODUCER_BYTES} bytes"
                )));
            }
        }
        if let Some(uri) = &self.uri {
            if uri.len() > MAX_PROVENANCE_URI_BYTES {
                return Err(CacheError::invalid_input(format!(
                    "provenance.uri must be at most {MAX_PROVENANCE_URI_BYTES} bytes"
                )));
            }
        }
        Ok(())
    }
}

/// Metadata stored with every cached entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryMeta {
    /// Media type of the value; defaults to `application/octet-stream`.
    pub content_type: String,
    /// Plaintext value length in bytes.
    pub size_bytes: u64,
    /// Creation time in milliseconds since the Unix epoch.
    pub created_at_ms: u64,
    /// Exclusive end of the fresh window.
    pub fresh_until_ms: u64,
    /// Exclusive end of the stale window; `None` when no stale window exists.
    #[serde(default)]
    pub stale_until_ms: Option<u64>,
    /// Entry version: 32 lowercase hexadecimal characters from 16 OS random
    /// bytes, regenerated on every write.
    pub version: String,
    /// Lowercase hexadecimal SHA-256 of the plaintext value.
    pub checksum: String,
    /// Deduplicated tags attached to the entry.
    pub tags: Vec<String>,
    /// Deduplicated data subjects attached to the entry.
    pub subjects: Vec<String>,
    /// Provenance and trust metadata.
    pub provenance: Provenance,
    /// True when the entry was persisted to disk.
    pub persisted: bool,
    /// Namespace generation captured when the entry was written.
    pub namespace_generation: u64,
    /// Tag generations captured when the entry was written.
    pub tag_generations: BTreeMap<String, u64>,
    /// Subject generations captured when the entry was written.
    pub subject_generations: BTreeMap<String, u64>,
}

/// A cached entry: metadata plus plaintext value bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Entry metadata.
    pub meta: EntryMeta,
    /// Plaintext value bytes.
    pub value: Vec<u8>,
}

/// Classification of an entry at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    /// Generation snapshots are current and `now_ms < fresh_until_ms`.
    Fresh,
    /// Generation snapshots are current and the entry is inside its stale
    /// window: `fresh_until_ms <= now_ms < stale_until_ms`.
    Stale,
    /// Generation snapshots are current but the fresh and stale windows have
    /// both elapsed.
    Expired,
    /// At least one generation snapshot is older than the current generation.
    Invalid,
}

impl EntryState {
    /// Returns true for [`EntryState::Fresh`] and [`EntryState::Stale`].
    pub fn is_serveable(self) -> bool {
        matches!(self, Self::Fresh | Self::Stale)
    }
}

impl Entry {
    /// Computes the checksum of the plaintext value.
    pub fn compute_checksum(&self) -> String {
        crate::key::sha256_hex(&self.value)
    }

    /// Returns true when `meta.checksum` equals the SHA-256 of `value`.
    pub fn verify_checksum(&self) -> bool {
        self.meta
            .checksum
            .eq_ignore_ascii_case(&self.compute_checksum())
    }

    /// Classifies this entry for `namespace` at `now_ms`.
    ///
    /// Generation mismatches take precedence over timestamps: an entry with a
    /// stale generation snapshot is always [`EntryState::Invalid`], even when
    /// its timestamps would otherwise make it fresh or stale.
    pub fn state(
        &self,
        namespace: &str,
        now_ms: u64,
        generations: &GenerationTracker,
    ) -> EntryState {
        classify_entry(self, namespace, now_ms, generations)
    }
}

/// Classifies an entry for `namespace` at `now_ms`.
///
/// The entry is [`EntryState::Invalid`] when any snapshot generation is less
/// than the current generation for the namespace, a tag, or a subject. It is
/// [`EntryState::Invalid`] even if its timestamps have also elapsed.
///
/// Otherwise:
///
/// - `now_ms < fresh_until_ms` is [`EntryState::Fresh`];
/// - `fresh_until_ms <= now_ms < stale_until_ms` is [`EntryState::Stale`]
///   when a stale window exists;
/// - anything later is [`EntryState::Expired`].
pub fn classify_entry(
    entry: &Entry,
    namespace: &str,
    now_ms: u64,
    generations: &GenerationTracker,
) -> EntryState {
    if !generations.is_current(namespace, &entry.meta) {
        return EntryState::Invalid;
    }
    if now_ms < entry.meta.fresh_until_ms {
        return EntryState::Fresh;
    }
    if let Some(stale_until_ms) = entry.meta.stale_until_ms {
        if now_ms < stale_until_ms {
            return EntryState::Stale;
        }
    }
    EntryState::Expired
}

/// Generates a new entry version from 16 OS random bytes.
///
/// The result is 32 lowercase hexadecimal characters. Returns
/// [`CacheError::Internal`] if the operating system random source fails.
pub fn generate_version() -> Result<String, CacheError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| CacheError::Internal(format!("OS random source failed: {error}")))?;
    Ok(hex::encode(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::GenerationRecord;
    use std::collections::HashSet;

    fn sample_meta() -> EntryMeta {
        let mut meta = blank_meta();
        meta.size_bytes = 5;
        meta.created_at_ms = 1000;
        meta.fresh_until_ms = 1100;
        meta.stale_until_ms = Some(1150);
        meta.version = "0".repeat(32);
        meta.checksum = crate::key::sha256_hex(b"value");
        meta.tags = vec!["tag".to_string()];
        meta.subjects = vec!["subject".to_string()];
        meta.persisted = true;
        meta.tag_generations = BTreeMap::from([("tag".to_string(), 0)]);
        meta.subject_generations = BTreeMap::from([("subject".to_string(), 0)]);
        meta
    }

    fn blank_meta() -> EntryMeta {
        EntryMeta {
            content_type: DEFAULT_CONTENT_TYPE.to_string(),
            size_bytes: 0,
            created_at_ms: 0,
            fresh_until_ms: 0,
            stale_until_ms: None,
            version: String::new(),
            checksum: String::new(),
            tags: Vec::new(),
            subjects: Vec::new(),
            provenance: Provenance::default(),
            persisted: false,
            namespace_generation: 0,
            tag_generations: BTreeMap::new(),
            subject_generations: BTreeMap::new(),
        }
    }

    fn entry(value: &[u8], fresh_until_ms: u64, stale_until_ms: Option<u64>) -> Entry {
        let mut meta = blank_meta();
        meta.size_bytes = value.len() as u64;
        meta.fresh_until_ms = fresh_until_ms;
        meta.stale_until_ms = stale_until_ms;
        meta.checksum = crate::key::sha256_hex(value);
        Entry {
            meta,
            value: value.to_vec(),
        }
    }

    #[test]
    fn provenance_defaults_and_wire_names() {
        let provenance = Provenance::default();
        assert_eq!(provenance.trust, Trust::Untrusted);
        assert_eq!(provenance.sensitivity, Sensitivity::Internal);
        assert_eq!(provenance.source, None);
        assert_eq!(
            serde_json::to_value(&provenance).unwrap(),
            serde_json::json!({"trust": "untrusted", "sensitivity": "internal"})
        );
        for (variant, name) in [
            (Trust::Trusted, "trusted"),
            (Trust::Internal, "internal"),
            (Trust::External, "external"),
            (Trust::Untrusted, "untrusted"),
        ] {
            assert_eq!(
                serde_json::to_string(&variant).unwrap(),
                format!("\"{name}\"")
            );
        }
        for (variant, name) in [
            (Sensitivity::Public, "public"),
            (Sensitivity::Internal, "internal"),
            (Sensitivity::Confidential, "confidential"),
            (Sensitivity::Restricted, "restricted"),
        ] {
            assert_eq!(
                serde_json::to_string(&variant).unwrap(),
                format!("\"{name}\"")
            );
        }
        let parsed: Provenance = serde_json::from_str(
            r#"{"source":"s","producer":"p","uri":"u","retrieved_at_ms":5,"trust":"external","sensitivity":"restricted"}"#,
        )
        .unwrap();
        assert_eq!(parsed.source.as_deref(), Some("s"));
        assert_eq!(parsed.producer.as_deref(), Some("p"));
        assert_eq!(parsed.uri.as_deref(), Some("u"));
        assert_eq!(parsed.retrieved_at_ms, Some(5));
        assert_eq!(parsed.trust, Trust::External);
        assert_eq!(parsed.sensitivity, Sensitivity::Restricted);
        let empty: Provenance = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, Provenance::default());
    }

    #[test]
    fn provenance_validation_enforces_lengths() {
        let ok = Provenance {
            source: Some("s".repeat(256)),
            producer: Some("p".repeat(128)),
            uri: Some("u".repeat(512)),
            ..Provenance::default()
        };
        assert!(ok.validate().is_ok());

        let long_source = Provenance {
            source: Some("s".repeat(257)),
            ..Provenance::default()
        };
        assert_eq!(long_source.validate().unwrap_err().code(), "invalid_input");
        let long_producer = Provenance {
            producer: Some("p".repeat(129)),
            ..Provenance::default()
        };
        assert!(long_producer.validate().is_err());
        let long_uri = Provenance {
            uri: Some("u".repeat(513)),
            ..Provenance::default()
        };
        assert!(long_uri.validate().is_err());
    }

    #[test]
    fn versions_are_32_hex_chars_and_unique() {
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let version = generate_version().unwrap();
            assert_eq!(version.len(), VERSION_HEX_LEN);
            assert!(version.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert!(version.bytes().all(|byte| !byte.is_ascii_uppercase()));
            assert!(seen.insert(version), "duplicate version generated");
        }
    }

    #[test]
    fn checksum_is_sha256_of_plaintext_value() {
        let entry = entry(b"hello", 10, None);
        assert_eq!(
            entry.meta.checksum,
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert!(entry.verify_checksum());
        let mut tampered = entry.clone();
        tampered.value = b"hell0".to_vec();
        assert!(!tampered.verify_checksum());
        let mut bad_meta = entry;
        bad_meta.meta.checksum = "not a checksum".to_string();
        assert!(!bad_meta.verify_checksum());
    }

    #[test]
    fn state_classification_boundaries() {
        let generations = GenerationTracker::default();
        let entry = entry(b"v", 1100, Some(1150));
        assert_eq!(entry.state("ns", 0, &generations), EntryState::Fresh);
        assert_eq!(entry.state("ns", 1099, &generations), EntryState::Fresh);
        assert_eq!(entry.state("ns", 1100, &generations), EntryState::Stale);
        assert_eq!(entry.state("ns", 1149, &generations), EntryState::Stale);
        assert_eq!(entry.state("ns", 1150, &generations), EntryState::Expired);
        assert_eq!(
            entry.state("ns", u64::MAX, &generations),
            EntryState::Expired
        );
        assert!(EntryState::Fresh.is_serveable());
        assert!(EntryState::Stale.is_serveable());
        assert!(!EntryState::Expired.is_serveable());
        assert!(!EntryState::Invalid.is_serveable());
    }

    #[test]
    fn entry_without_stale_window_expires_at_fresh_until() {
        let generations = GenerationTracker::default();
        let without_stale = entry(b"v", 1100, None);
        assert_eq!(
            without_stale.state("ns", 1099, &generations),
            EntryState::Fresh
        );
        assert_eq!(
            without_stale.state("ns", 1100, &generations),
            EntryState::Expired
        );

        // A zero-length stale window behaves like no stale window.
        let zero_stale = entry(b"v", 1100, Some(1100));
        assert_eq!(
            zero_stale.state("ns", 1100, &generations),
            EntryState::Expired
        );
    }

    #[test]
    fn generation_mismatch_overrides_timestamps() {
        let mut meta = blank_meta();
        meta.fresh_until_ms = 10_000;
        meta.stale_until_ms = Some(20_000);
        meta.tags = vec!["t".to_string()];
        meta.tag_generations = BTreeMap::from([("t".to_string(), 1)]);
        meta.subjects = vec!["s".to_string()];
        meta.subject_generations = BTreeMap::from([("s".to_string(), 1)]);
        meta.namespace_generation = 1;
        let entry = Entry {
            meta,
            value: b"v".to_vec(),
        };

        let records = vec![
            GenerationRecord {
                namespace: "ns".to_string(),
                kind: "ns".to_string(),
                name: "*".to_string(),
                value: 1,
            },
            GenerationRecord {
                namespace: "ns".to_string(),
                kind: "tag".to_string(),
                name: "t".to_string(),
                value: 1,
            },
            GenerationRecord {
                namespace: "ns".to_string(),
                kind: "subject".to_string(),
                name: "s".to_string(),
                value: 1,
            },
        ];
        let current = GenerationTracker::from_records(records.clone()).unwrap();
        assert_eq!(entry.state("ns", 0, &current), EntryState::Fresh);

        // Bump the namespace generation: invalid even while inside the fresh window.
        let mut bumped_ns = records.clone();
        bumped_ns[0].value = 2;
        let tracker = GenerationTracker::from_records(bumped_ns).unwrap();
        assert_eq!(entry.state("ns", 0, &tracker), EntryState::Invalid);
        assert_eq!(entry.state("ns", 99_999, &tracker), EntryState::Invalid);

        // Bump the tag generation.
        let mut bumped_tag = records.clone();
        bumped_tag[1].value = 2;
        let tracker = GenerationTracker::from_records(bumped_tag).unwrap();
        assert_eq!(entry.state("ns", 0, &tracker), EntryState::Invalid);

        // Bump the subject generation.
        let mut bumped_subject = records;
        bumped_subject[2].value = 2;
        let tracker = GenerationTracker::from_records(bumped_subject).unwrap();
        assert_eq!(entry.state("ns", 0, &tracker), EntryState::Invalid);

        // Generations in another namespace do not affect this entry.
        let other_ns = vec![GenerationRecord {
            namespace: "other".to_string(),
            kind: "ns".to_string(),
            name: "*".to_string(),
            value: 9,
        }];
        let tracker = GenerationTracker::from_records(other_ns).unwrap();
        assert_eq!(entry.state("ns", 0, &tracker), EntryState::Fresh);

        // A higher snapshot than the current generation is not a mismatch.
        let lower = vec![GenerationRecord {
            namespace: "ns".to_string(),
            kind: "ns".to_string(),
            name: "*".to_string(),
            value: 1,
        }];
        let tracker = GenerationTracker::from_records(lower).unwrap();
        assert_eq!(entry.state("ns", 0, &tracker), EntryState::Fresh);
    }

    #[test]
    fn tag_and_subject_generations_only_affect_matching_entries() {
        let make = |tags: &[&str], subjects: &[&str]| {
            let mut meta = blank_meta();
            meta.fresh_until_ms = 10_000;
            meta.tags = tags.iter().map(|tag| (*tag).to_string()).collect();
            meta.subjects = subjects
                .iter()
                .map(|subject| (*subject).to_string())
                .collect();
            meta.tag_generations = tags.iter().map(|tag| ((*tag).to_string(), 0)).collect();
            meta.subject_generations = subjects
                .iter()
                .map(|subject| ((*subject).to_string(), 0))
                .collect();
            Entry {
                meta,
                value: b"v".to_vec(),
            }
        };
        let tagged = make(&["t"], &[]);
        let other_tag = make(&["u"], &[]);
        let untagged = make(&[], &[]);
        let subject_entry = make(&[], &["user:1"]);
        let other_subject = make(&[], &["user:2"]);

        let tracker = GenerationTracker::from_records(vec![
            GenerationRecord {
                namespace: "ns".to_string(),
                kind: "tag".to_string(),
                name: "t".to_string(),
                value: 1,
            },
            GenerationRecord {
                namespace: "ns".to_string(),
                kind: "subject".to_string(),
                name: "user:1".to_string(),
                value: 1,
            },
        ])
        .unwrap();

        assert_eq!(tagged.state("ns", 0, &tracker), EntryState::Invalid);
        assert_eq!(subject_entry.state("ns", 0, &tracker), EntryState::Invalid);
        assert_eq!(other_tag.state("ns", 0, &tracker), EntryState::Fresh);
        assert_eq!(untagged.state("ns", 0, &tracker), EntryState::Fresh);
        assert_eq!(other_subject.state("ns", 0, &tracker), EntryState::Fresh);

        // An entry in another namespace is unaffected by these tags and subjects.
        assert_eq!(tagged.state("other", 0, &tracker), EntryState::Fresh);
        assert_eq!(subject_entry.state("other", 0, &tracker), EntryState::Fresh);
    }

    #[test]
    fn entry_meta_round_trips_with_stale_until() {
        let meta = sample_meta();
        assert_eq!(meta.size_bytes, 5);
        let json = serde_json::to_string(&meta).unwrap();
        let parsed: EntryMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, meta);
        let mut no_stale = meta.clone();
        no_stale.stale_until_ms = None;
        let parsed: EntryMeta =
            serde_json::from_str(&serde_json::to_string(&no_stale).unwrap()).unwrap();
        assert_eq!(parsed.stale_until_ms, None);
        // Missing stale_until_ms is tolerated.
        let mut value = serde_json::to_value(&meta).unwrap();
        value.as_object_mut().unwrap().remove("stale_until_ms");
        let parsed: EntryMeta = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.stale_until_ms, None);
    }
}
