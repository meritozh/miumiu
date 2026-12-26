//! Clean-store format recognition and exclusive store leases.
//!
//! A managed store root carries a manifest naming its exact format and era.
//! Opening checks that format and never converts an older one; the one way
//! past a format change is to set the whole store aside and start fresh.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use ulid::Ulid;

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;

pub const STORE_MANIFEST_FILE: &str = ".mmdb-clean-store";
const STORE_MANIFEST_VERSION: u32 = 1;
const MAX_STORE_MANIFEST_BYTES: u64 = 4 * 1024;
#[derive(Debug, thiserror::Error)]
pub enum StoreFormatError {
    #[error("store I/O at `{path}`: {err}", path = .0.display(), err = .1)]
    Io(PathBuf, #[source] io::Error),
    #[error("store lease `{}` is already open by another handle or process", .0.display())]
    Busy(PathBuf),
    #[error("store format mismatch at `{}`: expected exact format `{expected}`, found `{found}`", path.display())]
    FormatMismatch { path: PathBuf, expected: String, found: String },
    #[error("{0}")]
    Invalid(String),
}

pub type StoreFormatResult<T> = Result<T, StoreFormatError>;

/// Opaque identity for one clean-store era (canonical uppercase ULID).
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StoreEraId(String);

impl StoreEraId {
    pub fn new() -> Self {
        Self(Ulid::generate().to_string())
    }

    pub fn parse(value: impl Into<String>) -> StoreFormatResult<Self> {
        let value = value.into();
        let valid = Ulid::from_str(&value)
            .ok()
            .is_some_and(|parsed| value.len() == 26 && parsed.to_string() == value);
        if !valid {
            return Err(StoreFormatError::Invalid(format!("invalid store era id `{value}`")));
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
        Ok(Self { version: STORE_MANIFEST_VERSION, format_id, store_era_id })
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
            return Err(StoreFormatError::Invalid(format!(
                "store root `{}` is not empty",
                inspected.canonical_root.display()
            )));
        }
        let marker = inspected.canonical_root.join(STORE_MANIFEST_FILE);
        write_json_new(&marker, self, || format!("invalid manifest at `{}`", marker.display()))?;
        sync_directory(&inspected.canonical_root)
    }

    fn decode(path: &Path, encoded: &str) -> StoreFormatResult<Self> {
        let malformed = || StoreFormatError::Invalid(format!("store manifest `{}` is invalid", path.display()));
        let manifest: Self = serde_json::from_str(encoded).map_err(|_| malformed())?;
        if manifest.version != STORE_MANIFEST_VERSION
            || validate_format_id(&manifest.format_id).is_err()
            || StoreEraId::parse(manifest.store_era_id.as_str()).is_err()
        {
            return Err(malformed());
        }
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

/// Exclusive OS-backed lease held on a lock file beside `root`, so the root
/// can be moved aside while the lease is held and a reopened root at the same
/// path still contends for the same lease.
#[derive(Debug)]
pub struct StoreLease {
    canonical_root: PathBuf,
    file: fs::File,
}

impl StoreLease {
    pub fn acquire(root: impl AsRef<Path>) -> StoreFormatResult<Self> {
        let canonical_root = canonicalize_lease_target(root.as_ref())?;
        let parent = canonical_parent(&canonical_root)?;
        let lock_path = parent.join(format!(
            ".mmdb-store-lease-{}.lock",
            root_digest(b"mmdb-store-lease-v1", &canonical_root)
        ));
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(StoreFormatError::Invalid(format!(
                    "invalid store lease file `{}`",
                    lock_path.display()
                )));
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| StoreFormatError::Io(lock_path.clone(), e))?;
        let meta = fs::symlink_metadata(&lock_path).map_err(|e| StoreFormatError::Io(lock_path.clone(), e))?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(StoreFormatError::Invalid(format!(
                "invalid store lease file `{}`",
                lock_path.display()
            )));
        }
        match file.try_lock() {
            Ok(()) => Ok(Self { canonical_root, file }),
            Err(fs::TryLockError::WouldBlock) => Err(StoreFormatError::Busy(canonical_root)),
            Err(fs::TryLockError::Error(e)) => Err(StoreFormatError::Io(lock_path, e)),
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

/// Inspect an existing directory without interpreting any legacy contents.
pub fn inspect_store_root(root: impl AsRef<Path>) -> StoreFormatResult<InspectedStoreRoot> {
    let root = root.as_ref();
    let meta = fs::symlink_metadata(root).map_err(|e| StoreFormatError::Io(root.to_path_buf(), e))?;
    if !meta.is_dir() {
        return Err(StoreFormatError::Invalid(format!("store root `{}` is not a directory", root.display())));
    }
    let canonical_root = fs::canonicalize(root).map_err(|e| StoreFormatError::Io(root.to_path_buf(), e))?;
    let (mut has_entries, mut has_marker) = (false, false);
    for entry in fs::read_dir(&canonical_root).map_err(|e| StoreFormatError::Io(canonical_root.clone(), e))? {
        let entry = entry.map_err(|e| StoreFormatError::Io(canonical_root.clone(), e))?;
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
        let meta = fs::symlink_metadata(&marker).map_err(|e| StoreFormatError::Io(marker.clone(), e))?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_STORE_MANIFEST_BYTES {
            return Err(StoreFormatError::Invalid(format!("store manifest `{}` is invalid", marker.display())));
        }
        let encoded = fs::read_to_string(&marker).map_err(|e| StoreFormatError::Io(marker.clone(), e))?;
        StoreRootState::Managed(StoreManifest::decode(&marker, &encoded)?)
    };
    Ok(InspectedStoreRoot { canonical_root, state })
}

/// Require a native marker whose format id exactly matches the caller.
pub fn require_managed_store(root: impl AsRef<Path>, expected_format_id: &str) -> StoreFormatResult<ManagedStoreRoot> {
    validate_format_id(expected_format_id)?;
    let inspected = inspect_store_root(root)?;
    let manifest = match inspected.state {
        StoreRootState::Managed(m) => m,
        StoreRootState::Empty | StoreRootState::UnrecognizedNonEmpty => {
            return Err(StoreFormatError::Invalid(format!(
                "store root `{}` has no managed marker",
                inspected.canonical_root.display()
            )));
        }
    };
    if manifest.format_id != expected_format_id {
        return Err(StoreFormatError::FormatMismatch {
            path: inspected.canonical_root,
            expected: expected_format_id.to_owned(),
            found: manifest.format_id,
        });
    }
    Ok(ManagedStoreRoot { canonical_root: inspected.canonical_root, manifest })
}

fn validate_format_id(format_id: &str) -> StoreFormatResult<()> {
    let valid = !format_id.is_empty()
        && format_id.len() <= 128
        && format_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        return Err(StoreFormatError::Invalid(format!("invalid store format id `{format_id}`")));
    }
    Ok(())
}

fn canonicalize_lease_target(path: &Path) -> StoreFormatResult<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| StoreFormatError::Io(path.to_path_buf(), e))?.join(path)
    };
    match fs::canonicalize(&absolute) {
        Ok(c) => Ok(c),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = absolute.parent().ok_or_else(|| StoreFormatError::Invalid("target has no parent".into()))?;
            let name = absolute.file_name().ok_or_else(|| StoreFormatError::Invalid("target has no name".into()))?;
            Ok(fs::canonicalize(parent).map_err(|e| StoreFormatError::Io(parent.to_path_buf(), e))?.join(name))
        }
        Err(e) => Err(StoreFormatError::Io(absolute, e)),
    }
}

fn update_path(hasher: &mut blake3::Hasher, path: &Path) {
    #[cfg(unix)]
    let bytes = path.as_os_str().as_bytes();
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().as_bytes();
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn root_digest(domain: &[u8], canonical_root: &Path) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    update_path(&mut hasher, canonical_root);
    hasher.finalize().to_hex().to_string()
}

fn canonical_parent(canonical_root: &Path) -> StoreFormatResult<&Path> {
    let parent = canonical_root
        .parent()
        .ok_or_else(|| StoreFormatError::Invalid(format!("root `{}` has no parent", canonical_root.display())))?;
    let canonical = fs::canonicalize(parent).map_err(|e| StoreFormatError::Io(parent.to_path_buf(), e))?;
    if canonical != parent {
        return Err(StoreFormatError::Invalid(format!("parent `{}` is not canonical", parent.display())));
    }
    Ok(parent)
}

fn write_json_new(path: &Path, value: &impl Serialize, encode_err: impl FnOnce() -> String) -> StoreFormatResult<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| StoreFormatError::Invalid(encode_err()))?;
    let mut file = OpenOptions::new().create_new(true).write(true).open(path)
        .map_err(|e| StoreFormatError::Io(path.to_path_buf(), e))?;
    file.write_all(&bytes).map_err(|e| StoreFormatError::Io(path.to_path_buf(), e))?;
    file.sync_all().map_err(|e| StoreFormatError::Io(path.to_path_buf(), e))
}

fn sync_directory(path: &Path) -> StoreFormatResult<()> {
    fs::File::open(path).map_err(|e| StoreFormatError::Io(path.to_path_buf(), e))?
        .sync_all().map_err(|e| StoreFormatError::Io(path.to_path_buf(), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_and_format_recognition() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(inspect_store_root(tmp.path()).unwrap().state(), StoreRootState::Empty));
        assert!(StoreFormatDescriptor::new("").is_err());
        assert!(StoreFormatDescriptor::new("bad space").is_err());
        assert!(StoreEraId::parse("8ZZZZZZZZZZZZZZZZZZZZZZZZZ").is_err());
        assert!(StoreEraId::parse("01arz3ndektsv4rrffq69g5fav").is_err());

        let era = StoreEraId::parse("01ARZ3NDEKTSV4RRFFQ69G5FAV").unwrap();
        let manifest = StoreManifest::new("memory-v1", era).unwrap();
        manifest.write_new(tmp.path()).unwrap();
        assert_eq!(inspect_store_root(tmp.path()).unwrap().state(), &StoreRootState::Managed(manifest.clone()));
        assert_eq!(require_managed_store(tmp.path(), "memory-v1").unwrap().manifest(), &manifest);
        assert!(matches!(require_managed_store(tmp.path(), "other-v1"), Err(StoreFormatError::FormatMismatch { .. })));

        let non_empty = tempfile::tempdir().unwrap();
        fs::write(non_empty.path().join("legacy.data"), b"x").unwrap();
        assert!(matches!(inspect_store_root(non_empty.path()).unwrap().state(), StoreRootState::UnrecognizedNonEmpty));
    }

    #[test]
    fn store_lease_excludes_handles_and_child_processes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("db");
        fs::create_dir(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();

        let lease = StoreLease::acquire(&root).unwrap();
        assert!(matches!(StoreLease::acquire(&canonical), Err(StoreFormatError::Busy(p)) if p == canonical));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store_format::tests::store_lease_child_probe", "--nocapture"])
            .env("MMDB_STORE_LEASE_CHILD_PROBE", &root)
            .status()
            .unwrap();
        assert!(status.success());
        drop(lease);
        StoreLease::acquire(&root).unwrap();
    }

    #[test]
    fn store_lease_child_probe() {
        let Some(root) = std::env::var_os("MMDB_STORE_LEASE_CHILD_PROBE") else { return };
        let canonical = fs::canonicalize(&root).unwrap();
        assert!(matches!(StoreLease::acquire(&root), Err(StoreFormatError::Busy(p)) if p == canonical));
    }
}
