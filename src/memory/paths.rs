use std::path::Path;

#[derive(Debug, Clone)]
pub struct RuntimePaths {
    pub root: String,
    pub config: String,
    pub state_dir: String,
    pub store_dir: String,
    pub data_dir: String,
    pub plugins_data_dir: String,
    pub memory_dir: String,
    pub knowledge_dir: String,
    pub agents_dir: String,
    pub conversations_dir: String,
    pub profile_md: String,
    pub index_md: String,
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
        let root_path = Path::new(root);
        let state_dir = root_path.join("state");
        let data_dir = root_path.join("data");
        let memory_dir = data_dir.join("memory");
        let run_dir = root_path.join("run");
        let catalog_dir = root_path.join("catalog");

        Self {
            root: root.to_string(),
            config: root_path.join("config.json").to_string_lossy().to_string(),
            state_dir: state_dir.to_string_lossy().to_string(),
            store_dir: state_dir.join("mmdb").to_string_lossy().to_string(),
            data_dir: data_dir.to_string_lossy().to_string(),
            plugins_data_dir: data_dir.join("plugins").to_string_lossy().to_string(),
            memory_dir: memory_dir.to_string_lossy().to_string(),
            knowledge_dir: memory_dir.join("knowledge").to_string_lossy().to_string(),
            agents_dir: memory_dir.join("agents").to_string_lossy().to_string(),
            conversations_dir: memory_dir
                .join("conversations")
                .to_string_lossy()
                .to_string(),
            profile_md: memory_dir.join("profile.md").to_string_lossy().to_string(),
            index_md: memory_dir.join("index.md").to_string_lossy().to_string(),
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

    pub fn bootstrap_directories(&self) -> std::io::Result<()> {
        let dirs_to_create = [
            &self.state_dir,
            &self.knowledge_dir,
            &self.agents_dir,
            &self.conversations_dir,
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
        assert_eq!(paths.state_dir, "/tmp/miumiu/state");
        assert_eq!(paths.store_dir, "/tmp/miumiu/state/mmdb");
        assert_eq!(paths.data_dir, "/tmp/miumiu/data");
        assert_eq!(paths.plugins_data_dir, "/tmp/miumiu/data/plugins");
        assert_eq!(paths.memory_dir, "/tmp/miumiu/data/memory");
        assert_eq!(paths.knowledge_dir, "/tmp/miumiu/data/memory/knowledge");
        assert_eq!(paths.agents_dir, "/tmp/miumiu/data/memory/agents");
        assert_eq!(
            paths.conversations_dir,
            "/tmp/miumiu/data/memory/conversations"
        );
        assert_eq!(paths.profile_md, "/tmp/miumiu/data/memory/profile.md");
        assert_eq!(paths.index_md, "/tmp/miumiu/data/memory/index.md");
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
    fn bootstrap_creates_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();

        assert!(std::path::Path::new(&paths.state_dir).exists());
        assert!(std::path::Path::new(&paths.knowledge_dir).exists());
        assert!(std::path::Path::new(&paths.agents_dir).exists());
        assert!(std::path::Path::new(&paths.conversations_dir).exists());
        assert!(!std::path::Path::new(&paths.plugins_data_dir).exists());
        assert!(std::path::Path::new(&paths.run_dir).exists());
        assert!(std::path::Path::new(&paths.skills_dir).exists());
        assert!(std::path::Path::new(&paths.workflows_dir).exists());
        assert!(std::path::Path::new(&paths.hooks_dir).exists());
        assert!(std::path::Path::new(&paths.catalog_dir).exists());
    }
}
