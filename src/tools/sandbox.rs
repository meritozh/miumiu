use crate::rooted_file;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use miumiu_contracts::workspace::SandboxLimits;

/// Workspace jail. All file-tool paths must canonicalize to a descendant of
/// `root`. Symlinks that escape the root are rejected, and so is any path under a
/// protected directory (MiuMiu's data root and credential stores), even when it lies
/// inside the workspace.
pub struct Sandbox {
    root: PathBuf,
    directory: std::fs::File,
    limits: SandboxLimits,
    protected: Arc<[PathBuf]>,
}

impl std::fmt::Debug for Sandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sandbox").field("root", &self.root).field("protected", &self.protected).finish()
    }
}

impl Sandbox {
    pub fn new(root: PathBuf, limits: SandboxLimits) -> anyhow::Result<Arc<Self>> {
        Self::with_policy(root, limits, Arc::from(Vec::new()))
    }

    /// A sandbox that also refuses every path under `protected`, including paths that
    /// do not exist yet.
    pub fn protecting(root: PathBuf, limits: SandboxLimits, protected: &[PathBuf]) -> anyhow::Result<Arc<Self>> {
        let protected = protected.iter().map(|path| canonical_projection(path)).collect::<Vec<_>>();
        Self::with_policy(root, limits, Arc::from(protected))
    }

    /// The same policy (limits and protected paths) over another root.
    pub fn rebind(&self, root: PathBuf, limits: SandboxLimits) -> anyhow::Result<Arc<Self>> {
        Self::with_policy(root, limits, self.protected.clone())
    }

    fn with_policy(root: PathBuf, limits: SandboxLimits, protected: Arc<[PathBuf]>) -> anyhow::Result<Arc<Self>> {
        let canonical = root.canonicalize().map_err(|e| {
            anyhow::anyhow!(
                "workspace root {} cannot be canonicalized: {e}",
                root.display()
            )
        })?;
        Ok(Arc::new(Self {
            directory: std::fs::File::open(&canonical)?,
            root: canonical,
            limits,
            protected,
        }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn open_regular(&self, resolved: &Path) -> anyhow::Result<std::fs::File> {
        crate::rooted_file::open_regular(&self.directory, resolved.strip_prefix(&self.root)?)
    }
    pub fn replace(&self, resolved: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        crate::rooted_file::replace(&self.directory, resolved.strip_prefix(&self.root)?, bytes)
    }

    pub fn pin_target(&self, candidate: &str) -> anyhow::Result<crate::rooted_file::PinnedTarget> {
        let resolved = self.jail(candidate)?;
        rooted_file::PinnedTarget::capture(&self.directory, resolved.strip_prefix(&self.root)?)
    }

    pub fn limits(&self) -> SandboxLimits {
        self.limits
    }

    /// Resolve `candidate` to an absolute path that is guaranteed to live
    /// inside the workspace root. The path itself need not exist (for `write`),
    /// but its parent directory must exist and resolve under root.
    pub fn jail(&self, candidate: &str) -> anyhow::Result<PathBuf> {
        if candidate.is_empty() {
            anyhow::bail!("path is empty");
        }
        let raw = Path::new(candidate);
        let combined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };

        // If the candidate exists, canonicalize it directly; otherwise
        // canonicalize the parent and re-attach the file name.
        let resolved = match combined.canonicalize() {
            Ok(p) => p,
            Err(_) => {
                let parent = combined
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("path has no parent: {candidate}"))?;
                let file = combined
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("path has no file name: {candidate}"))?;
                let parent_canon = parent.canonicalize().map_err(|e| {
                    anyhow::anyhow!("parent of {} does not resolve: {e}", candidate)
                })?;
                parent_canon.join(file)
            }
        };

        if !resolved.starts_with(&self.root) {
            anyhow::bail!(
                "path {} escapes workspace root {}",
                resolved.display(),
                self.root.display()
            );
        }
        if self.protected.iter().any(|p| resolved.starts_with(p)) {
            anyhow::bail!("path {} is in a protected directory", resolved.display());
        }
        Ok(resolved)
    }
}

/// Where `path` resolves once created: its nearest existing ancestor canonicalized
/// (symlinks such as macOS `/var` -> `/private/var` followed) with the rest appended,
/// so it compares against the canonical paths `jail` produces.
fn canonical_projection(path: &Path) -> PathBuf {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(canonical) = existing.canonicalize() {
            return missing.iter().rev().fold(canonical, |acc, part| acc.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_directories_are_refused_inside_the_workspace_and_carry_over_on_rebind() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join(".miumiu");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("config.json"), b"{\"apiKey\":\"sk\"}").unwrap();
        let sb = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &[data.clone()]).unwrap();
        assert!(sb.jail("notes.txt").is_ok());
        assert!(sb.jail(".miumiu/config.json").unwrap_err().to_string().contains("protected"));
        assert!(sb.jail(".miumiu/new.txt").is_err());
        let rebound = sb.rebind(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap();
        assert!(rebound.jail(".miumiu/config.json").is_err());
        // A workspace inside a protected directory exposes nothing of it.
        let inside = sb.rebind(data, SandboxLimits::default()).unwrap();
        assert!(inside.jail("config.json").is_err());
    }

    #[test]
    fn a_protected_directory_created_after_the_sandbox_is_still_refused() {
        // tempdir sits under a symlink on macOS (/var -> /private/var), the case where a
        // missing protected path kept as given would never match the canonical jail path.
        let tmp = tempfile::tempdir().unwrap();
        let later = tmp.path().join("data/plugins");
        let sb = Sandbox::protecting(tmp.path().to_path_buf(), SandboxLimits::default(), &[later.clone()]).unwrap();
        std::fs::create_dir_all(&later).unwrap();
        std::fs::write(later.join("token"), b"secret").unwrap();
        assert!(sb.jail("data/plugins/token").unwrap_err().to_string().contains("protected"));
        assert!(sb.jail("data/other.txt").is_ok());
    }

    fn fixture() -> (tempfile::TempDir, Arc<Sandbox>) {
        let tmp = tempfile::tempdir().unwrap();
        let sb = Sandbox::new(tmp.path().to_path_buf(), SandboxLimits::default()).unwrap();
        (tmp, sb)
    }

    #[test]
    fn jail_allows_workspace_and_rejects_empty_traversal_or_symlink_escapes() {
        let (tmp, sb) = fixture();
        assert!(sb.jail("a.txt").unwrap().ends_with("a.txt"));
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        std::fs::write(tmp.path().join("sub/file.txt"), b"hi").unwrap();
        assert!(sb.jail("sub/file.txt").unwrap().ends_with("sub/file.txt"));

        assert!(sb.jail("").is_err());
        let outside_dir = tempfile::tempdir().unwrap();
        std::fs::write(outside_dir.path().join("secret"), b"shh").unwrap();
        std::os::unix::fs::symlink(outside_dir.path().join("secret"), tmp.path().join("link")).unwrap();
        assert!(sb.jail("link").unwrap_err().to_string().contains("escapes"));
        assert!(sb.jail("/etc/passwd").is_err());

        let outside = tmp.path().parent().unwrap().join("outside.txt");
        std::fs::write(&outside, b"hi").unwrap();
        let candidate = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        let err = sb.jail(&candidate).unwrap_err();
        let _ = std::fs::remove_file(&outside);
        assert!(err.to_string().contains("escapes"));
    }
}
