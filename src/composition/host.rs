//! Configuration, workspace protection and MCP discovery shared at startup.
use crate::{
    mcp::{
        bridge::McpToolBridge,
        client::{McpClientManager, McpServerConfig},
    },
    skills::SkillLoadReport,
    tools::{
        registry::ToolRegistry,
        sandbox::{ProtectedPath, Protection, Sandbox, SandboxLimits},
    },
};
use miumiu_core::FeatureScopeId;
use plugin_config::{AppConfig, RuntimePaths};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub(super) fn config(paths: &RuntimePaths) -> anyhow::Result<Arc<AppConfig>> {
    let config = match plugin_config::load_config(paths)? {
        plugin_config::LoadConfigResult::Ok(config) => Arc::new(*config),
        plugin_config::LoadConfigResult::StubWritten { path } => {
            anyhow::bail!("config stub written at {path}; configure a provider and restart");
        }
    };
    for warning in &config.read_warnings {
        tracing::warn!("config.json: {warning}");
    }

    Ok(config)
}

pub(super) async fn sandbox(
    paths: &RuntimePaths,
    config: &AppConfig,
) -> anyhow::Result<Arc<Sandbox>> {
    // Without a configured workspace the tools get a dedicated directory in the data
    // root, never the daemon's working directory (which may be `/` or the home).
    let sandbox_root = match config.workspace_root.as_deref() {
        Some(path) => PathBuf::from(path),
        None => {
            let dir = PathBuf::from(&paths.default_workspace);
            std::fs::create_dir_all(&dir)?;
            dir
        }
    };
    let mut protected = protected_paths(paths, dirs::home_dir().as_deref());
    if let Some(binding) = &config.ontology {
        protected.push(ProtectedPath::new(&binding.token_file, Protection::DaemonOwned));
    }
    Sandbox::protecting(
        sandbox_root,
        SandboxLimits::default(),
        &protected,
        &exempt_paths(paths),
        process_policy(config).await,
    )
}

/// Probes `sandbox-exec` once. When it does not work nothing that runs confined
/// runs at all: no shell is registered, and skill scripts and
/// ACP agents refuse with "process confinement unavailable". Codex does not run
/// confined (its own sandbox is its own concern).
async fn process_policy(config: &AppConfig) -> crate::tools::confinement::ProcessPolicy {
    use crate::tools::confinement::{shell_environment, ProcessPolicy, SANDBOX_EXEC};
    let environment = shell_environment(std::env::vars_os(), &config.shell_env);
    let policy = ProcessPolicy::probe(PathBuf::from(SANDBOX_EXEC), environment).await;
    if !policy.confines() {
        tracing::warn!(
            launcher = SANDBOX_EXEC,
            "process confinement unavailable: no shell is offered, and skill scripts and ACP agents refuse to run"
        );
    }
    policy
}

/// Paths no file tool may read or write, wherever the workspace is: the daemon's
/// whole data root and common credential stores in the owner's `home`. A shell is
/// kept out of them too, except that it may read `~/.ssh` (SSH Git); an ACP agent
/// only out of the daemon's own, and Codex's process out of none. The data root is
/// protected as a whole, not by its known entries, so what nobody listed is denied
/// too: the config staged with its API keys before its rename, backups older
/// versions left, the desktop's log and data.
pub(super) fn protected_paths(paths: &RuntimePaths, home: Option<&Path>) -> Vec<ProtectedPath> {
    let mut protected = vec![ProtectedPath::new(&paths.root, Protection::DaemonOwned)];
    if let Some(home) = home {
        let credentials = [
            ".codex",
            ".aws",
            ".gnupg",
            ".config/gcloud",
            ".gemini",
            ".claude",
            ".claude.json",
            ".netrc",
        ];
        protected.extend(
            credentials.map(|name| ProtectedPath::new(home.join(name), Protection::Credential)),
        );
        protected.push(ProtectedPath::new(
            home.join(".ssh"),
            Protection::ShellReadable,
        ));
    }
    protected
}

/// The one directory of the data root that is not the daemon's: the default
/// workspace, which the tools work in when the config names none.
pub(super) fn exempt_paths(paths: &RuntimePaths) -> Vec<PathBuf> {
    vec![PathBuf::from(&paths.default_workspace)]
}

pub(super) fn skill_roots(paths: &RuntimePaths, config: &AppConfig) -> Vec<String> {
    if config.skills.roots.is_empty() {
        vec![paths.skills_dir.clone()]
    } else {
        config.skills.roots.clone()
    }
}

pub(super) fn report_diagnostics(report: &SkillLoadReport) {
    for diagnostic in &report.diagnostics {
        tracing::warn!(path = %diagnostic.path, "skill package diagnostic: {}", diagnostic.error);
    }
}

#[derive(Clone)]
pub(crate) struct McpRuntimeServices {
    pub manager: Arc<McpClientManager>,
    pub bridge: Arc<McpToolBridge>,
}

impl McpRuntimeServices {
    pub(super) async fn connect(config: &AppConfig) -> Self {
        let manager = Arc::new(McpClientManager::new());
        let connected = connect_mcp_batch(&manager, &config.mcp.servers).await;
        drop(connected);
        let bridge = Arc::new(McpToolBridge::new(manager.clone(), FeatureScopeId::GLOBAL));
        Self { manager, bridge }
    }

    pub(super) async fn reconnect(self, tools: Arc<ToolRegistry>) {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            let reconnected = self.manager.reconnect_failed().await;
            if let Err(error) = self.bridge.reconcile(&tools).await {
                tracing::warn!("failed to reconcile MCP tools: {error}");
            }
            if !reconnected.is_empty() {
                tracing::info!(servers = reconnected.len(), "MCP servers reconnected");
            }
        }
    }
}

pub(crate) async fn connect_mcp_batch(
    manager: &Arc<McpClientManager>,
    servers: &BTreeMap<String, McpServerConfig>,
) -> Vec<String> {
    let attempts = servers.iter().map(|(name, server)| {
        let manager = manager.clone();
        let name = name.clone();
        let server = server.clone();
        async move { (name.clone(), manager.connect(&name, &server).await) }
    });
    let mut connected = Vec::new();
    match tokio::time::timeout(Duration::from_secs(35), futures::future::join_all(attempts)).await {
        Ok(results) => {
            for (name, result) in results {
                match result {
                    Ok(()) => connected.push(name),
                    Err(error) => tracing::warn!(server = %name, "MCP connection failed: {error}"),
                }
            }
        }
        Err(_) => tracing::warn!(
            "MCP connection budget exhausted; pending servers will reconnect in the background"
        ),
    }
    connected
}

#[cfg(test)]
mod tests;
