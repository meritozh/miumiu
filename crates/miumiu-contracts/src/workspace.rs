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
