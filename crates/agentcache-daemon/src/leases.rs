//! In-memory load-lease table.
//!
//! Leases are keyed by `(namespace, disk_id)` so at most one lease record exists
//! for a key at a time. Expired records stay in the table for a bounded grace
//! period so the original owner can still commit once if no newer lease has
//! replaced it. The table is guarded by a standard mutex in `AppState`, and the
//! mutex is never held across `cache.set` or any `.await`.

use std::collections::HashMap;

use agentcache_core::GenerationSnapshot;

/// Minimum grace period after `expires_at_ms` before an expired lease record is purged.
pub(crate) const MIN_LEASE_GRACE_MS: u64 = 60_000;

/// One load lease record (active or retained within its expiry grace period).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lease {
    pub lease_id: String,
    pub principal: String,
    pub namespace: String,
    pub disk_id: String,
    pub expires_at_ms: u64,
    pub lease_ms: u64,
    pub generations: GenerationSnapshot,
}

impl Lease {
    /// Returns true when the lease has not reached its expiry timestamp.
    pub fn is_active(&self, now_ms: u64) -> bool {
        self.expires_at_ms > now_ms
    }

    /// Expired records older than `expires_at_ms + max(lease_ms, 60s)` are purgeable.
    pub fn is_past_grace(&self, now_ms: u64) -> bool {
        let grace_ms = self.lease_ms.max(MIN_LEASE_GRACE_MS);
        now_ms > self.expires_at_ms.saturating_add(grace_ms)
    }
}

/// Lease records keyed by `(namespace, disk_id)`.
#[derive(Debug, Default)]
pub(crate) struct LeaseTable {
    leases: HashMap<(String, String), Lease>,
}

impl LeaseTable {
    /// Removes expired lease records whose bounded grace period has elapsed.
    pub fn purge_expired(&mut self, now_ms: u64) {
        self.leases.retain(|_, lease| !lease.is_past_grace(now_ms));
    }

    /// Returns the number of unexpired (active) leases.
    ///
    /// Expired records retained for late-owner grace do not count against the
    /// active lease cap and are not reported as active leases.
    pub fn active_count(&self, now_ms: u64) -> usize {
        self.leases
            .values()
            .filter(|lease| lease.is_active(now_ms))
            .count()
    }

    /// Returns the lease record for a key (including one in its grace period).
    pub fn get(&self, namespace: &str, disk_id: &str) -> Option<&Lease> {
        self.leases
            .get(&(namespace.to_string(), disk_id.to_string()))
    }

    /// Inserts or replaces the lease record for its key.
    pub fn insert(&mut self, lease: Lease) {
        self.leases
            .insert((lease.namespace.clone(), lease.disk_id.clone()), lease);
    }

    /// Returns true when a lease record with `lease_id` exists.
    pub fn contains_id(&self, lease_id: &str) -> bool {
        self.leases.values().any(|lease| lease.lease_id == lease_id)
    }

    /// Returns true when `lease_id` exists and belongs to `principal`.
    pub fn is_owned_by(&self, lease_id: &str, principal: &str) -> bool {
        self.leases
            .values()
            .any(|lease| lease.lease_id == lease_id && lease.principal == principal)
    }

    /// Removes and returns the lease for a key only when its id still matches `lease_id`.
    pub fn remove_if_matches(
        &mut self,
        namespace: &str,
        disk_id: &str,
        lease_id: &str,
    ) -> Option<Lease> {
        let key = (namespace.to_string(), disk_id.to_string());
        match self.leases.get(&key) {
            Some(lease) if lease.lease_id == lease_id => self.leases.remove(&key),
            _ => None,
        }
    }

    /// Removes and returns the lease record with `lease_id`.
    pub fn remove_by_id(&mut self, lease_id: &str) -> Option<Lease> {
        let key = self
            .leases
            .iter()
            .find(|(_, lease)| lease.lease_id == lease_id)
            .map(|(key, _)| key.clone())?;
        self.leases.remove(&key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lease(id: &str, principal: &str, namespace: &str, disk_id: &str, expires: u64) -> Lease {
        Lease {
            lease_id: id.to_string(),
            principal: principal.to_string(),
            namespace: namespace.to_string(),
            disk_id: disk_id.to_string(),
            expires_at_ms: expires,
            lease_ms: 1_000,
            generations: GenerationSnapshot::default(),
        }
    }

    #[test]
    fn insert_get_and_compare_and_remove_by_key() {
        let mut table = LeaseTable::default();
        assert_eq!(table.active_count(0), 0);
        assert!(table.get("ns", "disk").is_none());

        table.insert(lease("id-1", "alice", "ns", "disk", 1_000));
        assert_eq!(table.active_count(500), 1);
        let stored = table.get("ns", "disk").cloned().expect("lease present");
        assert_eq!(stored.lease_id, "id-1");
        assert!(table.get("ns", "other").is_none());
        assert!(table.get("other", "disk").is_none());

        // Compare-and-remove refuses a mismatched id and keeps the record.
        assert!(table.remove_if_matches("ns", "disk", "other-id").is_none());
        assert!(table.get("ns", "disk").is_some());

        let removed = table
            .remove_if_matches("ns", "disk", "id-1")
            .expect("removed");
        assert_eq!(removed.lease_id, "id-1");
        assert_eq!(table.active_count(500), 0);
        assert!(table.remove_if_matches("ns", "disk", "id-1").is_none());
    }

    #[test]
    fn purge_expired_keeps_expired_records_within_grace_only() {
        let mut table = LeaseTable::default();
        // All use lease_ms = 1_000 -> grace is max(1000, 60_000) = 60_000 ms.
        table.insert(lease("expired", "alice", "ns", "a", 100));
        table.insert(lease("boundary", "alice", "ns", "b", 200));
        table.insert(lease("active", "bob", "ns", "c", 61_000));

        // At now=200, a and b are expired but still inside their 60s grace.
        table.purge_expired(200);
        assert_eq!(table.active_count(200), 1);
        assert!(table.get("ns", "a").is_some());
        assert!(table.get("ns", "b").is_some());
        assert_eq!(table.get("ns", "c").unwrap().lease_id, "active");

        // Grace boundary itself is retained; strictly past it is purged.
        table.purge_expired(60_100);
        assert!(table.get("ns", "a").is_some());
        table.purge_expired(60_101);
        assert!(table.get("ns", "a").is_none());
        assert!(table.get("ns", "b").is_some());

        // Expired records do not count against the active cap even before purge.
        table.insert(lease("old-1", "a", "ns", "1", 10));
        table.insert(lease("old-2", "a", "ns", "2", 20));
        // At now=500, "b" (expires 200) and the old records are expired; "c" is active.
        assert_eq!(table.active_count(500), 1);
    }

    #[test]
    fn lookup_by_id_checks_ownership_and_removes() {
        let mut table = LeaseTable::default();
        table.insert(lease("id-1", "alice", "ns", "a", 500));
        assert!(table.contains_id("id-1"));
        assert!(table.is_owned_by("id-1", "alice"));
        assert!(!table.is_owned_by("id-1", "bob"));
        assert!(!table.contains_id("missing"));

        let removed = table.remove_by_id("id-1").expect("removed");
        assert_eq!(removed.namespace, "ns");
        assert_eq!(removed.disk_id, "a");
        assert!(!table.contains_id("id-1"));
        assert!(table.remove_by_id("id-1").is_none());
    }

    #[test]
    fn insert_replaces_existing_lease_for_the_same_key() {
        let mut table = LeaseTable::default();
        table.insert(lease("first", "alice", "ns", "a", 100));
        table.insert(lease("second", "bob", "ns", "a", 200));
        assert_eq!(table.active_count(150), 1);
        assert_eq!(table.get("ns", "a").unwrap().lease_id, "second");
        assert!(!table.contains_id("first"));
    }
}
