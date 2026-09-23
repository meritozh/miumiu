//! Production [`WorkingContextStoreLease`] backed by the filesystem.
//!
//! Layout: `{base_dir}/{run_id}/revision-{n}.json`, where each file holds the
//! raw snapshot bytes (a serialized [`WorkingContextSnapshot`]).
//!
//! Durability: every write goes through a temp-file + rename in the same
//! directory, so a crash mid-write can never leave a half-written snapshot.
//! The rename is atomic on the same filesystem on both macOS and Linux.
//!
//! This lease is process-local and assumes a single writer per `run_id` (the
//! [`WorkingContextStore`] serializes writes with an internal mutex). The
//! CAS operation checks the latest revision under that serialization; it is
//! not a cross-process lock, which matches the single-process daemon model.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context;
use fs2::FileExt;
use miumiu_storage_contracts::WorkingContextStoreLease;

/// Atomic, crash-safe filesystem lease for [`WorkingContextStore`].
pub struct FilesystemWorkingContextLease {
    /// Root directory. Per-run snapshots live under `{root}/run-<blake3>`.
    root: PathBuf,
    /// Monotonic counter used to make temp-file names unique even if two
    /// writers race within one process.
    temp_seq: AtomicU64,
}

impl FilesystemWorkingContextLease {
    /// Create a lease rooted at `root`. The directory is created lazily on
    /// first write; missing root on read yields `Ok(None)`.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            temp_seq: AtomicU64::new(0),
        }
    }

    /// Map an arbitrary (potentially hostile) `run_id` to a safe on-disk
    /// directory name. The id is hashed with BLAKE3 so traversal sequences
    /// (`../../etc`), absolute paths, or odd characters can never escape the
    /// root and the mapping stays deterministic.
    fn encode_run_id(run_id: &str) -> String {
        format!("run-{}", blake3::hash(run_id.as_bytes()).to_hex())
    }

    /// On-disk directory for `run_id`, always confined under `self.root`.
    pub(crate) fn run_dir(&self, run_id: &str) -> PathBuf {
        self.root.join(Self::encode_run_id(run_id))
    }

    fn path_for(&self, run_id: &str, revision: u64) -> PathBuf {
        self.run_dir(run_id)
            .join(format!("revision-{revision}.json"))
    }

    /// Parse a `revision-N.json` filename back to `N`, if it matches.
    fn parse_revision(file_name: &str) -> Option<u64> {
        let rest = file_name.strip_prefix("revision-")?;
        let rest = rest.strip_suffix(".json")?;
        rest.parse().ok()
    }

    /// Open (creating if needed) and exclusively lock the CAS lock file for a
    /// run. The returned `File` holds the lock for its lifetime.
    fn lock_cas(&self, run_id: &str) -> anyhow::Result<fs::File> {
        let dir = self.run_dir(run_id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("create working-context dir {}", dir.display()))?;
        // Directory 0700.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
        let lock = dir.join(".cas.lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock)
            .with_context(|| format!("open cas lock {}", lock.display()))?;
        file.lock_exclusive()
            .with_context(|| format!("flock exclusive {}", lock.display()))?;
        Ok(file)
    }

    /// Atomically write `bytes` to `(run_id, revision)`: temp file, fsync,
    /// rename over destination, then fsync the containing directory so the
    /// rename itself is durable.
    fn atomic_write(&self, run_id: &str, revision: u64, bytes: &[u8]) -> anyhow::Result<()> {
        let dir = self.run_dir(run_id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("create working-context dir {}", dir.display()))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", dir.display()))?;
        let final_path = self.path_for(run_id, revision);

        let seq = self.temp_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".tmp-{}-{seq}.json", std::process::id()));
        // Write + fsync the temp file. Errors propagate (never `let _ =`).
        {
            let mut file = fs::File::create(&tmp)
                .with_context(|| format!("create temp snapshot {}", tmp.display()))?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
                .with_context(|| format!("chmod 0600 {}", tmp.display()))?;
            use std::io::Write as _;
            file.write_all(bytes)
                .with_context(|| format!("write temp snapshot {}", tmp.display()))?;
            file.sync_all()
                .with_context(|| format!("fsync temp snapshot {}", tmp.display()))?;
        }
        fs::rename(&tmp, &final_path)
            .with_context(|| format!("rename temp -> {}", final_path.display()))?;
        // fsync the containing directory so the rename is durable.
        let dir_handle = fs::File::open(&dir)
            .with_context(|| format!("open dir for fsync {}", dir.display()))?;
        dir_handle
            .sync_all()
            .with_context(|| format!("fsync dir {}", dir.display()))?;
        Ok(())
    }

    /// Read every `revision-*.json` present for `run_id`, sorted ascending.
    fn list_sorted(&self, run_id: &str) -> anyhow::Result<Vec<u64>> {
        let dir = self.run_dir(run_id);
        let mut revisions = Vec::new();
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        for entry in entries {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                if let Some(rev) = Self::parse_revision(name) {
                    revisions.push(rev);
                }
            }
        }
        revisions.sort_unstable();
        Ok(revisions)
    }
}

impl WorkingContextStoreLease for FilesystemWorkingContextLease {
    fn put_snapshot(&self, run_id: &str, revision: u64, data: &[u8]) -> anyhow::Result<()> {
        self.atomic_write(run_id, revision, data)
    }

    fn get_snapshot(&self, run_id: &str, revision: u64) -> anyhow::Result<Option<Vec<u8>>> {
        let path = self.path_for(run_id, revision);
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    fn latest_revision(&self, run_id: &str) -> anyhow::Result<Option<u64>> {
        Ok(self.list_sorted(run_id)?.last().copied())
    }

    fn list_revisions(&self, run_id: &str) -> anyhow::Result<Vec<u64>> {
        self.list_sorted(run_id)
    }

    fn delete_snapshots_before(&self, run_id: &str, before: u64) -> anyhow::Result<()> {
        let dir = self.run_dir(run_id);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        for entry in entries {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                if let Some(rev) = Self::parse_revision(name) {
                    if rev < before {
                        fs::remove_file(entry.path())
                            .with_context(|| format!("remove {}", entry.path().display()))?;
                    }
                }
            }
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
        // Hold an exclusive flock across the check-then-write so two independent
        // store instances (or processes) on the same root cannot both pass the
        // latest-revision check and both write. The store's internal mutex still
        // covers same-process serialization; this adds the cross-instance guard.
        let _lock = self.lock_cas(run_id)?;
        let latest = self.latest_revision(run_id)?.unwrap_or(0);
        if latest != expected_revision {
            return Ok(false);
        }
        self.atomic_write(run_id, new_revision, data)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_storage_contracts::WorkingContextStoreLease;

    #[test]
    fn write_read_revision_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let lease = FilesystemWorkingContextLease::new(dir.path());

        lease.put_snapshot("run-a", 0, b"{\"v\":0}").unwrap();
        lease.put_snapshot("run-a", 1, b"{\"v\":1}").unwrap();

        assert_eq!(
            lease.get_snapshot("run-a", 0).unwrap(),
            Some(b"{\"v\":0}".to_vec())
        );
        assert_eq!(
            lease.get_snapshot("run-a", 1).unwrap(),
            Some(b"{\"v\":1}".to_vec())
        );
        assert_eq!(lease.get_snapshot("run-a", 99).unwrap(), None);
        assert_eq!(lease.list_revisions("run-a").unwrap(), vec![0, 1]);
        assert_eq!(lease.latest_revision("run-a").unwrap(), Some(1));
    }

    #[test]
    fn persists_across_new_instance() {
        let dir = tempfile::tempdir().unwrap();
        {
            let lease = FilesystemWorkingContextLease::new(dir.path());
            lease.put_snapshot("run-restart", 3, b"hello").unwrap();
        }
        // A brand-new lease pointing at the same root sees the snapshot.
        let reopened = FilesystemWorkingContextLease::new(dir.path());
        assert_eq!(reopened.latest_revision("run-restart").unwrap(), Some(3));
        assert_eq!(
            reopened.get_snapshot("run-restart", 3).unwrap(),
            Some(b"hello".to_vec())
        );
    }

    #[test]
    fn cas_succeeds_on_expected_and_fails_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let lease = FilesystemWorkingContextLease::new(dir.path());
        lease.put_snapshot("run-cas", 0, b"zero").unwrap();

        // expected 0 -> writes revision 1
        assert!(lease.cas_put_snapshot("run-cas", 0, 1, b"one").unwrap());
        // expected 0 again -> now latest is 1, conflict
        assert!(!lease.cas_put_snapshot("run-cas", 0, 2, b"two").unwrap());
        assert_eq!(lease.latest_revision("run-cas").unwrap(), Some(1));
    }

    #[test]
    fn delete_before_keeps_at_or_above_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let lease = FilesystemWorkingContextLease::new(dir.path());
        for rev in 0..=4u64 {
            lease.put_snapshot("run-d", rev, &[rev as u8]).unwrap();
        }
        lease.delete_snapshots_before("run-d", 3).unwrap();
        assert_eq!(lease.list_revisions("run-d").unwrap(), vec![3, 4]);
    }

    #[test]
    fn missing_root_reads_as_empty_not_error() {
        let dir = tempfile::tempdir().unwrap();
        let lease = FilesystemWorkingContextLease::new(dir.path().join("nested"));
        assert_eq!(lease.latest_revision("nope").unwrap(), None);
        assert!(lease.list_revisions("nope").unwrap().is_empty());
    }

    // --- P0-F: path safety / atomicity / permissions ----------------------

    #[test]
    fn malicious_run_key_cannot_escape_root() {
        let dir = tempfile::tempdir().unwrap();
        let lease = FilesystemWorkingContextLease::new(dir.path());
        // Path-traversal and absolute keys must be confined to the root.
        for bad in ["../../etc/passwd", "/tmp/abs-run", "a/../b", r"..\..\win"] {
            lease.put_snapshot(bad, 0, b"safe").unwrap();
            // The run must be retrievable through the same (now-safe) encoding...
            assert_eq!(lease.latest_revision(bad).unwrap(), Some(0), "key {bad}");
            // ...and nothing must have been written outside the lease root.
            let outside = dir.path().join("..").join("etc").join("passwd");
            assert!(!outside.exists(), "key {bad} escaped the root");
            let abs = std::path::Path::new("/tmp/abs-run");
            assert!(
                !abs.exists(),
                "absolute key {bad} created a file at {abs:?}"
            );
        }
        // The root must contain ONLY encoded run directories (no traversal).
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name();
            let name = name.to_str().unwrap();
            assert!(
                !name.contains("..") && !name.starts_with('.'),
                "unsafe on-disk entry: {name}"
            );
        }
    }

    #[test]
    fn two_independent_instances_concurrent_cas_only_one_wins() {
        use std::sync::Arc;
        use std::thread;
        let dir = tempfile::tempdir().unwrap();
        // Seed revision 0.
        let seed = FilesystemWorkingContextLease::new(dir.path());
        seed.put_snapshot("race", 0, b"zero").unwrap();

        let mut winners = 0usize;
        let mut handles = Vec::new();
        for _ in 0..8 {
            let lease = Arc::new(FilesystemWorkingContextLease::new(dir.path()));
            handles.push(thread::spawn(move || {
                lease.cas_put_snapshot("race", 0, 1, b"one").unwrap()
            }));
        }
        let mut wins = 0;
        for h in handles {
            if h.join().unwrap() {
                wins += 1;
            }
        }
        winners = wins;
        // Exactly one CAS may succeed even across independent instances.
        assert_eq!(wins, 1, "cross-instance CAS lost mutual exclusion");
        let final_lease = FilesystemWorkingContextLease::new(dir.path());
        assert_eq!(final_lease.latest_revision("race").unwrap(), Some(1));
    }

    #[test]
    fn snapshot_file_permissions_are_restricted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let lease = FilesystemWorkingContextLease::new(dir.path());
        lease.put_snapshot("run-perm", 0, b"secret").unwrap();
        let run_dir = lease.run_dir("run-perm");
        let file = run_dir.join("revision-0.json");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "snapshot file must be 0600");
        let dir_mode = std::fs::metadata(&run_dir).unwrap().permissions().mode();
        assert_eq!(dir_mode & 0o777, 0o700, "run dir must be 0700");
    }
}
