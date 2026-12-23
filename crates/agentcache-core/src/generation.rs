//! In-memory generation counters backed by [`DiskStore`] records.
//!
//! Generations are monotonic barriers used for tag invalidation, subject
//! erasure, and namespace erasure. Every record is persisted before the
//! in-memory value changes; a persistence failure leaves memory unchanged and
//! returns [`CacheError::Storage`].

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::disk::{DiskStore, GenerationRecord};
use crate::error::CacheError;
use crate::model::EntryMeta;
use crate::sync::lock_unpoisoned;
use crate::validation::{validate_namespace, validate_subject, validate_tag};

/// Generation kind string for namespace generations.
pub const KIND_NS: &str = "ns";
/// Generation kind string for tag generations.
pub const KIND_TAG: &str = "tag";
/// Generation kind string for subject generations.
pub const KIND_SUBJECT: &str = "subject";
/// Generation name used by every namespace generation record.
pub const NAMESPACE_GENERATION_NAME: &str = "*";

/// The kind of a generation record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GenerationKind {
    /// Namespace generation, serialized as `"ns"`.
    #[serde(rename = "ns")]
    Ns,
    /// Tag generation, serialized as `"tag"`.
    #[serde(rename = "tag")]
    Tag,
    /// Subject generation, serialized as `"subject"`.
    #[serde(rename = "subject")]
    Subject,
}

impl GenerationKind {
    /// Returns the record kind string: `"ns"`, `"tag"`, or `"subject"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ns => KIND_NS,
            Self::Tag => KIND_TAG,
            Self::Subject => KIND_SUBJECT,
        }
    }

    /// Parses a record kind string.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            KIND_NS => Some(Self::Ns),
            KIND_TAG => Some(Self::Tag),
            KIND_SUBJECT => Some(Self::Subject),
            _ => None,
        }
    }
}

impl fmt::Display for GenerationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A snapshot of generation counters.
///
/// Entries store the snapshot captured at write time in their metadata. For
/// every counter, a snapshot value lower than the current value invalidates
/// the entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GenerationSnapshot {
    /// Namespace generation.
    pub namespace_generation: u64,
    /// Tag generations keyed by tag name.
    pub tag_generations: BTreeMap<String, u64>,
    /// Subject generations keyed by subject name.
    pub subject_generations: BTreeMap<String, u64>,
}

#[derive(Debug, Default)]
struct GenerationState {
    namespaces: HashMap<String, u64>,
    tags: HashMap<String, HashMap<String, u64>>,
    subjects: HashMap<String, HashMap<String, u64>>,
}

/// Thread-safe generation tracker.
///
/// Use [`GenerationTracker::load`] to construct a tracker from persisted disk
/// records. Missing records mean generation 0. Mutating methods persist the
/// new value to the disk store before updating memory. Writers serialize on a
/// dedicated `bump_lock` so the read-state lock is never held across disk
/// `save_generation` writes and L1 reads do not block on generation fsyncs.
#[derive(Debug, Default)]
pub struct GenerationTracker {
    bump_lock: Mutex<()>,
    state: Mutex<GenerationState>,
    epoch: AtomicU64,
}

impl GenerationTracker {
    /// Loads all generation records from `disk` into a new tracker.
    pub fn load(disk: &dyn DiskStore) -> Result<Self, CacheError> {
        let records = disk.load_generations()?;
        Self::from_records(records)
    }

    /// Builds a tracker from generation records.
    ///
    /// Returns [`CacheError::Storage`] when a record is malformed: an invalid
    /// namespace, an unknown kind, a namespace record whose name is not `"*"`,
    /// or an invalid tag or subject name. If duplicate records are supplied
    /// for the same counter, the largest value wins.
    pub fn from_records<I>(records: I) -> Result<Self, CacheError>
    where
        I: IntoIterator<Item = GenerationRecord>,
    {
        let mut state = GenerationState::default();
        for record in records {
            validate_namespace(&record.namespace).map_err(|error| {
                CacheError::Storage(format!(
                    "invalid namespace in generation record: {}",
                    error.message()
                ))
            })?;
            match record.kind.as_str() {
                KIND_NS => {
                    if record.name != NAMESPACE_GENERATION_NAME {
                        return Err(CacheError::Storage(
                            "namespace generation record must use name \"*\"".to_string(),
                        ));
                    }
                    let slot = state.namespaces.entry(record.namespace).or_insert(0);
                    *slot = (*slot).max(record.value);
                }
                KIND_TAG => {
                    validate_tag(&record.name).map_err(|error| {
                        CacheError::Storage(format!(
                            "invalid tag in generation record: {}",
                            error.message()
                        ))
                    })?;
                    let slot = state
                        .tags
                        .entry(record.namespace)
                        .or_default()
                        .entry(record.name)
                        .or_insert(0);
                    *slot = (*slot).max(record.value);
                }
                KIND_SUBJECT => {
                    validate_subject(&record.name).map_err(|error| {
                        CacheError::Storage(format!(
                            "invalid subject in generation record: {}",
                            error.message()
                        ))
                    })?;
                    let slot = state
                        .subjects
                        .entry(record.namespace)
                        .or_default()
                        .entry(record.name)
                        .or_insert(0);
                    *slot = (*slot).max(record.value);
                }
                other => {
                    return Err(CacheError::Storage(format!(
                        "unknown generation record kind '{other}'"
                    )));
                }
            }
        }
        let has_records =
            !state.namespaces.is_empty() || !state.tags.is_empty() || !state.subjects.is_empty();
        Ok(Self {
            bump_lock: Mutex::new(()),
            state: Mutex::new(state),
            epoch: AtomicU64::new(u64::from(has_records)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, GenerationState> {
        lock_unpoisoned(&self.state)
    }

    /// Returns a monotonic counter that increments after every successful
    /// generation bump.
    ///
    /// A tracker built from records that contain at least one record starts at
    /// epoch 1. The L1 cache uses this token to avoid rescanning its entries
    /// for generation-invalid entries until some generation has moved.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    /// Returns the current namespace generation (0 when no record exists).
    pub fn ns_generation(&self, namespace: &str) -> u64 {
        self.lock().namespaces.get(namespace).copied().unwrap_or(0)
    }

    /// Returns the current tag generation (0 when no record exists).
    pub fn tag_generation(&self, namespace: &str, tag: &str) -> u64 {
        self.lock()
            .tags
            .get(namespace)
            .and_then(|tags| tags.get(tag))
            .copied()
            .unwrap_or(0)
    }

    /// Returns the current subject generation (0 when no record exists).
    pub fn subject_generation(&self, namespace: &str, subject: &str) -> u64 {
        self.lock()
            .subjects
            .get(namespace)
            .and_then(|subjects| subjects.get(subject))
            .copied()
            .unwrap_or(0)
    }

    /// Captures the current generations for a namespace and the given tags
    /// and subjects.
    ///
    /// The returned maps contain one entry per unique tag and subject, with 0
    /// for counters that have never been incremented. All counters are read
    /// under one lock acquisition so the snapshot is consistent.
    pub fn snapshot(
        &self,
        namespace: &str,
        tags: &[String],
        subjects: &[String],
    ) -> GenerationSnapshot {
        let state = self.lock();
        let tag_map = state.tags.get(namespace);
        let subject_map = state.subjects.get(namespace);

        let mut tag_generations = BTreeMap::new();
        for tag in tags {
            let value = tag_map.and_then(|map| map.get(tag)).copied().unwrap_or(0);
            tag_generations.insert(tag.clone(), value);
        }
        let mut subject_generations = BTreeMap::new();
        for subject in subjects {
            let value = subject_map
                .and_then(|map| map.get(subject))
                .copied()
                .unwrap_or(0);
            subject_generations.insert(subject.clone(), value);
        }

        GenerationSnapshot {
            namespace_generation: state.namespaces.get(namespace).copied().unwrap_or(0),
            tag_generations,
            subject_generations,
        }
    }

    /// Captures the namespace generation and every tag and subject generation
    /// recorded for `namespace`.
    ///
    /// This is the generation snapshot used by daemon load leases.
    pub fn namespace_snapshot(&self, namespace: &str) -> GenerationSnapshot {
        let state = self.lock();
        GenerationSnapshot {
            namespace_generation: state.namespaces.get(namespace).copied().unwrap_or(0),
            tag_generations: state
                .tags
                .get(namespace)
                .map(|tags| {
                    tags.iter()
                        .map(|(name, value)| (name.clone(), *value))
                        .collect()
                })
                .unwrap_or_default(),
            subject_generations: state
                .subjects
                .get(namespace)
                .map(|subjects| {
                    subjects
                        .iter()
                        .map(|(name, value)| (name.clone(), *value))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Returns true when every generation snapshot in `meta` is current for
    /// `namespace`.
    ///
    /// An entry is current when its namespace snapshot is not lower than the
    /// current namespace generation and, for every tag and subject attached to
    /// the entry, the entry's captured generation is not lower than the
    /// current generation for that tag or subject. A tag or subject that has
    /// no captured entry counts as generation 0. Generations for tags and
    /// subjects the entry does not carry do not affect it.
    pub fn is_current(&self, namespace: &str, meta: &EntryMeta) -> bool {
        let state = self.lock();
        let ns_current = state.namespaces.get(namespace).copied().unwrap_or(0);
        if meta.namespace_generation < ns_current {
            return false;
        }

        let current_tag = |tag: &str| -> u64 {
            state
                .tags
                .get(namespace)
                .and_then(|tags| tags.get(tag))
                .copied()
                .unwrap_or(0)
        };
        for (tag, snapshot) in &meta.tag_generations {
            if *snapshot < current_tag(tag) {
                return false;
            }
        }
        // Be strict about entries that list a tag without a captured snapshot.
        for tag in &meta.tags {
            if !meta.tag_generations.contains_key(tag) && current_tag(tag) > 0 {
                return false;
            }
        }

        let current_subject = |subject: &str| -> u64 {
            state
                .subjects
                .get(namespace)
                .and_then(|subjects| subjects.get(subject))
                .copied()
                .unwrap_or(0)
        };
        for (subject, snapshot) in &meta.subject_generations {
            if *snapshot < current_subject(subject) {
                return false;
            }
        }
        for subject in &meta.subjects {
            if !meta.subject_generations.contains_key(subject) && current_subject(subject) > 0 {
                return false;
            }
        }
        true
    }

    /// Persists the next tag generation and then updates memory.
    ///
    /// Returns the new generation value. If persistence fails, memory is not
    /// updated and the disk error is returned.
    pub fn bump_tag(
        &self,
        disk: &dyn DiskStore,
        namespace: &str,
        tag: &str,
    ) -> Result<u64, CacheError> {
        validate_namespace(namespace)?;
        validate_tag(tag)?;
        self.bump(
            disk,
            namespace,
            GenerationKind::Tag,
            tag,
            |state| {
                state
                    .tags
                    .get(namespace)
                    .and_then(|tags| tags.get(tag))
                    .copied()
                    .unwrap_or(0)
            },
            |state, value| {
                state
                    .tags
                    .entry(namespace.to_string())
                    .or_default()
                    .insert(tag.to_string(), value);
            },
        )
    }

    /// Persists the next subject generation and then updates memory.
    ///
    /// Returns the new generation value. If persistence fails, memory is not
    /// updated and the disk error is returned.
    pub fn bump_subject(
        &self,
        disk: &dyn DiskStore,
        namespace: &str,
        subject: &str,
    ) -> Result<u64, CacheError> {
        validate_namespace(namespace)?;
        validate_subject(subject)?;
        self.bump(
            disk,
            namespace,
            GenerationKind::Subject,
            subject,
            |state| {
                state
                    .subjects
                    .get(namespace)
                    .and_then(|subjects| subjects.get(subject))
                    .copied()
                    .unwrap_or(0)
            },
            |state, value| {
                state
                    .subjects
                    .entry(namespace.to_string())
                    .or_default()
                    .insert(subject.to_string(), value);
            },
        )
    }

    /// Persists the next namespace generation for `(namespace, "ns", "*")`
    /// and then updates memory.
    ///
    /// Returns the new generation value. If persistence fails, memory is not
    /// updated and the disk error is returned.
    pub fn bump_namespace(&self, disk: &dyn DiskStore, namespace: &str) -> Result<u64, CacheError> {
        validate_namespace(namespace)?;
        self.bump(
            disk,
            namespace,
            GenerationKind::Ns,
            NAMESPACE_GENERATION_NAME,
            |state| state.namespaces.get(namespace).copied().unwrap_or(0),
            |state, value| {
                state.namespaces.insert(namespace.to_string(), value);
            },
        )
    }

    fn bump<R, W>(
        &self,
        disk: &dyn DiskStore,
        namespace: &str,
        kind: GenerationKind,
        name: &str,
        read: R,
        write: W,
    ) -> Result<u64, CacheError>
    where
        R: FnOnce(&GenerationState) -> u64,
        W: FnOnce(&mut GenerationState, u64),
    {
        // Serialize writers across the disk write and memory update, without
        // holding `state` across `save_generation` so L1 readers never wait on
        // generation disk I/O. Lock order is always `bump_lock` -> `state`.
        let _bump = lock_unpoisoned(&self.bump_lock);
        let old = {
            let state = self.lock();
            read(&state)
        };
        let new = old.checked_add(1).ok_or_else(|| {
            CacheError::Internal(format!("{} generation counter overflow", kind.as_str()))
        })?;
        let record = GenerationRecord {
            namespace: namespace.to_string(),
            kind: kind.as_str().to_string(),
            name: name.to_string(),
            value: new,
        };
        disk.save_generation(&record)?;
        {
            let mut state = self.lock();
            write(&mut state, new);
        }
        self.epoch.fetch_add(1, Ordering::SeqCst);
        Ok(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(namespace: &str, kind: &str, name: &str, value: u64) -> GenerationRecord {
        GenerationRecord {
            namespace: namespace.to_string(),
            kind: kind.to_string(),
            name: name.to_string(),
            value,
        }
    }

    #[test]
    fn kind_strings_and_serde() {
        assert_eq!(GenerationKind::Ns.as_str(), "ns");
        assert_eq!(GenerationKind::Tag.as_str(), "tag");
        assert_eq!(GenerationKind::Subject.as_str(), "subject");
        assert_eq!(GenerationKind::parse("ns"), Some(GenerationKind::Ns));
        assert_eq!(GenerationKind::parse("tag"), Some(GenerationKind::Tag));
        assert_eq!(
            GenerationKind::parse("subject"),
            Some(GenerationKind::Subject)
        );
        assert_eq!(GenerationKind::parse("other"), None);
        assert_eq!(GenerationKind::Tag.to_string(), "tag");
        assert_eq!(
            serde_json::to_string(&GenerationKind::Ns).unwrap(),
            "\"ns\""
        );
        assert_eq!(
            serde_json::from_str::<GenerationKind>("\"subject\"").unwrap(),
            GenerationKind::Subject
        );
    }

    #[test]
    fn missing_records_mean_generation_zero() {
        let tracker = GenerationTracker::default();
        assert_eq!(tracker.ns_generation("ns"), 0);
        assert_eq!(tracker.tag_generation("ns", "t"), 0);
        assert_eq!(tracker.subject_generation("ns", "s"), 0);
        let snapshot = tracker.namespace_snapshot("ns");
        assert_eq!(snapshot, GenerationSnapshot::default());
        let snapshot = tracker.snapshot("ns", &["t".to_string()], &["s".to_string()]);
        assert_eq!(snapshot.namespace_generation, 0);
        assert_eq!(snapshot.tag_generations.get("t"), Some(&0));
        assert_eq!(snapshot.subject_generations.get("s"), Some(&0));
    }

    #[test]
    fn from_records_merges_duplicates_with_max_and_fills_snapshots() {
        let tracker = GenerationTracker::from_records(vec![
            record("ns", "ns", "*", 2),
            record("ns", "ns", "*", 1),
            record("ns", "tag", "b", 3),
            record("ns", "tag", "a", 1),
            record("other", "tag", "a", 9),
            record("ns", "subject", "u1", 4),
        ])
        .unwrap();
        assert_eq!(tracker.ns_generation("ns"), 2);
        assert_eq!(tracker.ns_generation("other"), 0);
        assert_eq!(tracker.tag_generation("ns", "a"), 1);
        assert_eq!(tracker.tag_generation("ns", "b"), 3);
        assert_eq!(tracker.tag_generation("other", "a"), 9);
        assert_eq!(tracker.subject_generation("ns", "u1"), 4);

        let snapshot = tracker.snapshot(
            "ns",
            &["a".to_string(), "c".to_string(), "a".to_string()],
            &["u1".to_string(), "u2".to_string()],
        );
        assert_eq!(snapshot.namespace_generation, 2);
        assert_eq!(
            snapshot.tag_generations,
            BTreeMap::from([("a".to_string(), 1), ("c".to_string(), 0)])
        );
        assert_eq!(
            snapshot.subject_generations,
            BTreeMap::from([("u1".to_string(), 4), ("u2".to_string(), 0)])
        );

        let all = tracker.namespace_snapshot("ns");
        assert_eq!(
            all.tag_generations,
            BTreeMap::from([("a".to_string(), 1), ("b".to_string(), 3)])
        );
        assert_eq!(
            all.subject_generations,
            BTreeMap::from([("u1".to_string(), 4)])
        );
        assert_eq!(
            tracker.namespace_snapshot("missing"),
            GenerationSnapshot::default()
        );
    }

    #[test]
    fn epoch_starts_at_zero_or_one_for_loaded_records() {
        assert_eq!(GenerationTracker::default().epoch(), 0);
        let empty = GenerationTracker::from_records(Vec::new()).unwrap();
        assert_eq!(empty.epoch(), 0);
        let loaded = GenerationTracker::from_records(vec![record("ns", "tag", "t", 1)]).unwrap();
        assert_eq!(loaded.epoch(), 1);
    }

    #[test]
    fn from_records_rejects_malformed_records() {
        for bad in [
            record("", "ns", "*", 1),
            record("bad ns", "ns", "*", 1),
            record("ns", "ns", "not-star", 1),
            record("ns", "tag", "", 1),
            record("ns", "tag", "bad tag", 1),
            record("ns", "subject", "", 1),
            record("ns", "subject", "bad\nsubject", 1),
            record("ns", "unknown", "x", 1),
        ] {
            let err = GenerationTracker::from_records(vec![bad.clone()]).unwrap_err();
            assert_eq!(err.code(), "storage_error", "record {bad:?}");
        }
    }
}
