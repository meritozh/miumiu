//! Clean-store format recognition, bounded reset planning, and recoverable
//! reset transactions.
//!
//! Reset never deletes the old store. It moves that era to a deterministic
//! quarantine under an exclusive lease and keeps a durable receipt so an
//! interrupted caller or later store open can finish the same transaction.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use ulid::Ulid;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

pub const STORE_MANIFEST_FILE: &str = ".mmdb-clean-store";
const STORE_MANIFEST_VERSION: u32 = 1;
const MAX_STORE_MANIFEST_BYTES: u64 = 4 * 1024;
const RESET_PLAN_VERSION: u32 = 1;
const RESET_JOURNAL_VERSION: u32 = 1;
const MAX_RESET_JOURNAL_BYTES: u64 = 16 * 1024;
pub const MAX_RESET_PLAN_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_RESET_SNAPSHOT_ENTRIES: u64 = 1_000_000;

const WORKSPACE_MARKERS: &[&str] = &[
    ".git",
    ".hg",
    ".jj",
    ".svn",
    "Cargo.toml",
    "go.work",
    "package.json",
    "pnpm-workspace.yaml",
    "pyproject.toml",
];

#[derive(Debug, thiserror::Error)]
pub enum StoreFormatError {
    #[error("store I/O ({operation}) at `{}`: {source}", path.display())]
    Io {
        operation: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid store format id `{0}`")]
    InvalidFormatId(String),
    #[error("invalid store era id `{0}`")]
    InvalidStoreEraId(String),
    #[error("store root `{}` is not a directory", .0.display())]
    StoreRootIsNotDirectory(PathBuf),
    #[error("store root `{}` is not empty", .0.display())]
    StoreRootIsNotEmpty(PathBuf),
    #[error("store root `{}` has no managed marker", .0.display())]
    MissingManagedMarker(PathBuf),
    #[error("store manifest `{}` is invalid", .0.display())]
    MalformedManifest(PathBuf),
    #[error("store format mismatch at `{}`: expected exact format `{expected}`, found `{found}`", path.display())]
    FormatMismatch {
        path: PathBuf,
        expected: String,
        found: String,
    },
    #[error("store lease `{}` is already open by another handle or process", .0.display())]
    StoreBusy(PathBuf),
    #[error("invalid store lease file `{}`", .0.display())]
    InvalidStoreLeaseFile(PathBuf),
    #[error("reset target `{}` is invalid: {reason}", path.display())]
    InvalidResetTarget { path: PathBuf, reason: &'static str },
    #[error("reset requires exactly one target, got {0}")]
    InvalidResetTargetCount(usize),
    #[error("reset plan TTL {0:?} is outside (0, MAX_RESET_PLAN_TTL]")]
    InvalidResetPlanTtl(Duration),
    #[error("HOME is unavailable for reset safety check")]
    HomeDirectoryUnavailable,
    #[error("invalid system time")]
    InvalidSystemTime,
    #[error("reset plan not yet valid (issued {issued_at_unix_ms}, now {now_unix_ms})")]
    ResetPlanNotYetValid {
        issued_at_unix_ms: u64,
        now_unix_ms: u64,
    },
    #[error("reset plan expired at {expires_at_unix_ms} (now {now_unix_ms})")]
    ResetPlanExpired {
        expires_at_unix_ms: u64,
        now_unix_ms: u64,
    },
    #[error("reset confirmation digest mismatch")]
    ResetPlanDigestMismatch,
    #[error("reset target `{}` changed after planning", .0.display())]
    ResetTargetChanged(PathBuf),
    #[error("reset snapshot at `{}` exceeded entry limit {limit}", path.display())]
    ResetSnapshotLimitExceeded { path: PathBuf, limit: u64 },
    #[error("new store era `{0}` must differ from old era")]
    ResetMustAdvanceStoreEra(StoreEraId),
    #[error("invalid reset journal or receipt at `{}`", .0.display())]
    InvalidResetJournal(PathBuf),
    #[error("conflicting reset transaction already recorded for `{}`", .0.display())]
    ResetTransactionConflict(PathBuf),
    #[error("unexpected reset directory layout at `{}`", .0.display())]
    InvalidResetLayout(PathBuf),
    #[error("reset destination `{}` already exists", .0.display())]
    ResetDestinationExists(PathBuf),
    #[error("reset of `{}` outcome unknown after rename ({detail}); retry is required", canonical_root.display())]
    ResetCommitOutcomeUnknown {
        canonical_root: PathBuf,
        detail: String,
    },
}

pub type StoreFormatResult<T> = Result<T, StoreFormatError>;

/// Opaque identity for one clean-store era (canonical uppercase ULID).
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StoreEraId(String);

impl StoreEraId {
    pub fn new() -> Self {
        Self(Ulid::new().to_string())
    }

    pub fn parse(value: impl Into<String>) -> StoreFormatResult<Self> {
        let value = value.into();
        let valid = Ulid::from_str(&value)
            .ok()
            .is_some_and(|parsed| value.len() == 26 && parsed.to_string() == value);
        if !valid {
            return Err(StoreFormatError::InvalidStoreEraId(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for StoreEraId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for StoreEraId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for StoreEraId {
    type Err = StoreFormatError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// Caller-owned identity for one exact on-disk store contract.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct StoreFormatDescriptor {
    format_id: String,
}

impl StoreFormatDescriptor {
    pub fn new(format_id: impl Into<String>) -> StoreFormatResult<Self> {
        let format_id = format_id.into();
        validate_format_id(&format_id)?;
        Ok(Self { format_id })
    }

    pub fn format_id(&self) -> &str {
        &self.format_id
    }

    pub(crate) fn new_manifest(&self) -> StoreFormatResult<StoreManifest> {
        StoreManifest::new(self.format_id.clone(), StoreEraId::new())
    }
}

/// Marker that makes a non-empty root recognizable as managed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreManifest {
    version: u32,
    format_id: String,
    store_era_id: StoreEraId,
}

impl StoreManifest {
    pub fn new(format_id: impl Into<String>, store_era_id: StoreEraId) -> StoreFormatResult<Self> {
        let format_id = format_id.into();
        validate_format_id(&format_id)?;
        Ok(Self {
            version: STORE_MANIFEST_VERSION,
            format_id,
            store_era_id,
        })
    }

    pub fn format_id(&self) -> &str {
        &self.format_id
    }

    pub fn store_era_id(&self) -> &StoreEraId {
        &self.store_era_id
    }

    /// Write the marker once, and only into an existing empty directory.
    pub fn write_new(&self, root: impl AsRef<Path>) -> StoreFormatResult<()> {
        let inspected = inspect_store_root(root.as_ref())?;
        if !matches!(inspected.state(), StoreRootState::Empty) {
            return Err(StoreFormatError::StoreRootIsNotEmpty(
                inspected.canonical_root,
            ));
        }
        let marker = inspected.canonical_root.join(STORE_MANIFEST_FILE);
        let bytes = serde_json::to_vec(self)
            .map_err(|_| StoreFormatError::MalformedManifest(marker.clone()))?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&marker)
            .map_err(|source| io_err("create store manifest", &marker, source))?;
        file.write_all(&bytes)
            .map_err(|source| io_err("write store manifest", &marker, source))?;
        file.sync_all()
            .map_err(|source| io_err("sync store manifest", &marker, source))?;
        sync_directory(&inspected.canonical_root)
    }

    fn decode(path: &Path, encoded: &str) -> StoreFormatResult<Self> {
        let manifest: Self = serde_json::from_str(encoded)
            .map_err(|_| StoreFormatError::MalformedManifest(path.to_path_buf()))?;
        if manifest.version != STORE_MANIFEST_VERSION {
            return Err(StoreFormatError::MalformedManifest(path.to_path_buf()));
        }
        validate_format_id(&manifest.format_id)
            .map_err(|_| StoreFormatError::MalformedManifest(path.to_path_buf()))?;
        StoreEraId::parse(manifest.store_era_id.as_str())
            .map_err(|_| StoreFormatError::MalformedManifest(path.to_path_buf()))?;
        Ok(manifest)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StoreRootState {
    Empty,
    Managed(StoreManifest),
    UnrecognizedNonEmpty,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InspectedStoreRoot {
    canonical_root: PathBuf,
    state: StoreRootState,
}

impl InspectedStoreRoot {
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn state(&self) -> &StoreRootState {
        &self.state
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ManagedStoreRoot {
    canonical_root: PathBuf,
    manifest: StoreManifest,
}

impl ManagedStoreRoot {
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn manifest(&self) -> &StoreManifest {
        &self.manifest
    }
}

/// Exclusive OS-backed lease held on a sibling lock file so renames of `root`
/// remain protected, and any interrupted reset journal completes on acquire.
#[derive(Debug)]
pub struct StoreLease {
    canonical_root: PathBuf,
    file: fs::File,
}

impl StoreLease {
    pub fn acquire(root: impl AsRef<Path>) -> StoreFormatResult<Self> {
        let lease = Self::acquire_without_recovery(root.as_ref())?;
        recover_active_reset(lease.canonical_root())?;
        Ok(lease)
    }

    fn acquire_without_recovery(root: &Path) -> StoreFormatResult<Self> {
        let canonical_root = canonicalize_lease_target(root)?;
        let parent = reset_parent(&canonical_root)?;
        let lock_path = parent.join(format!(
            ".mmdb-store-lease-{}.lock",
            root_digest(b"mmdb-store-lease-v1", &canonical_root)
        ));
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(StoreFormatError::InvalidStoreLeaseFile(lock_path));
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| io_err("open store lease", &lock_path, source))?;
        let meta = fs::symlink_metadata(&lock_path)
            .map_err(|source| io_err("inspect store lease", &lock_path, source))?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(StoreFormatError::InvalidStoreLeaseFile(lock_path));
        }
        match file.try_lock() {
            Ok(()) => Ok(Self {
                canonical_root,
                file,
            }),
            Err(fs::TryLockError::WouldBlock) => Err(StoreFormatError::StoreBusy(canonical_root)),
            Err(fs::TryLockError::Error(source)) => Err(io_err("acquire store lease", &lock_path, source)),
        }
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }
}

impl Drop for StoreLease {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Explicit broad paths a reset target must not equal, contain, or look like.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResetSafety {
    forbidden_broad_roots: Vec<PathBuf>,
}

impl ResetSafety {
    pub fn new(
        home_dir: Option<PathBuf>,
        workspace_roots: Vec<PathBuf>,
    ) -> StoreFormatResult<Self> {
        let mut forbidden = Vec::new();
        for path in home_dir.into_iter().chain(workspace_roots) {
            forbidden.push(
                fs::canonicalize(&path)
                    .map_err(|source| io_err("canonicalize reset safety root", &path, source))?,
            );
        }
        forbidden.sort();
        forbidden.dedup();
        Ok(Self {
            forbidden_broad_roots: forbidden,
        })
    }

    pub fn for_current_process(workspace_roots: Vec<PathBuf>) -> StoreFormatResult<Self> {
        let home_dir = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or(StoreFormatError::HomeDirectoryUnavailable)?;
        Self::new(Some(home_dir), workspace_roots)
    }

    fn validate_target(&self, target: &Path) -> StoreFormatResult<()> {
        if target.parent().is_none()
            || self
                .forbidden_broad_roots
                .iter()
                .any(|broad| target == broad || broad.starts_with(target))
        {
            return Err(StoreFormatError::InvalidResetTarget {
                path: target.to_path_buf(),
                reason: "target is filesystem root, home, or workspace root",
            });
        }
        for marker in WORKSPACE_MARKERS {
            let marker_path = target.join(marker);
            match fs::symlink_metadata(&marker_path) {
                Ok(_) => {
                    return Err(StoreFormatError::InvalidResetTarget {
                        path: target.to_path_buf(),
                        reason: "target contains workspace marker",
                    });
                }
                Err(source) if source.kind() == io::ErrorKind::NotFound => {}
                Err(source) => return Err(io_err("inspect workspace marker", &marker_path, source)),
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ResetPlanDigest(String);

impl ResetPlanDigest {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ResetPlanDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct MetadataSnapshot {
    digest: String,
    entry_count: u64,
    total_file_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResetTarget {
    canonical_path: PathBuf,
    store_era_id: StoreEraId,
    metadata: MetadataSnapshot,
}

impl ResetTarget {
    pub fn canonical_path(&self) -> &Path {
        &self.canonical_path
    }

    pub fn store_era_id(&self) -> &StoreEraId {
        &self.store_era_id
    }

    pub fn entry_count(&self) -> u64 {
        self.metadata.entry_count
    }

    pub fn total_file_bytes(&self) -> u64 {
        self.metadata.total_file_bytes
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResetPlan {
    expected_format_id: String,
    issued_at_unix_ms: u64,
    expires_at_unix_ms: u64,
    targets: Vec<ResetTarget>,
    digest: ResetPlanDigest,
}

impl ResetPlan {
    pub fn build(
        targets: &[PathBuf],
        expected_format_id: &str,
        issued_at: SystemTime,
        ttl: Duration,
        safety: &ResetSafety,
    ) -> StoreFormatResult<Self> {
        Self::build_with_entry_limit(
            targets,
            expected_format_id,
            issued_at,
            ttl,
            safety,
            MAX_RESET_SNAPSHOT_ENTRIES,
        )
    }

    fn build_with_entry_limit(
        targets: &[PathBuf],
        expected_format_id: &str,
        issued_at: SystemTime,
        ttl: Duration,
        safety: &ResetSafety,
        max_entries: u64,
    ) -> StoreFormatResult<Self> {
        validate_format_id(expected_format_id)?;
        let [target] = targets else {
            return Err(StoreFormatError::InvalidResetTargetCount(targets.len()));
        };
        let ttl_ms =
            u64::try_from(ttl.as_millis()).map_err(|_| StoreFormatError::InvalidResetPlanTtl(ttl))?;
        if ttl_ms == 0 || ttl > MAX_RESET_PLAN_TTL {
            return Err(StoreFormatError::InvalidResetPlanTtl(ttl));
        }
        let issued_at_unix_ms = unix_time_ms(issued_at)?;
        let expires_at_unix_ms = issued_at_unix_ms
            .checked_add(ttl_ms)
            .ok_or(StoreFormatError::InvalidResetPlanTtl(ttl))?;

        ensure_explicit_non_symlink_path(target)?;
        let canonical = fs::canonicalize(target)
            .map_err(|source| io_err("canonicalize reset target", target, source))?;
        safety.validate_target(&canonical)?;
        let managed = require_managed_store(target, expected_format_id)?;
        let metadata = snapshot_tree(managed.canonical_root(), max_entries)?;
        let resolved = vec![ResetTarget {
            canonical_path: managed.canonical_root,
            store_era_id: managed.manifest.store_era_id,
            metadata,
        }];
        let digest = digest_reset_plan(
            expected_format_id,
            issued_at_unix_ms,
            expires_at_unix_ms,
            &resolved,
        );
        Ok(Self {
            expected_format_id: expected_format_id.to_owned(),
            issued_at_unix_ms,
            expires_at_unix_ms,
            targets: resolved,
            digest,
        })
    }

    pub fn expected_format_id(&self) -> &str {
        &self.expected_format_id
    }

    pub fn issued_at_unix_ms(&self) -> u64 {
        self.issued_at_unix_ms
    }

    pub fn expires_at_unix_ms(&self) -> u64 {
        self.expires_at_unix_ms
    }

    pub fn targets(&self) -> &[ResetTarget] {
        &self.targets
    }

    pub fn digest(&self) -> &ResetPlanDigest {
        &self.digest
    }

    fn revalidate(
        &self,
        presented_digest: &str,
        now: SystemTime,
        safety: &ResetSafety,
    ) -> StoreFormatResult<()> {
        let now_ms = unix_time_ms(now)?;
        if now_ms < self.issued_at_unix_ms {
            return Err(StoreFormatError::ResetPlanNotYetValid {
                issued_at_unix_ms: self.issued_at_unix_ms,
                now_unix_ms: now_ms,
            });
        }
        if now_ms >= self.expires_at_unix_ms {
            return Err(StoreFormatError::ResetPlanExpired {
                expires_at_unix_ms: self.expires_at_unix_ms,
                now_unix_ms: now_ms,
            });
        }
        validate_plan_digest_envelope(self, presented_digest)?;
        let [target] = self.targets.as_slice() else {
            return Err(StoreFormatError::InvalidResetTargetCount(self.targets.len()));
        };
        ensure_explicit_non_symlink_path(&target.canonical_path)?;
        safety.validate_target(&target.canonical_path)?;
        let managed = require_managed_store(&target.canonical_path, &self.expected_format_id)?;
        if managed.manifest.store_era_id != target.store_era_id
            || snapshot_tree(&target.canonical_path, MAX_RESET_SNAPSHOT_ENTRIES)? != target.metadata
        {
            return Err(StoreFormatError::ResetTargetChanged(
                target.canonical_path.clone(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResetCommitReceipt {
    canonical_root: PathBuf,
    quarantine_path: PathBuf,
    old_store_era_id: StoreEraId,
    new_store_era_id: StoreEraId,
}

impl ResetCommitReceipt {
    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn quarantine_path(&self) -> &Path {
        &self.quarantine_path
    }

    pub fn old_store_era_id(&self) -> &StoreEraId {
        &self.old_store_era_id
    }

    pub fn new_store_era_id(&self) -> &StoreEraId {
        &self.new_store_era_id
    }
}

/// Replace one closed, unchanged managed store with a fresh empty era.
pub fn commit_reset(
    plan: &ResetPlan,
    presented_digest: &str,
    new_store_era_id: StoreEraId,
    workspace_roots: &[PathBuf],
) -> StoreFormatResult<ResetCommitReceipt> {
    let safety = ResetSafety::for_current_process(workspace_roots.to_vec())?;
    commit_reset_with(plan, presented_digest, new_store_era_id, SystemTime::now(), &safety)
}

fn commit_reset_with(
    plan: &ResetPlan,
    presented_digest: &str,
    new_store_era_id: StoreEraId,
    now: SystemTime,
    safety: &ResetSafety,
) -> StoreFormatResult<ResetCommitReceipt> {
    let [target] = plan.targets.as_slice() else {
        return Err(StoreFormatError::InvalidResetTargetCount(plan.targets.len()));
    };
    let canonical_root = &target.canonical_path;
    let _lease = StoreLease::acquire_without_recovery(canonical_root)?;
    validate_plan_digest_envelope(plan, presented_digest)?;
    let expected = ResetJournal::from_plan(plan, new_store_era_id)?;

    let receipt_path = journal_sibling_path(canonical_root, &plan.digest, "receipt");
    if let Some(committed) = read_reset_record(canonical_root, &receipt_path, true)? {
        if committed != expected {
            return Err(StoreFormatError::ResetTransactionConflict(
                canonical_root.clone(),
            ));
        }
        if managed_era_if_present(&committed.quarantine_path(canonical_root), &committed.expected_format_id)?.as_ref()
            != Some(&committed.old_store_era_id)
        {
            return Err(StoreFormatError::InvalidResetLayout(
                committed.quarantine_path(canonical_root),
            ));
        }
        sync_directory(reset_parent(canonical_root)?)?;
        return Ok(committed.receipt(canonical_root));
    }

    if let Some((journal_path, active)) = find_active_reset(canonical_root)? {
        if active != expected {
            return Err(StoreFormatError::ResetTransactionConflict(
                canonical_root.clone(),
            ));
        }
        return drive_reset_transaction(canonical_root, &journal_path, &active);
    }

    plan.revalidate(presented_digest, now, safety)?;
    let journal_path = journal_sibling_path(canonical_root, &plan.digest, "journal");
    for path in [
        journal_path.clone(),
        receipt_path,
        expected.quarantine_path(canonical_root),
        expected.staging_path(canonical_root),
    ] {
        require_absent(&path)?;
    }
    write_reset_journal(canonical_root, &journal_path, &expected)?;
    drive_reset_transaction(canonical_root, &journal_path, &expected)
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetJournal {
    version: u32,
    root_digest: String,
    plan_digest: ResetPlanDigest,
    issued_at_unix_ms: u64,
    expires_at_unix_ms: u64,
    expected_format_id: String,
    old_store_era_id: StoreEraId,
    new_store_era_id: StoreEraId,
    old_metadata: MetadataSnapshot,
}

impl ResetJournal {
    fn from_plan(plan: &ResetPlan, new_store_era_id: StoreEraId) -> StoreFormatResult<Self> {
        let [target] = plan.targets.as_slice() else {
            return Err(StoreFormatError::InvalidResetTargetCount(plan.targets.len()));
        };
        if target.store_era_id == new_store_era_id {
            return Err(StoreFormatError::ResetMustAdvanceStoreEra(new_store_era_id));
        }
        Ok(Self {
            version: RESET_JOURNAL_VERSION,
            root_digest: root_digest(b"mmdb-reset-root-v1", &target.canonical_path),
            plan_digest: plan.digest.clone(),
            issued_at_unix_ms: plan.issued_at_unix_ms,
            expires_at_unix_ms: plan.expires_at_unix_ms,
            expected_format_id: plan.expected_format_id.clone(),
            old_store_era_id: target.store_era_id.clone(),
            new_store_era_id,
            old_metadata: target.metadata.clone(),
        })
    }

    fn validate_for_root(
        &self,
        canonical_root: &Path,
        path: &Path,
        is_receipt: bool,
    ) -> StoreFormatResult<()> {
        let invalid = || StoreFormatError::InvalidResetJournal(path.to_path_buf());
        if self.version != RESET_JOURNAL_VERSION
            || self.root_digest != root_digest(b"mmdb-reset-root-v1", canonical_root)
            || self.old_store_era_id == self.new_store_era_id
            || validate_format_id(&self.expected_format_id).is_err()
            || StoreEraId::parse(self.old_store_era_id.as_str()).is_err()
            || StoreEraId::parse(self.new_store_era_id.as_str()).is_err()
        {
            return Err(invalid());
        }
        let target = ResetTarget {
            canonical_path: canonical_root.to_path_buf(),
            store_era_id: self.old_store_era_id.clone(),
            metadata: self.old_metadata.clone(),
        };
        if digest_reset_plan(
            &self.expected_format_id,
            self.issued_at_unix_ms,
            self.expires_at_unix_ms,
            &[target],
        ) != self.plan_digest
        {
            return Err(invalid());
        }
        let ext = if is_receipt { "receipt" } else { "journal" };
        if path != journal_sibling_path(canonical_root, &self.plan_digest, ext) {
            return Err(invalid());
        }
        let parent = reset_parent(canonical_root)?;
        for sibling in [path, &self.quarantine_path(canonical_root), &self.staging_path(canonical_root)] {
            if sibling.parent() != Some(parent) || sibling.file_name().is_none() {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn quarantine_path(&self, canonical_root: &Path) -> PathBuf {
        reset_sibling(
            canonical_root,
            &format!(".mmdb-reset-{}-old-{}", self.root_digest, self.old_store_era_id),
        )
    }

    fn staging_path(&self, canonical_root: &Path) -> PathBuf {
        reset_sibling(
            canonical_root,
            &format!(".mmdb-reset-{}-new-{}", self.root_digest, self.new_store_era_id),
        )
    }

    fn receipt(&self, canonical_root: &Path) -> ResetCommitReceipt {
        ResetCommitReceipt {
            canonical_root: canonical_root.to_path_buf(),
            quarantine_path: self.quarantine_path(canonical_root),
            old_store_era_id: self.old_store_era_id.clone(),
            new_store_era_id: self.new_store_era_id.clone(),
        }
    }
}

fn validate_plan_digest_envelope(
    plan: &ResetPlan,
    presented_digest: &str,
) -> StoreFormatResult<()> {
    let expected = digest_reset_plan(
        &plan.expected_format_id,
        plan.issued_at_unix_ms,
        plan.expires_at_unix_ms,
        &plan.targets,
    );
    if expected != plan.digest || presented_digest != plan.digest.as_str() {
        return Err(StoreFormatError::ResetPlanDigestMismatch);
    }
    Ok(())
}

fn drive_reset_transaction(
    canonical_root: &Path,
    journal_path: &Path,
    journal: &ResetJournal,
) -> StoreFormatResult<ResetCommitReceipt> {
    journal.validate_for_root(canonical_root, journal_path, false)?;
    let parent = reset_parent(canonical_root)?;
    let quarantine_path = journal.quarantine_path(canonical_root);
    let staging_path = journal.staging_path(canonical_root);

    let root_era = managed_era_if_present(canonical_root, &journal.expected_format_id)?;
    let quarantine_era = managed_era_if_present(&quarantine_path, &journal.expected_format_id)?;
    match (root_era.as_ref(), quarantine_era.as_ref()) {
        (Some(root), None) if root == &journal.old_store_era_id => {
            if snapshot_tree(canonical_root, MAX_RESET_SNAPSHOT_ENTRIES)? != journal.old_metadata {
                return Err(StoreFormatError::ResetTargetChanged(
                    canonical_root.to_path_buf(),
                ));
            }
            ensure_fresh_staging(&staging_path, journal)?;
            fs::rename(canonical_root, &quarantine_path)
                .map_err(|source| io_err("move old store to reset quarantine", canonical_root, source))?;
            sync_directory(parent)?;
        }
        (None, Some(q)) if q == &journal.old_store_era_id => {}
        (Some(root), Some(q))
            if root == &journal.new_store_era_id && q == &journal.old_store_era_id =>
        {
            return publish_reset_receipt(canonical_root, journal_path, journal);
        }
        _ => {
            return Err(StoreFormatError::InvalidResetLayout(
                canonical_root.to_path_buf(),
            ));
        }
    }

    if managed_era_if_present(canonical_root, &journal.expected_format_id)?.is_none()
        && managed_era_if_present(&quarantine_path, &journal.expected_format_id)?.as_ref()
            == Some(&journal.old_store_era_id)
    {
        ensure_fresh_staging(&staging_path, journal)?;
        fs::rename(&staging_path, canonical_root).map_err(|source| {
            StoreFormatError::ResetCommitOutcomeUnknown {
                canonical_root: canonical_root.to_path_buf(),
                detail: source.to_string(),
            }
        })?;
        sync_directory(parent).map_err(|err| StoreFormatError::ResetCommitOutcomeUnknown {
            canonical_root: canonical_root.to_path_buf(),
            detail: err.to_string(),
        })?;
    }

    publish_reset_receipt(canonical_root, journal_path, journal)
}

fn ensure_fresh_staging(staging_path: &Path, journal: &ResetJournal) -> StoreFormatResult<()> {
    let parent = staging_path
        .parent()
        .ok_or_else(|| StoreFormatError::InvalidResetLayout(staging_path.to_path_buf()))?;
    match fs::symlink_metadata(staging_path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => return Err(StoreFormatError::InvalidResetLayout(staging_path.to_path_buf())),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(staging_path)
                .map_err(|source| io_err("create reset staging directory", staging_path, source))?;
            sync_directory(parent)?;
        }
        Err(source) => return Err(io_err("inspect reset staging directory", staging_path, source)),
    }
    match inspect_store_root(staging_path)?.state() {
        StoreRootState::Empty => StoreManifest::new(
            journal.expected_format_id.clone(),
            journal.new_store_era_id.clone(),
        )?
        .write_new(staging_path),
        StoreRootState::Managed(manifest)
            if manifest.format_id() == journal.expected_format_id
                && manifest.store_era_id() == &journal.new_store_era_id
                && dir_contains_only_manifest(staging_path)? =>
        {
            Ok(())
        }
        _ => Err(StoreFormatError::InvalidResetLayout(staging_path.to_path_buf())),
    }
}

fn publish_reset_receipt(
    canonical_root: &Path,
    journal_path: &Path,
    journal: &ResetJournal,
) -> StoreFormatResult<ResetCommitReceipt> {
    let root_era = managed_era_if_present(canonical_root, &journal.expected_format_id)?;
    let quarantine_era = managed_era_if_present(
        &journal.quarantine_path(canonical_root),
        &journal.expected_format_id,
    )?;
    if root_era.as_ref() != Some(&journal.new_store_era_id)
        || quarantine_era.as_ref() != Some(&journal.old_store_era_id)
    {
        return Err(StoreFormatError::InvalidResetLayout(
            canonical_root.to_path_buf(),
        ));
    }
    let staging_path = journal.staging_path(canonical_root);
    match fs::symlink_metadata(&staging_path) {
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            match inspect_store_root(&staging_path)?.state() {
                StoreRootState::Empty => {}
                StoreRootState::Managed(m)
                    if m.format_id() == journal.expected_format_id
                        && m.store_era_id() == &journal.new_store_era_id
                        && dir_contains_only_manifest(&staging_path)? => {}
                _ => return Err(StoreFormatError::InvalidResetLayout(staging_path)),
            }
        }
        Ok(_) => return Err(StoreFormatError::InvalidResetLayout(staging_path)),
        Err(source) => return Err(io_err("inspect reset staging residue", &staging_path, source)),
    }

    let receipt_path = journal_sibling_path(canonical_root, &journal.plan_digest, "receipt");
    require_absent(&receipt_path)?;
    fs::rename(journal_path, &receipt_path).map_err(|source| {
        StoreFormatError::ResetCommitOutcomeUnknown {
            canonical_root: canonical_root.to_path_buf(),
            detail: source.to_string(),
        }
    })?;
    sync_directory(reset_parent(canonical_root)?).map_err(|err| {
        StoreFormatError::ResetCommitOutcomeUnknown {
            canonical_root: canonical_root.to_path_buf(),
            detail: err.to_string(),
        }
    })?;
    Ok(journal.receipt(canonical_root))
}

fn write_reset_journal(
    canonical_root: &Path,
    journal_path: &Path,
    journal: &ResetJournal,
) -> StoreFormatResult<()> {
    journal.validate_for_root(canonical_root, journal_path, false)?;
    let bytes = serde_json::to_vec(journal)
        .map_err(|_| StoreFormatError::InvalidResetJournal(journal_path.to_path_buf()))?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(journal_path)
        .map_err(|source| io_err("create reset journal", journal_path, source))?;
    file.write_all(&bytes)
        .map_err(|source| io_err("write reset journal", journal_path, source))?;
    file.sync_all()
        .map_err(|source| io_err("sync reset journal", journal_path, source))?;
    sync_directory(reset_parent(canonical_root)?)
}

fn recover_active_reset(canonical_root: &Path) -> StoreFormatResult<()> {
    if let Some((journal_path, journal)) = find_active_reset(canonical_root)? {
        drive_reset_transaction(canonical_root, &journal_path, &journal)?;
    }
    Ok(())
}

fn find_active_reset(canonical_root: &Path) -> StoreFormatResult<Option<(PathBuf, ResetJournal)>> {
    let parent = reset_parent(canonical_root)?;
    let prefix = format!(
        ".mmdb-reset-journal-{}-",
        root_digest(b"mmdb-reset-root-v1", canonical_root)
    );
    let mut found = None;
    for entry in fs::read_dir(parent).map_err(|source| io_err("scan reset journals", parent, source))? {
        let entry = entry.map_err(|source| io_err("read reset journal entry", parent, source))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".journal") {
            continue;
        }
        let path = entry.path();
        let journal = read_reset_record(canonical_root, &path, false)?
            .ok_or_else(|| StoreFormatError::InvalidResetJournal(path.clone()))?;
        if found.is_some() {
            return Err(StoreFormatError::ResetTransactionConflict(
                canonical_root.to_path_buf(),
            ));
        }
        found = Some((path, journal));
    }
    Ok(found)
}

fn read_reset_record(
    canonical_root: &Path,
    path: &Path,
    is_receipt: bool,
) -> StoreFormatResult<Option<ResetJournal>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err("inspect reset journal", path, source)),
    };
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_RESET_JOURNAL_BYTES {
        return Err(StoreFormatError::InvalidResetJournal(path.to_path_buf()));
    }
    let encoded = fs::read_to_string(path)
        .map_err(|_| StoreFormatError::InvalidResetJournal(path.to_path_buf()))?;
    let journal: ResetJournal = serde_json::from_str(&encoded)
        .map_err(|_| StoreFormatError::InvalidResetJournal(path.to_path_buf()))?;
    journal.validate_for_root(canonical_root, path, is_receipt)?;
    Ok(Some(journal))
}

fn managed_era_if_present(
    path: &Path,
    expected_format_id: &str,
) -> StoreFormatResult<Option<StoreEraId>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => return Err(StoreFormatError::InvalidResetLayout(path.to_path_buf())),
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(io_err("inspect reset layout directory", path, source)),
    }
    let inspected = inspect_store_root(path)?;
    match inspected.state {
        StoreRootState::Managed(manifest) if manifest.format_id == expected_format_id => {
            Ok(Some(manifest.store_era_id))
        }
        _ => Err(StoreFormatError::InvalidResetLayout(path.to_path_buf())),
    }
}

fn dir_contains_only_manifest(root: &Path) -> StoreFormatResult<bool> {
    let mut saw_manifest = false;
    for entry in fs::read_dir(root).map_err(|source| io_err("read staging dir", root, source))? {
        let entry = entry.map_err(|source| io_err("read staging entry", root, source))?;
        if entry.file_name() == STORE_MANIFEST_FILE && !saw_manifest {
            saw_manifest = true;
        } else {
            return Ok(false);
        }
    }
    Ok(saw_manifest)
}

/// Inspect an existing directory without interpreting any legacy contents.
pub fn inspect_store_root(root: impl AsRef<Path>) -> StoreFormatResult<InspectedStoreRoot> {
    let root = root.as_ref();
    let meta = fs::symlink_metadata(root).map_err(|source| io_err("inspect store root", root, source))?;
    if !meta.is_dir() {
        return Err(StoreFormatError::StoreRootIsNotDirectory(root.to_path_buf()));
    }
    let canonical_root =
        fs::canonicalize(root).map_err(|source| io_err("canonicalize store root", root, source))?;
    let mut has_entries = false;
    let mut has_marker = false;
    for entry in fs::read_dir(&canonical_root)
        .map_err(|source| io_err("read store root", &canonical_root, source))?
    {
        let entry = entry
            .map_err(|source| io_err("read store root entry", &canonical_root, source))?;
        has_entries = true;
        if entry.file_name() == STORE_MANIFEST_FILE {
            has_marker = true;
        }
    }
    let state = if !has_entries {
        StoreRootState::Empty
    } else if !has_marker {
        StoreRootState::UnrecognizedNonEmpty
    } else {
        let marker = canonical_root.join(STORE_MANIFEST_FILE);
        let meta = fs::symlink_metadata(&marker)
            .map_err(|source| io_err("inspect store manifest", &marker, source))?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_STORE_MANIFEST_BYTES
        {
            return Err(StoreFormatError::MalformedManifest(marker));
        }
        let encoded = fs::read_to_string(&marker)
            .map_err(|source| io_err("read store manifest", &marker, source))?;
        StoreRootState::Managed(StoreManifest::decode(&marker, &encoded)?)
    };
    Ok(InspectedStoreRoot {
        canonical_root,
        state,
    })
}

/// Require a native marker whose format id exactly matches the caller.
pub fn require_managed_store(
    root: impl AsRef<Path>,
    expected_format_id: &str,
) -> StoreFormatResult<ManagedStoreRoot> {
    validate_format_id(expected_format_id)?;
    let inspected = inspect_store_root(root)?;
    let manifest = match inspected.state {
        StoreRootState::Managed(manifest) => manifest,
        StoreRootState::Empty | StoreRootState::UnrecognizedNonEmpty => {
            return Err(StoreFormatError::MissingManagedMarker(
                inspected.canonical_root,
            ));
        }
    };
    if manifest.format_id != expected_format_id {
        return Err(StoreFormatError::FormatMismatch {
            path: inspected.canonical_root,
            expected: expected_format_id.to_owned(),
            found: manifest.format_id,
        });
    }
    Ok(ManagedStoreRoot {
        canonical_root: inspected.canonical_root,
        manifest,
    })
}

fn validate_format_id(format_id: &str) -> StoreFormatResult<()> {
    let valid = !format_id.is_empty()
        && format_id.len() <= 128
        && format_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(StoreFormatError::InvalidFormatId(format_id.to_owned()));
    }
    Ok(())
}

fn canonicalize_lease_target(path: &Path) -> StoreFormatResult<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| io_err("resolve current directory", path, source))?
            .join(path)
    };
    match fs::canonicalize(&absolute) {
        Ok(canonical) => Ok(canonical),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            let parent = absolute
                .parent()
                .ok_or_else(|| StoreFormatError::InvalidResetTarget {
                    path: absolute.clone(),
                    reason: "target has no parent directory",
                })?;
            let name = absolute
                .file_name()
                .ok_or_else(|| StoreFormatError::InvalidResetTarget {
                    path: absolute.clone(),
                    reason: "target has no file name",
                })?;
            Ok(fs::canonicalize(parent)
                .map_err(|source| io_err("canonicalize lease parent", parent, source))?
                .join(name))
        }
        Err(source) => Err(io_err("canonicalize lease target", &absolute, source)),
    }
}

fn ensure_explicit_non_symlink_path(path: &Path) -> StoreFormatResult<()> {
    if !path.is_absolute() {
        return Err(StoreFormatError::InvalidResetTarget {
            path: path.to_path_buf(),
            reason: "reset target must be absolute",
        });
    }
    let mut prefix = PathBuf::new();
    for component in path.components() {
        if matches!(component, Component::CurDir | Component::ParentDir) {
            return Err(StoreFormatError::InvalidResetTarget {
                path: path.to_path_buf(),
                reason: "reset target has relative component",
            });
        }
        prefix.push(component.as_os_str());
        let meta = fs::symlink_metadata(&prefix)
            .map_err(|source| io_err("inspect reset path component", &prefix, source))?;
        if meta.file_type().is_symlink() {
            return Err(StoreFormatError::InvalidResetTarget {
                path: prefix,
                reason: "reset target traverses symlink",
            });
        }
    }
    Ok(())
}

fn snapshot_tree(root: &Path, max_entries: u64) -> StoreFormatResult<MetadataSnapshot> {
    struct State {
        hasher: blake3::Hasher,
        entry_count: u64,
        total_file_bytes: u64,
        max_entries: u64,
    }

    fn walk(root: &Path, path: &Path, state: &mut State) -> StoreFormatResult<()> {
        let meta = fs::symlink_metadata(path)
            .map_err(|source| io_err("inspect reset snapshot entry", path, source))?;
        if meta.file_type().is_symlink() || (!meta.is_dir() && !meta.is_file()) {
            return Err(StoreFormatError::InvalidResetTarget {
                path: path.to_path_buf(),
                reason: "unsupported symlink or special file inside reset root",
            });
        }
        state.entry_count = state.entry_count.saturating_add(1);
        if state.entry_count > state.max_entries {
            return Err(StoreFormatError::ResetSnapshotLimitExceeded {
                path: path.to_path_buf(),
                limit: state.max_entries,
            });
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| StoreFormatError::ResetTargetChanged(root.to_path_buf()))?;
        update_path(&mut state.hasher, relative);
        state.hasher.update(&[if meta.is_dir() { b'd' } else { b'f' }]);
        update_metadata(&mut state.hasher, &meta);
        if meta.is_file() {
            state.total_file_bytes = state
                .total_file_bytes
                .checked_add(meta.len())
                .ok_or_else(|| StoreFormatError::ResetSnapshotLimitExceeded {
                    path: path.to_path_buf(),
                    limit: state.max_entries,
                })?;
            return Ok(());
        }
        let mut children = fs::read_dir(path)
            .map_err(|source| io_err("read reset directory", path, source))?
            .map(|res| {
                res.map(|entry| entry.path())
                    .map_err(|source| io_err("read reset entry", path, source))
            })
            .collect::<StoreFormatResult<Vec<_>>>()?;
        children.sort();
        for child in children {
            walk(root, &child, state)?;
        }
        Ok(())
    }

    let mut state = State {
        hasher: blake3::Hasher::new(),
        entry_count: 0,
        total_file_bytes: 0,
        max_entries,
    };
    walk(root, root, &mut state)?;
    Ok(MetadataSnapshot {
        digest: state.hasher.finalize().to_hex().to_string(),
        entry_count: state.entry_count,
        total_file_bytes: state.total_file_bytes,
    })
}

fn update_path(hasher: &mut blake3::Hasher, path: &Path) {
    #[cfg(unix)]
    let bytes = path.as_os_str().as_bytes();
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().as_bytes();
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn update_metadata(hasher: &mut blake3::Hasher, metadata: &fs::Metadata) {
    hasher.update(&metadata.len().to_le_bytes());
    #[cfg(unix)]
    for value in [
        metadata.dev(),
        metadata.ino(),
        u64::from(metadata.mode()),
        metadata.mtime() as u64,
        metadata.mtime_nsec() as u64,
        metadata.ctime() as u64,
        metadata.ctime_nsec() as u64,
    ] {
        hasher.update(&value.to_le_bytes());
    }
    #[cfg(not(unix))]
    {
        let ms = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_millis()).ok())
            .unwrap_or_default();
        hasher.update(&ms.to_le_bytes());
        hasher.update(&[u8::from(metadata.permissions().readonly())]);
    }
}

fn digest_reset_plan(
    expected_format_id: &str,
    issued_at_unix_ms: u64,
    expires_at_unix_ms: u64,
    targets: &[ResetTarget],
) -> ResetPlanDigest {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mmdb-reset-plan");
    hasher.update(&RESET_PLAN_VERSION.to_le_bytes());
    update_bytes(&mut hasher, expected_format_id.as_bytes());
    hasher.update(&issued_at_unix_ms.to_le_bytes());
    hasher.update(&expires_at_unix_ms.to_le_bytes());
    hasher.update(&(targets.len() as u64).to_le_bytes());
    for target in targets {
        update_path(&mut hasher, &target.canonical_path);
        update_bytes(&mut hasher, target.store_era_id.as_str().as_bytes());
        update_bytes(&mut hasher, target.metadata.digest.as_bytes());
        hasher.update(&target.metadata.entry_count.to_le_bytes());
        hasher.update(&target.metadata.total_file_bytes.to_le_bytes());
    }
    ResetPlanDigest(hasher.finalize().to_hex().to_string())
}

fn update_bytes(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn root_digest(domain: &[u8], canonical_root: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    update_path(&mut hasher, canonical_root);
    hasher.finalize().to_hex().to_string()
}

fn reset_parent(canonical_root: &Path) -> StoreFormatResult<&Path> {
    let parent = canonical_root
        .parent()
        .ok_or_else(|| StoreFormatError::InvalidResetTarget {
            path: canonical_root.to_path_buf(),
            reason: "root has no parent",
        })?;
    let canonical =
        fs::canonicalize(parent).map_err(|source| io_err("canonicalize parent", parent, source))?;
    if canonical != parent {
        return Err(StoreFormatError::InvalidResetTarget {
            path: parent.to_path_buf(),
            reason: "parent path is not canonical",
        });
    }
    Ok(parent)
}

fn reset_sibling(canonical_root: &Path, name: &str) -> PathBuf {
    canonical_root
        .parent()
        .expect("validated reset roots always have a parent")
        .join(name)
}

fn journal_sibling_path(canonical_root: &Path, digest: &ResetPlanDigest, ext: &str) -> PathBuf {
    reset_sibling(
        canonical_root,
        &format!(
            ".mmdb-reset-journal-{}-{digest}.{ext}",
            root_digest(b"mmdb-reset-root-v1", canonical_root)
        ),
    )
}

fn require_absent(path: &Path) -> StoreFormatResult<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(StoreFormatError::ResetDestinationExists(path.to_path_buf())),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(io_err("inspect reset destination", path, source)),
    }
}

fn sync_directory(path: &Path) -> StoreFormatResult<()> {
    fs::File::open(path)
        .map_err(|source| io_err("open directory for sync", path, source))?
        .sync_all()
        .map_err(|source| io_err("sync directory", path, source))
}

fn unix_time_ms(time: SystemTime) -> StoreFormatResult<u64> {
    let elapsed = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| StoreFormatError::InvalidSystemTime)?;
    u64::try_from(elapsed.as_millis()).map_err(|_| StoreFormatError::InvalidSystemTime)
}

fn io_err(operation: &'static str, path: &Path, source: io::Error) -> StoreFormatError {
    StoreFormatError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let n = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mmdb-store-format-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir(&path).expect("create test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn init_managed(dir: &Path, name: &str, format: &str) -> (PathBuf, StoreEraId) {
        let root = dir.join(name);
        fs::create_dir(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();
        let manifest = StoreFormatDescriptor::new(format)
            .unwrap()
            .new_manifest()
            .unwrap();
        let era = manifest.store_era_id().clone();
        manifest.write_new(&canonical).unwrap();
        fs::write(canonical.join("data.bin"), b"era payload").unwrap();
        (canonical, era)
    }

    #[test]
    fn manifest_and_format_recognition() {
        let root = TestDir::new("recognize");
        let empty = inspect_store_root(root.path()).unwrap();
        assert!(matches!(empty.state(), StoreRootState::Empty));

        assert!(matches!(
            StoreFormatDescriptor::new(""),
            Err(StoreFormatError::InvalidFormatId(_))
        ));
        assert!(matches!(
            StoreFormatDescriptor::new("bad space"),
            Err(StoreFormatError::InvalidFormatId(_))
        ));
        assert!(matches!(
            StoreEraId::parse("8ZZZZZZZZZZZZZZZZZZZZZZZZZ"),
            Err(StoreFormatError::InvalidStoreEraId(_))
        ));
        assert!(matches!(
            StoreEraId::parse("01arz3ndektsv4rrffq69g5fav"),
            Err(StoreFormatError::InvalidStoreEraId(_))
        ));

        let era = StoreEraId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let manifest = StoreManifest::new("memory-v1", era).unwrap();
        manifest.write_new(root.path()).unwrap();
        assert_eq!(
            inspect_store_root(root.path()).unwrap().state(),
            &StoreRootState::Managed(manifest.clone())
        );
        assert_eq!(
            require_managed_store(root.path(), "memory-v1")
                .unwrap()
                .manifest(),
            &manifest
        );
        assert!(matches!(
            require_managed_store(root.path(), "other-v1"),
            Err(StoreFormatError::FormatMismatch { .. })
        ));

        let non_empty = TestDir::new("legacy");
        fs::write(non_empty.path().join("legacy.data"), b"x").unwrap();
        assert!(matches!(
            inspect_store_root(non_empty.path()).unwrap().state(),
            StoreRootState::UnrecognizedNonEmpty
        ));
    }

    #[test]
    fn store_lease_excludes_handles_and_child_processes() {
        let dir = TestDir::new("lease");
        let root = dir.path().join("db");
        fs::create_dir(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();

        let lease = StoreLease::acquire(&root).unwrap();
        assert!(matches!(
            StoreLease::acquire(&canonical),
            Err(StoreFormatError::StoreBusy(p)) if p == canonical
        ));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "store_format::tests::store_lease_child_probe",
                "--nocapture",
            ])
            .env("MMDB_STORE_LEASE_CHILD_PROBE", &root)
            .status()
            .unwrap();
        assert!(status.success());

        drop(lease);
        StoreLease::acquire(&root).unwrap();
    }

    #[test]
    fn store_lease_child_probe() {
        let Some(root) = std::env::var_os("MMDB_STORE_LEASE_CHILD_PROBE") else {
            return;
        };
        let canonical = fs::canonicalize(&root).unwrap();
        assert!(matches!(
            StoreLease::acquire(&root),
            Err(StoreFormatError::StoreBusy(p)) if p == canonical
        ));
    }

    #[test]
    fn reset_safety_and_plan_validation() {
        let dir = TestDir::new("safety");
        let base = fs::canonicalize(dir.path()).unwrap();
        let (store, _) = init_managed(&base, "store", "memory-v1");
        assert!(ResetSafety::new(Some(base.clone()), vec![base.join("ws")]).is_err());
        let ws = base.join("ws");
        fs::create_dir(&ws).unwrap();
        let safety = ResetSafety::new(Some(base.clone()), vec![ws.clone()]).unwrap();

        // Home, filesystem root, workspace marker, relative path, and symlink targets fail.
        for bad in [PathBuf::from("/"), base.clone(), ws.clone(), PathBuf::from("relative")] {
            assert!(ResetPlan::build(&[bad], "memory-v1", SystemTime::now(), Duration::from_secs(60), &safety).is_err());
        }
        let marked = base.join("marked");
        fs::create_dir(&marked).unwrap();
        StoreManifest::new("memory-v1", StoreEraId::new())
            .unwrap()
            .write_new(&marked)
            .unwrap();
        fs::create_dir(marked.join(".git")).unwrap();
        assert!(matches!(
            ResetPlan::build(&[marked], "memory-v1", SystemTime::now(), Duration::from_secs(60), &safety),
            Err(StoreFormatError::InvalidResetTarget { .. })
        ));
        #[cfg(unix)]
        {
            let link = base.join("link");
            std::os::unix::fs::symlink(&store, &link).unwrap();
            assert!(matches!(
                ResetPlan::build(&[link], "memory-v1", SystemTime::now(), Duration::from_secs(60), &safety),
                Err(StoreFormatError::InvalidResetTarget { .. })
            ));
        }

        // Snapshot entry limit and plan expiry / mutation / digest validation.
        assert!(matches!(
            ResetPlan::build_with_entry_limit(
                std::slice::from_ref(&store),
                "memory-v1",
                UNIX_EPOCH + Duration::from_secs(100),
                Duration::from_secs(10),
                &safety,
                1,
            ),
            Err(StoreFormatError::ResetSnapshotLimitExceeded { limit: 1, .. })
        ));

        let t0 = UNIX_EPOCH + Duration::from_secs(1_000);
        let plan = ResetPlan::build(
            std::slice::from_ref(&store),
            "memory-v1",
            t0,
            Duration::from_secs(300),
            &safety,
        )
        .unwrap();
        assert_eq!(plan.targets()[0].entry_count(), 3);
        assert_eq!(plan.expires_at_unix_ms(), 1_300_000);

        assert!(matches!(
            plan.revalidate("0".repeat(64).as_str(), t0, &safety),
            Err(StoreFormatError::ResetPlanDigestMismatch)
        ));
        assert!(matches!(
            plan.revalidate(plan.digest().as_str(), t0 + Duration::from_secs(300), &safety),
            Err(StoreFormatError::ResetPlanExpired { .. })
        ));
        fs::write(store.join("data.bin"), b"mutated").unwrap();
        assert!(matches!(
            plan.revalidate(plan.digest().as_str(), t0 + Duration::from_secs(10), &safety),
            Err(StoreFormatError::ResetTargetChanged(_))
        ));
    }

    #[test]
    fn commit_reset_quarantines_replays_and_recovers_interrupted_journal() {
        let dir = TestDir::new("commit");
        let base = fs::canonicalize(dir.path()).unwrap();
        let (store, old_era) = init_managed(&base, "store", "memory-v1");
        let safety = ResetSafety::new(None, Vec::new()).unwrap();
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000);
        let plan = ResetPlan::build(
            std::slice::from_ref(&store),
            "memory-v1",
            t0,
            Duration::from_secs(300),
            &safety,
        )
        .unwrap();
        let new_era = StoreEraId::new();

        let receipt =
            commit_reset_with(&plan, plan.digest().as_str(), new_era.clone(), t0, &safety)
                .unwrap();
        assert_eq!(receipt.old_store_era_id(), &old_era);
        assert_eq!(receipt.new_store_era_id(), &new_era);
        assert_eq!(
            fs::read(receipt.quarantine_path().join("data.bin")).unwrap(),
            b"era payload"
        );
        assert_eq!(
            require_managed_store(&store, "memory-v1")
                .unwrap()
                .manifest()
                .store_era_id(),
            &new_era
        );

        // Retrying the same reset after expiry returns the original receipt idempotently.
        let replay = commit_reset_with(
            &plan,
            plan.digest().as_str(),
            new_era,
            t0 + Duration::from_secs(600),
            &safety,
        )
        .unwrap();
        assert_eq!(replay, receipt);
        assert!(matches!(
            commit_reset_with(&plan, plan.digest().as_str(), StoreEraId::new(), t0, &safety),
            Err(StoreFormatError::ResetTransactionConflict(_))
        ));

        // Simulate an interrupted reset journal after old root was quarantined; StoreLease finishes it.
        let (store2, old2) = init_managed(&base, "store2", "memory-v1");
        let plan2 = ResetPlan::build(
            std::slice::from_ref(&store2),
            "memory-v1",
            t0,
            Duration::from_secs(300),
            &safety,
        )
        .unwrap();
        let new2 = StoreEraId::new();
        let journal = ResetJournal::from_plan(&plan2, new2.clone()).unwrap();
        let jpath = journal_sibling_path(&store2, &plan2.digest, "journal");
        write_reset_journal(&store2, &jpath, &journal).unwrap();
        fs::rename(&store2, journal.quarantine_path(&store2)).unwrap();

        let _lease = StoreLease::acquire(&store2).unwrap();
        assert_eq!(
            require_managed_store(&store2, "memory-v1")
                .unwrap()
                .manifest()
                .store_era_id(),
            &new2
        );
        assert_eq!(
            require_managed_store(&journal.quarantine_path(&store2), "memory-v1")
                .unwrap()
                .manifest()
                .store_era_id(),
            &old2
        );

        // Tampered or symlinked journals fail closed.
        let (store3, _) = init_managed(&base, "store3", "memory-v1");
        let plan3 = ResetPlan::build(
            std::slice::from_ref(&store3),
            "memory-v1",
            t0,
            Duration::from_secs(300),
            &safety,
        )
        .unwrap();
        let jpath3 = journal_sibling_path(&store3, &plan3.digest, "journal");
        fs::write(&jpath3, "{corrupt json").unwrap();
        assert!(matches!(
            StoreLease::acquire(&store3),
            Err(StoreFormatError::InvalidResetJournal(_))
        ));
    }
}
