use std::path::Path;

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub root: String,
    pub config: String,
    pub state_dir: String,
    /// Durable operational state: conversations, runs, workflows, and queues.
    pub runtime_store_dir: String,
    /// Authoritative context, including original history and reusable records.
    pub memory_store_dir: String,
    pub data_dir: String,
    pub plugins_data_dir: String,
    pub agents_dir: String,
    pub run_dir: String,
    pub pid_file: String,
    pub daemon_log: String,
    pub skills_dir: String,
    pub workflows_dir: String,
    pub hooks_dir: String,
    pub catalog_dir: String,
    pub catalog: String,
}

impl RuntimePaths {
    pub fn resolve(root: &str) -> Self {
        let trimmed = root.trim_end_matches('/');
        let normalized = if trimmed.is_empty() && !root.is_empty() {
            "/"
        } else {
            trimmed
        };
        let root_path = Path::new(normalized);
        let state_dir = root_path.join("state-v2");
        let data_dir = root_path.join("data");
        let run_dir = root_path.join("run");
        let catalog_dir = root_path.join("catalog");

        Self {
            root: normalized.to_string(),
            config: root_path.join("config.json").to_string_lossy().to_string(),
            state_dir: state_dir.to_string_lossy().to_string(),
            runtime_store_dir: state_dir
                .join("runtime-context-v1")
                .to_string_lossy()
                .to_string(),
            memory_store_dir: state_dir.join("context-v1").to_string_lossy().to_string(),
            data_dir: data_dir.to_string_lossy().to_string(),
            plugins_data_dir: data_dir.join("plugins").to_string_lossy().to_string(),
            agents_dir: root_path.join("agents").to_string_lossy().to_string(),
            run_dir: run_dir.to_string_lossy().to_string(),
            pid_file: run_dir.join("miumiu.pid").to_string_lossy().to_string(),
            daemon_log: run_dir.join("daemon.log").to_string_lossy().to_string(),
            skills_dir: root_path.join("skills").to_string_lossy().to_string(),
            workflows_dir: root_path.join("workflows").to_string_lossy().to_string(),
            hooks_dir: root_path.join("hooks").to_string_lossy().to_string(),
            catalog_dir: catalog_dir.to_string_lossy().to_string(),
            catalog: catalog_dir
                .join("catalog.json")
                .to_string_lossy()
                .to_string(),
        }
    }

    pub fn default_root() -> String {
        dirs::home_dir()
            .map(|h| h.join(".miumiu").to_string_lossy().to_string())
            .unwrap_or_else(|| ".miumiu".to_string())
    }

    /// Per-install capability required by the local memory-operator HTTP API.
    pub fn memory_operator_capability(&self) -> std::path::PathBuf {
        Path::new(&self.state_dir).join("memory-operator.capability")
    }

    pub fn bootstrap_directories(&self) -> std::io::Result<()> {
        let dirs_to_create = [
            &self.state_dir,
            &self.agents_dir,
            &self.run_dir,
            &self.skills_dir,
            &self.workflows_dir,
            &self.hooks_dir,
            &self.catalog_dir,
        ];
        for dir in &dirs_to_create {
            std::fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_produces_correct_paths() {
        let paths = RuntimePaths::resolve("/tmp/miumiu");
        assert_eq!(paths.root, "/tmp/miumiu");
        assert_eq!(paths.config, "/tmp/miumiu/config.json");
        assert_eq!(paths.state_dir, "/tmp/miumiu/state-v2");
        assert_eq!(
            paths.runtime_store_dir,
            "/tmp/miumiu/state-v2/runtime-context-v1"
        );
        assert_eq!(paths.memory_store_dir, "/tmp/miumiu/state-v2/context-v1");
        assert_eq!(
            paths.memory_operator_capability(),
            Path::new("/tmp/miumiu/state-v2/memory-operator.capability")
        );
        assert_eq!(paths.data_dir, "/tmp/miumiu/data");
        assert_eq!(paths.plugins_data_dir, "/tmp/miumiu/data/plugins");
        assert_eq!(paths.agents_dir, "/tmp/miumiu/agents");
        assert_eq!(paths.run_dir, "/tmp/miumiu/run");
        assert_eq!(paths.pid_file, "/tmp/miumiu/run/miumiu.pid");
        assert_eq!(paths.daemon_log, "/tmp/miumiu/run/daemon.log");
        assert_eq!(paths.skills_dir, "/tmp/miumiu/skills");
        assert_eq!(paths.workflows_dir, "/tmp/miumiu/workflows");
        assert_eq!(paths.hooks_dir, "/tmp/miumiu/hooks");
        assert_eq!(paths.catalog_dir, "/tmp/miumiu/catalog");
        assert_eq!(paths.catalog, "/tmp/miumiu/catalog/catalog.json");
    }

    #[test]
    fn resolve_normalizes_trailing_slashes() {
        let paths = RuntimePaths::resolve("/tmp/miumiu/");
        assert_eq!(paths.root, "/tmp/miumiu");
        assert_eq!(paths.config, "/tmp/miumiu/config.json");

        let root_paths = RuntimePaths::resolve("/");
        assert_eq!(root_paths.root, "/");
        assert_eq!(root_paths.config, "/config.json");
    }

    #[test]
    fn bootstrap_creates_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();

        assert!(std::path::Path::new(&paths.state_dir).exists());
        assert!(!std::path::Path::new(&paths.runtime_store_dir).exists());
        assert!(!std::path::Path::new(&paths.memory_store_dir).exists());
        assert!(std::path::Path::new(&paths.agents_dir).exists());
        assert!(!tmp.path().join("data/memory").exists());
        assert!(!std::path::Path::new(&paths.plugins_data_dir).exists());
        assert!(std::path::Path::new(&paths.run_dir).exists());
        assert!(std::path::Path::new(&paths.skills_dir).exists());
        assert!(std::path::Path::new(&paths.workflows_dir).exists());
        assert!(std::path::Path::new(&paths.hooks_dir).exists());
        assert!(std::path::Path::new(&paths.catalog_dir).exists());
    }
}
