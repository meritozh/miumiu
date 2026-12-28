use std::path::Path;

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub root: String,
    pub config: String,
    pub state_dir: String,
    /// Single kernel store for sessions, memory and settings.
    pub store_dir: String,
    /// Durable operational state: conversations, runs, and queues.
    pub runtime_store_dir: String,
    /// Authoritative context, including original history and reusable records.
    pub memory_store_dir: String,
    pub data_dir: String,
    pub agents_dir: String,
    pub run_dir: String,
    pub pid_file: String,
    pub daemon_log: String,
    pub skills_dir: String,
    pub catalog_dir: String,
    pub catalog: String,
    /// The tools' workspace when the config names none.
    pub default_workspace: String,
    /// State directories set aside by a reset, kept until the user deletes them.
    pub retired_dir: String,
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
        let s = |p: &Path| p.to_string_lossy().into_owned();

        Self {
            root: normalized.to_string(),
            config: s(&root_path.join("config.json")),
            state_dir: s(&state_dir),
            store_dir: s(&state_dir.join("mmdb-v8")),
            runtime_store_dir: s(&state_dir.join("runtime-context-v1")),
            memory_store_dir: s(&state_dir.join("content-v2")),
            data_dir: s(&data_dir),
            agents_dir: s(&root_path.join("agents")),
            run_dir: s(&run_dir),
            pid_file: s(&run_dir.join("miumiu.pid")),
            daemon_log: s(&run_dir.join("daemon.log")),
            skills_dir: s(&root_path.join("skills")),
            catalog_dir: s(&catalog_dir),
            catalog: s(&catalog_dir.join("catalog.json")),
            default_workspace: s(&root_path.join("workspace")),
            retired_dir: s(&root_path.join("retired")),
        }
    }

    pub fn default_root() -> String {
        dirs::home_dir()
            .map(|h| h.join(".miumiu").to_string_lossy().to_string())
            .unwrap_or_else(|| ".miumiu".to_string())
    }

    /// Per-install capability required by the local memory-operator HTTP API.
    pub fn memory_operator_capability(&self) -> std::path::PathBuf {
        Path::new(&self.state_dir).join("memory-operator-v8.capability")
    }

    pub fn bootstrap_directories(&self) -> std::io::Result<()> {
        let dirs_to_create = [
            &self.state_dir,
            &self.agents_dir,
            &self.run_dir,
            &self.skills_dir,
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
        assert_eq!(
            [
                paths.root.as_str(), paths.config.as_str(), paths.state_dir.as_str(), paths.store_dir.as_str(),
                paths.runtime_store_dir.as_str(), paths.memory_store_dir.as_str(),
                paths.data_dir.as_str(),
                paths.agents_dir.as_str(), paths.run_dir.as_str(),
                paths.pid_file.as_str(), paths.daemon_log.as_str(),
                paths.skills_dir.as_str(),
                paths.catalog_dir.as_str(), paths.catalog.as_str(),
            ],
            [
                "/tmp/miumiu", "/tmp/miumiu/config.json", "/tmp/miumiu/state-v2", "/tmp/miumiu/state-v2/mmdb-v8",
                "/tmp/miumiu/state-v2/runtime-context-v1", "/tmp/miumiu/state-v2/content-v2",
                "/tmp/miumiu/data",
                "/tmp/miumiu/agents", "/tmp/miumiu/run",
                "/tmp/miumiu/run/miumiu.pid", "/tmp/miumiu/run/daemon.log",
                "/tmp/miumiu/skills",
                "/tmp/miumiu/catalog", "/tmp/miumiu/catalog/catalog.json",
            ]
        );
        assert_eq!(
            paths.memory_operator_capability(),
            Path::new("/tmp/miumiu/state-v2/memory-operator-v8.capability")
        );
        assert_eq!((paths.default_workspace.as_str(), paths.retired_dir.as_str()), ("/tmp/miumiu/workspace", "/tmp/miumiu/retired"));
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
        assert!(!std::path::Path::new(&paths.store_dir).exists());
        assert!(!std::path::Path::new(&paths.runtime_store_dir).exists());
        assert!(!std::path::Path::new(&paths.memory_store_dir).exists());
        assert!(std::path::Path::new(&paths.agents_dir).exists());
        assert!(!tmp.path().join("data/memory").exists());
        assert!(std::path::Path::new(&paths.run_dir).exists());
        assert!(std::path::Path::new(&paths.skills_dir).exists());
        assert!(std::path::Path::new(&paths.catalog_dir).exists());
    }
}
