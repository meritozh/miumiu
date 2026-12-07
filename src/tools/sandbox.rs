use crate::rooted_file;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use miumiu_contracts::workspace::SandboxLimits;

/// Workspace jail. All file-tool paths must canonicalize to a descendant of
/// `root`. Symlinks that escape the root are rejected.
pub struct Sandbox {
    root: PathBuf,
    directory: std::fs::File,
    limits: SandboxLimits,
}

impl Sandbox {
    pub fn new(root: PathBuf, limits: SandboxLimits) -> anyhow::Result<Arc<Self>> {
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
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
