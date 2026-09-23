//! Working-context snapshot persistence lease.
//!
//! Narrow storage trait for persisting [`WorkingContextSnapshot`] revisions
//! keyed by `(run_id, revision)`. The serialization format (schema_version
//! wrapper) is the responsibility of the store; this lease works with opaque
//! bytes so it stays storage-backend agnostic.
//!
//! This is intentionally separate from [`crate::run::RunStoreLease`], which
//! is specific to run/step/progress records. Working-context snapshots have
//! their own revision CAS semantics and history-preservation guarantees.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// Persistence operations for working-context snapshot revisions.
///
/// Each revision is stored as opaque bytes keyed by `(run_id, revision)`.
/// The store serializes / deserializes with a schema-version wrapper; this
/// trait never inspects the bytes.
pub trait WorkingContextStoreLease: Send + Sync {
    /// Persist (overwrite) a snapshot at `(run_id, revision)`.
    fn put_snapshot(&self, run_id: &str, revision: u64, data: &[u8]) -> anyhow::Result<()>;

    /// Read a single snapshot by `(run_id, revision)`. Returns `Ok(None)` if
    /// no snapshot exists at that revision.
    fn get_snapshot(&self, run_id: &str, revision: u64) -> anyhow::Result<Option<Vec<u8>>>;

    /// Return the highest revision stored for `run_id`, or `Ok(None)` if no
    /// snapshots exist for this run.
    fn latest_revision(&self, run_id: &str) -> anyhow::Result<Option<u64>>;

    /// List all revisions stored for `run_id`, ascending order.
    fn list_revisions(&self, run_id: &str) -> anyhow::Result<Vec<u64>>;

    /// Delete all snapshots with revision < `before` for `run_id`.
    /// Snapshots at revision >= `before` are preserved.
    fn delete_snapshots_before(&self, run_id: &str, before: u64) -> anyhow::Result<()>;

    /// Compare-and-swap: write `data` at `(run_id, new_revision)` only if the
    /// current latest revision for `run_id` equals `expected_revision`.
    ///
    /// Returns `Ok(true)` on successful write, `Ok(false)` if the expected
    /// revision does not match (concurrent update conflict).
    fn cas_put_snapshot(
        &self,
        run_id: &str,
        expected_revision: u64,
        new_revision: u64,
        data: &[u8],
    ) -> anyhow::Result<bool>;
}

// ---------------------------------------------------------------------------
// In-memory test implementation
// ---------------------------------------------------------------------------

/// In-memory [`WorkingContextStoreLease`] for tests and prototypes.
///
/// Not for production use — it does not survive process restarts.
#[derive(Default)]
pub struct InMemoryWorkingContextLease {
    inner: Mutex<BTreeMap<String, BTreeMap<u64, Vec<u8>>>>,
}

impl InMemoryWorkingContextLease {
    pub fn new() -> Self {
        Self::default()
    }
}

impl WorkingContextStoreLease for InMemoryWorkingContextLease {
    fn put_snapshot(&self, run_id: &str, revision: u64, data: &[u8]) -> anyhow::Result<()> {
        let mut map = self.inner.lock().unwrap();
        map.entry(run_id.to_string())
            .or_default()
            .insert(revision, data.to_vec());
        Ok(())
    }

    fn get_snapshot(&self, run_id: &str, revision: u64) -> anyhow::Result<Option<Vec<u8>>> {
        let map = self.inner.lock().unwrap();
        Ok(map
            .get(run_id)
            .and_then(|revs| revs.get(&revision))
            .cloned())
    }

    fn latest_revision(&self, run_id: &str) -> anyhow::Result<Option<u64>> {
        let map = self.inner.lock().unwrap();
        Ok(map
            .get(run_id)
            .and_then(|revs| revs.last_key_value().map(|(rev, _)| *rev)))
    }

    fn list_revisions(&self, run_id: &str) -> anyhow::Result<Vec<u64>> {
        let map = self.inner.lock().unwrap();
        Ok(map
            .get(run_id)
            .map(|revs| revs.keys().copied().collect())
            .unwrap_or_default())
    }

    fn delete_snapshots_before(&self, run_id: &str, before: u64) -> anyhow::Result<()> {
        let mut map = self.inner.lock().unwrap();
        if let Some(revs) = map.get_mut(run_id) {
            revs.retain(|&rev, _| rev >= before);
        }
        Ok(())
    }

    fn cas_put_snapshot(
        &self,
        run_id: &str,
        expected_revision: u64,
        new_revision: u64,
        data: &[u8],
    ) -> anyhow::Result<bool> {
        let mut map = self.inner.lock().unwrap();
        let revs = map.entry(run_id.to_string()).or_default();
        let current_latest = revs.last_key_value().map(|(rev, _)| *rev).unwrap_or(0);
        if current_latest != expected_revision {
            return Ok(false);
        }
        revs.insert(new_revision, data.to_vec());
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn put_get_roundtrip() {
        let lease = InMemoryWorkingContextLease::new();
        lease.put_snapshot("run-1", 1, b"hello").unwrap();
        let data = lease.get_snapshot("run-1", 1).unwrap();
        assert_eq!(data, Some(b"hello".to_vec()));
        assert_eq!(lease.get_snapshot("run-1", 2).unwrap(), None);
    }

    #[test]
    fn latest_revision_and_list() {
        let lease = InMemoryWorkingContextLease::new();
        assert_eq!(lease.latest_revision("r").unwrap(), None);
        lease.put_snapshot("r", 1, b"a").unwrap();
        lease.put_snapshot("r", 2, b"b").unwrap();
        lease.put_snapshot("r", 5, b"c").unwrap();
        assert_eq!(lease.latest_revision("r").unwrap(), Some(5));
        assert_eq!(lease.list_revisions("r").unwrap(), vec![1, 2, 5]);
    }

    #[test]
    fn cas_success_and_conflict() {
        let lease = InMemoryWorkingContextLease::new();
        lease.put_snapshot("r", 0, b"init").unwrap();

        // CAS from 0 -> 1 succeeds.
        assert!(lease.cas_put_snapshot("r", 0, 1, b"one").unwrap());
        // Now latest is 1; CAS from 0 again conflicts.
        assert!(!lease.cas_put_snapshot("r", 0, 2, b"two").unwrap());
        // CAS from 1 -> 2 succeeds.
        assert!(lease.cas_put_snapshot("r", 1, 2, b"two").unwrap());
    }

    #[test]
    fn delete_before_preserves_newer() {
        let lease = InMemoryWorkingContextLease::new();
        for rev in 0..=5 {
            lease.put_snapshot("r", rev, &[rev as u8]).unwrap();
        }
        lease.delete_snapshots_before("r", 3).unwrap();
        assert_eq!(lease.list_revisions("r").unwrap(), vec![3, 4, 5]);
    }
}
