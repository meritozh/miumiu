pub mod rooted_file;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Hard limits for filesystem-touching tools. Conservative defaults; raise via
/// config if needed. The point is to make a hostile LLM-driven prompt unable
/// to DOS the daemon by walking `/`, reading `/dev/zero`, or overwriting
/// `~/.zshrc`.
#[derive(Debug, Clone, Copy)]
pub struct SandboxLimits {
    pub max_read_bytes: u64,
    pub max_write_bytes: u64,
    pub max_walk_depth: usize,
    pub max_walk_total_bytes: u64,
    pub max_walk_files: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_read_bytes: 5 * 1024 * 1024, // 5 MiB
            max_write_bytes: 1024 * 1024,    // 1 MiB
            max_walk_depth: 16,
            max_walk_total_bytes: 32 * 1024 * 1024, // 32 MiB
            max_walk_files: 5_000,
        }
    }
}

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

    pub fn pin_target(&self, candidate: &str) -> anyhow::Result<rooted_file::PinnedTarget> {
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
    fn jail_accepts_relative_path_under_root() {
        let (_tmp, sb) = fixture();
        let p = sb.jail("a.txt").unwrap();
        assert!(p.starts_with(sb.root()));
        assert_eq!(p.file_name().unwrap(), "a.txt");
    }

    #[test]
    fn jail_accepts_existing_nested() {
        let (tmp, sb) = fixture();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        std::fs::write(tmp.path().join("sub/file.txt"), b"hi").unwrap();
        let p = sb.jail("sub/file.txt").unwrap();
        assert!(p.ends_with("sub/file.txt"));
    }

    #[test]
    fn jail_rejects_dotdot_escape() {
        let (tmp, sb) = fixture();
        // Make a sibling file that exists outside the root, then try to reach it.
        let outside = tmp.path().parent().unwrap().join("outside.txt");
        std::fs::write(&outside, b"hi").unwrap();
        let candidate = format!("../{}", outside.file_name().unwrap().to_string_lossy());
        let err = sb.jail(&candidate).unwrap_err();
        let msg = err.to_string();
        let _ = std::fs::remove_file(&outside);
        assert!(
            msg.contains("escapes"),
            "expected escape rejection, got: {msg}"
        );
    }

    #[test]
    fn jail_rejects_absolute_outside_root() {
        let (_tmp, sb) = fixture();
        let err = sb.jail("/etc/passwd").unwrap_err();
        assert!(
            err.to_string().contains("escapes") || err.to_string().contains("does not resolve")
        );
    }

    #[test]
    fn jail_rejects_symlink_escape() {
        let (tmp, sb) = fixture();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), b"shh").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(outside.path().join("secret"), &link).unwrap();
        let err = sb.jail("link").unwrap_err();
        assert!(err.to_string().contains("escapes"));
    }

    #[test]
    fn jail_rejects_empty() {
        let (_tmp, sb) = fixture();
        assert!(sb.jail("").is_err());
    }
}

pub const SANDBOX: nucleus_core::ServiceKey<Sandbox> =
    nucleus_core::ServiceKey::new("miumiu/sandbox");

use nucleus_core::{Context, Plugin};
pub struct SandboxPlugin;

#[async_trait::async_trait]
impl Plugin for SandboxPlugin {
    fn name(&self) -> &str {
        "miumiu.sandbox"
    }

    fn inject(&self) -> &[String] {
        {
            static KEYS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
            KEYS.get_or_init(|| vec![plugin_config::CONFIG.name().into()])
        }
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(plugin_config::CONFIG)?;
        let root = match config.workspace_root.as_deref() {
            Some(path) => std::path::PathBuf::from(path),
            None => std::env::current_dir().map_err(|error| {
                nucleus_core::Error::ApplyFailed(self.name().into(), error.to_string())
            })?,
        };
        let sandbox = Sandbox::new(root, SandboxLimits::default()).map_err(|error| {
            nucleus_core::Error::ApplyFailed(self.name().into(), error.to_string())
        })?;
        ctx.provide_key(SANDBOX, sandbox).await
    }
}
