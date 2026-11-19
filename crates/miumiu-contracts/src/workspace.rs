use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};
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

/// An approved target is bound to the same parent and file identity on every operation.
pub trait ApprovedTarget: Send + Sync {
    fn path(&self) -> &Path;
    fn prior_bytes(&self) -> Option<u64>;
    fn witness(&self) -> String;
    fn open_regular(&self) -> anyhow::Result<File>;
    fn replace(&self, bytes: &[u8]) -> anyhow::Result<()>;
}

/// File operations stay inside this instance's authorized workspace.
pub trait Workspace: Send + Sync {
    fn root(&self) -> &Path;
    fn limits(&self) -> SandboxLimits;
    fn jail(&self, candidate: &str) -> anyhow::Result<PathBuf>;
    fn open_regular(&self, resolved: &Path) -> anyhow::Result<File>;
    fn replace(&self, resolved: &Path, bytes: &[u8]) -> anyhow::Result<()>;
    fn pin_target(&self, candidate: &str) -> anyhow::Result<Arc<dyn ApprovedTarget>>;
}
pub const WORKSPACE: nucleus_core::ServiceKey<dyn Workspace> =
    nucleus_core::ServiceKey::new("miumiu/workspace-files");
