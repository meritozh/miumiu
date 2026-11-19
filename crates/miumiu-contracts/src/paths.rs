//! Installation paths supplied by the validated host configuration.
use std::path::PathBuf;

/// The configured workspace may be absent. In that case the sandbox uses the current directory.
pub struct InstallationPaths {
    pub runtime_store_dir: PathBuf,
    pub workspace_root: Option<PathBuf>,
}
pub const INSTALLATION_PATHS: nucleus_core::ServiceKey<InstallationPaths> =
    nucleus_core::ServiceKey::new("miumiu/installation-paths");
