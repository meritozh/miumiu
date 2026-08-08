use crate::llm::config::load_llm_config;
use crate::llm::types::{ProviderId, REQUIRED_TASK_TYPES};
use crate::mcp::client::McpStdioConfig;
use crate::memory::paths::RuntimePaths;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}")]
    Validation(String),
    #[error("invalid JSON in {path}: {reason}")]
    InvalidJson { path: String, reason: String },
    #[error("config llm: {0}")]
    LlmConfig(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub llm: crate::llm::types::LlmConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    /// Filesystem root that the LLM-driven file tools (`read`, `write`, `edit`,
    /// `glob`, `grep`) are allowed to touch. If unset, defaults to the process
    /// working directory at runtime startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    /// House policies controlling which tool ticket domains each agent type can
    /// request. Empty falls back to the built-in local-agent policy (main:
    /// read, write, query, carrier, shell; subagent: read, write, query).
    #[serde(default)]
    pub house: Vec<crate::house::types::HousePolicy>,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub workflows: WorkflowsConfig,
    #[serde(default)]
    pub standing_orders: Vec<serde_json::Value>,
    #[serde(default)]
    pub embeddings: EmbeddingsConfig,
    #[serde(default)]
    pub daemon: DaemonConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddingsConfig {
    /// Provider for the embedding model (e.g. "openrouter", "openai").
    /// If empty, embeddings-based memory search is disabled.
    #[serde(default)]
    pub provider: String,
    /// Model ID for embeddings (e.g. "text-embedding-3-small").
    #[serde(default)]
    pub model: String,
    /// Maximum number of memories to return from vector search.
    #[serde(default = "default_embeddings_top_k")]
    pub top_k: usize,
}

impl Default for EmbeddingsConfig {
    fn default() -> Self {
        Self {
            provider: String::new(),
            model: String::new(),
            top_k: default_embeddings_top_k(),
        }
    }
}

fn default_embeddings_top_k() -> usize {
    5
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DatabaseConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub servers: HashMap<String, McpStdioConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsConfig {
    #[serde(default)]
    pub roots: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginsConfig {
    /// Exact Agent Plugin directory locators. Relative locators are resolved
    /// against the directory containing config.json.
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowsConfig {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default = "default_workflow_tick_secs")]
    pub tick_interval_secs: u64,
}

impl Default for WorkflowsConfig {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            tick_interval_secs: default_workflow_tick_secs(),
        }
    }
}

fn default_workflow_tick_secs() -> u64 {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonConfig {
    /// Optional bearer token for HTTP authentication. When set, all daemon
    /// endpoints require `Authorization: Bearer <token>`. Leave empty to
    /// disable auth (only safe on single-user machines with no remote access).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    /// TCP port for the daemon HTTP server.
    #[serde(default = "default_daemon_port")]
    pub port: u16,
    /// Maximum number of concurrent chat sessions before eviction kicks in.
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
    /// How long (seconds) a session can be idle before it's evicted by the
    /// periodic cleanup. Sessions are marked active on each turn start.
    /// Defaults to 3600 (1 hour).
    #[serde(default = "default_session_idle_timeout_secs")]
    pub session_idle_timeout_secs: u64,
    /// How often (seconds) the daemon runs idle-session cleanup.
    /// Defaults to 300 (5 minutes).
    #[serde(default = "default_session_cleanup_interval_secs")]
    pub session_cleanup_interval_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            port: default_daemon_port(),
            max_sessions: default_max_sessions(),
            session_idle_timeout_secs: default_session_idle_timeout_secs(),
            session_cleanup_interval_secs: default_session_cleanup_interval_secs(),
        }
    }
}

fn default_daemon_port() -> u16 {
    3141
}

fn default_max_sessions() -> usize {
    50
}

fn default_session_idle_timeout_secs() -> u64 {
    3600
}

fn default_session_cleanup_interval_secs() -> u64 {
    300
}

pub fn default_house_policies() -> Vec<crate::house::types::HousePolicy> {
    vec![
        crate::house::types::HousePolicy {
            agent_type: "main".to_string(),
            allowed_domains: vec![
                "read".into(),
                "write".into(),
                "query".into(),
                "carrier".into(),
                "shell".into(),
            ],
            max_tickets_per_turn: None,
        },
        crate::house::types::HousePolicy {
            agent_type: "subagent".to_string(),
            allowed_domains: vec!["read".into(), "write".into(), "query".into()],
            max_tickets_per_turn: None,
        },
    ]
}

#[derive(Debug)]
pub enum LoadConfigResult {
    Ok(Box<AppConfig>),
    StubWritten { path: String },
}

/// The configuration needed by memory-only commands.
///
/// Loading this view deliberately does not validate LLM routes or initialize
/// agents, workflows, or MCP clients. That keeps inspection, forgetting, and
/// retention usable as storage operations while still honoring the configured
/// mmdb path and embedding client.
#[derive(Debug, Clone, Default)]
pub struct MemoryRuntimeConfig {
    pub database: DatabaseConfig,
    pub embeddings: EmbeddingsConfig,
}

pub fn load_memory_runtime_config(
    paths: &RuntimePaths,
) -> Result<MemoryRuntimeConfig, ConfigError> {
    let raw = match std::fs::read_to_string(&paths.config) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MemoryRuntimeConfig::default());
        }
        Err(error) => return Err(ConfigError::Io(error)),
    };
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: error.to_string(),
        })?;
    let database = parsed
        .get("database")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("database config: {error}"),
        })?
        .unwrap_or_default();
    let embeddings: EmbeddingsConfig = parsed
        .get("embeddings")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("embeddings config: {error}"),
        })?
        .unwrap_or_default();

    validate_embeddings(&embeddings)?;
    Ok(MemoryRuntimeConfig {
        database,
        embeddings,
    })
}

/// Read only the Agent Plugins portion of config.json. Inspection commands use
/// this narrow path so plugin validation does not require an LLM credential or
/// start plugin MCP processes.
pub fn load_plugins_config(paths: &RuntimePaths) -> Result<PluginsConfig, ConfigError> {
    let raw = match std::fs::read_to_string(&paths.config) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PluginsConfig::default());
        }
        Err(error) => return Err(ConfigError::Io(error)),
    };
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: error.to_string(),
        })?;
    parsed
        .get("plugins")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("plugins config: {error}"),
        })
        .map(Option::unwrap_or_default)
}

fn stub_config_json() -> serde_json::Value {
    serde_json::json!({
        "llm": {
            "providers": {
                "openrouter": { "apiKey": "" }
            },
            "routing": {
                "chat": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                },
                "memory_judge": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "memory_extract": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "general": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                }
            }
        },
        "database": {
            "path": null
        },
        "mcp": {
            "servers": {}
        },
        "skills": {
            "roots": []
        },
        "plugins": {
            "paths": []
        },
        "workflows": {
            "paths": [],
            "tickIntervalSecs": 60
        },
        "standingOrders": [],
        "embeddings": {
            "provider": "",
            "model": "",
            "topK": 5
        },
        "daemon": {
            "port": 3141,
            "maxSessions": 50,
            "sessionIdleTimeoutSecs": 3600,
            "sessionCleanupIntervalSecs": 300
        }
    })
}

fn env_key_name(provider: &str) -> String {
    format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"))
}

/// Recursively validate a route config: model must be non-empty, provider
/// must be non-empty, and fallback routes (if any) must also be valid.
fn validate_route(
    route: &crate::llm::types::RouteConfig,
    task_type: crate::llm::types::TaskType,
    config_path: &str,
) -> Result<(), ConfigError> {
    if route.provider.is_empty() {
        return Err(ConfigError::Validation(format!(
            "routing.{task_type:?}.provider must not be empty in {config_path}"
        )));
    }
    if route.model.is_empty() {
        return Err(ConfigError::Validation(format!(
            "routing.{task_type:?}.model must not be empty in {config_path}"
        )));
    }
    if let Some(ref fallback) = route.fallback {
        validate_route(fallback, task_type, config_path)?;
    }
    Ok(())
}

pub fn load_config(paths: &RuntimePaths) -> Result<LoadConfigResult, ConfigError> {
    let raw = match std::fs::read_to_string(&paths.config) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let json = serde_json::to_string_pretty(&stub_config_json())
                .expect("stub config is always valid JSON");
            std::fs::write(&paths.config, format!("{}\n", json))?;
            return Ok(LoadConfigResult::StubWritten {
                path: paths.config.clone(),
            });
        }
        Err(e) => return Err(ConfigError::Io(e)),
    };

    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: e.to_string(),
        })?;

    let llm = load_llm_config(&parsed).map_err(|e| ConfigError::LlmConfig(e.to_string()))?;
    let workspace_root = parsed
        .get("workspaceRoot")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let database: DatabaseConfig = parsed
        .get("database")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("database config: {e}"),
        })?
        .unwrap_or_default();

    let house: Vec<crate::house::types::HousePolicy> = parsed
        .get("house")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("house policies: {e}"),
        })?
        .unwrap_or_default();

    let mcp: McpConfig = parsed
        .get("mcp")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("mcp config: {e}"),
        })?
        .unwrap_or_default();

    let skills: SkillsConfig = parsed
        .get("skills")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("skills config: {e}"),
        })?
        .unwrap_or_default();

    let plugins: PluginsConfig = parsed
        .get("plugins")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("plugins config: {e}"),
        })?
        .unwrap_or_default();

    let workflows: WorkflowsConfig = parsed
        .get("workflows")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("workflows config: {e}"),
        })?
        .unwrap_or_default();

    let standing_orders: Vec<serde_json::Value> = parsed
        .get("standingOrders")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("standingOrders config: {e}"),
        })?
        .unwrap_or_default();

    let embeddings: EmbeddingsConfig = parsed
        .get("embeddings")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("embeddings config: {e}"),
        })?
        .unwrap_or_default();

    let daemon: DaemonConfig = parsed
        .get("daemon")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("daemon config: {e}"),
        })?
        .unwrap_or_default();

    // Validate numeric config bounds.
    validate_embeddings(&embeddings)?;
    if workflows.tick_interval_secs == 0 || workflows.tick_interval_secs > 86400 {
        return Err(ConfigError::Validation(format!(
            "workflows.tickIntervalSecs must be between 1 and 86400, got {}",
            workflows.tick_interval_secs
        )));
    }
    if daemon.port == 0 {
        return Err(ConfigError::Validation(
            "daemon.port must be a valid port (1-65535)".into(),
        ));
    }
    if daemon.max_sessions == 0 || daemon.max_sessions > 1000 {
        return Err(ConfigError::Validation(format!(
            "daemon.maxSessions must be between 1 and 1000, got {}",
            daemon.max_sessions
        )));
    }
    if let Some(ref token) = daemon.auth_token {
        if token.trim().is_empty() {
            return Err(ConfigError::Validation(
                "daemon.authToken must not be empty when set".into(),
            ));
        }
    }
    if daemon.session_idle_timeout_secs == 0 || daemon.session_idle_timeout_secs > 86400 * 7 {
        return Err(ConfigError::Validation(format!(
            "daemon.sessionIdleTimeoutSecs must be between 1 and 604800, got {}",
            daemon.session_idle_timeout_secs
        )));
    }
    if daemon.session_cleanup_interval_secs == 0 || daemon.session_cleanup_interval_secs > 3600 {
        return Err(ConfigError::Validation(format!(
            "daemon.sessionCleanupIntervalSecs must be between 1 and 3600, got {}",
            daemon.session_cleanup_interval_secs
        )));
    }

    // Validate workspace_root is safe (not "/").
    if let Some(ref root) = workspace_root {
        let canonical = std::fs::canonicalize(root).map_err(|e| {
            ConfigError::Validation(format!(
                "workspaceRoot '{}' cannot be canonicalized: {e}",
                root
            ))
        })?;
        if canonical == std::path::Path::new("/") {
            return Err(ConfigError::Validation(
                "workspaceRoot cannot be '/' — refusing to grant access to entire filesystem"
                    .into(),
            ));
        }
    }

    let codex_status = llm
        .routing
        .values()
        .any(|route| ProviderId::from_route_name(&route.provider) == Some(ProviderId::Codex))
        .then(crate::llm::codex::status);

    for task_type in REQUIRED_TASK_TYPES {
        let route = llm.routing.get(&task_type).ok_or_else(|| {
            ConfigError::Validation(format!(
                "missing routing for required task type '{task_type:?}'"
            ))
        })?;

        // Validate the route (model non-empty, fallback valid, etc.).
        validate_route(route, task_type, &paths.config)?;

        let provider = &route.provider;
        if ProviderId::from_route_name(provider) == Some(ProviderId::Codex) {
            let status = codex_status
                .as_ref()
                .expect("Codex status must be loaded for a Codex route");
            if !status.chatgpt_logged_in {
                return Err(ConfigError::Validation(format!(
                    "Codex is not logged in with ChatGPT (used by routing.{task_type:?}): {}; \
                     run `codex login` or `miumiu setup`",
                    status.detail
                )));
            }
            continue;
        }
        let api_key = llm
            .providers
            .get(provider)
            .and_then(|p| p.api_key.as_ref())
            .map(|s| s.expose())
            .unwrap_or("");

        if api_key.is_empty() {
            let env_key = env_key_name(provider);
            if std::env::var(&env_key).is_err() {
                return Err(ConfigError::Validation(format!(
                    "missing API key for provider '{}' (used by routing.{:?}), \
                     set llm.providers.{}.apiKey in {} or export {}",
                    provider, task_type, provider, paths.config, env_key
                )));
            }
        }
    }

    Ok(LoadConfigResult::Ok(Box::new(AppConfig {
        llm,
        database,
        workspace_root,
        house,
        mcp,
        skills,
        plugins,
        workflows,
        standing_orders,
        embeddings,
        daemon,
    })))
}

fn validate_embeddings(embeddings: &EmbeddingsConfig) -> Result<(), ConfigError> {
    if embeddings.top_k == 0 || embeddings.top_k > 100 {
        return Err(ConfigError::Validation(format!(
            "embeddings.topK must be between 1 and 100, got {}",
            embeddings.top_k
        )));
    }
    if !embeddings.provider.is_empty() && embeddings.model.is_empty() {
        return Err(ConfigError::Validation(
            "embeddings.model must be set when embeddings.provider is configured".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::paths::RuntimePaths;

    #[test]
    fn stub_config_json_is_valid() {
        let stub = stub_config_json();
        let config: crate::llm::types::LlmConfig =
            serde_json::from_value(stub["llm"].clone()).unwrap();
        assert_eq!(config.routing.len(), 4);
        assert!(config.providers.contains_key("openrouter"));
    }

    #[test]
    fn default_house_makes_builtin_agent_tools_usable() {
        let policies = default_house_policies();
        let main = policies
            .iter()
            .find(|policy| policy.agent_type == "main")
            .unwrap();
        assert!(main.allowed_domains.iter().any(|domain| domain == "shell"));

        let subagent = policies
            .iter()
            .find(|policy| policy.agent_type == "subagent")
            .unwrap();
        for domain in ["read", "write", "query"] {
            assert!(subagent
                .allowed_domains
                .iter()
                .any(|allowed| allowed == domain));
        }
    }

    #[test]
    fn env_key_name_transforms_provider() {
        assert_eq!(env_key_name("openrouter"), "OPENROUTER_API_KEY");
        assert_eq!(env_key_name("my-cool-provider"), "MY_COOL_PROVIDER_API_KEY");
    }

    #[test]
    fn load_config_reads_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let json = serde_json::json!({
            "llm": {
                "providers": { "testprov": { "apiKey": "sk-test" } },
                "routing": {
                    "chat": { "provider": "testprov", "model": "m1" },
                    "memory_judge": { "provider": "testprov", "model": "m2" },
                    "memory_extract": { "provider": "testprov", "model": "m3" },
                    "general": { "provider": "testprov", "model": "m4" }
                }
            }
        });
        std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();

        let result = load_config(&paths).unwrap();
        match result {
            LoadConfigResult::Ok(config) => {
                assert_eq!(config.llm.routing.len(), 4);
            }
            LoadConfigResult::StubWritten { .. } => panic!("expected Ok, got StubWritten"),
        }
    }

    #[test]
    fn load_config_writes_stub_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let result = load_config(&paths).unwrap();
        match result {
            LoadConfigResult::StubWritten { path } => {
                assert!(std::path::Path::new(&path).exists());
            }
            LoadConfigResult::Ok(_) => panic!("expected StubWritten, got Ok"),
        }
    }

    #[test]
    fn load_config_rejects_invalid_json() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        std::fs::write(&config_path, "not json!!!").unwrap();
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let err = load_config(&paths).unwrap_err();
        match err {
            ConfigError::InvalidJson { .. } => {}
            other => panic!("expected InvalidJson, got {:?}", other),
        }
    }

    #[test]
    fn load_config_rejects_missing_api_key() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        let json = serde_json::json!({
            "llm": {
                "providers": { "fakeprov": { "apiKey": "" } },
                "routing": {
                    "chat": { "provider": "fakeprov", "model": "m1" },
                    "memory_judge": { "provider": "fakeprov", "model": "m2" },
                    "memory_extract": { "provider": "fakeprov", "model": "m3" },
                    "general": { "provider": "fakeprov", "model": "m4" }
                }
            }
        });
        std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();

        let err = load_config(&paths).unwrap_err();
        match err {
            ConfigError::Validation(msg) => {
                assert!(msg.contains("fakeprov"));
            }
            other => panic!("expected Validation, got {:?}", other),
        }
    }

    #[test]
    fn memory_runtime_config_ignores_unrelated_llm_validation() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };
        let database_path = dir.path().join("custom-mmdb");
        let json = serde_json::json!({
            "llm": { "this": "is deliberately incomplete" },
            "database": { "path": database_path },
            "embeddings": {
                "provider": "openai",
                "model": "text-embedding-test",
                "topK": 7
            }
        });
        std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();

        let config = load_memory_runtime_config(&paths).unwrap();
        assert_eq!(config.database.path.as_deref(), database_path.to_str());
        assert_eq!(config.embeddings.provider, "openai");
        assert_eq!(config.embeddings.model, "text-embedding-test");
        assert_eq!(config.embeddings.top_k, 7);
    }

    #[test]
    fn memory_runtime_config_defaults_when_config_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());

        let config = load_memory_runtime_config(&paths).unwrap();

        assert!(config.database.path.is_none());
        assert!(config.embeddings.provider.is_empty());
        assert!(!std::path::Path::new(&paths.config).exists());
    }

    #[test]
    fn plugin_config_load_is_independent_of_llm_validation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        std::fs::write(
            &paths.config,
            serde_json::json!({
                "llm": { "deliberately": "invalid" },
                "plugins": { "paths": ["./plugins/demo"] }
            })
            .to_string(),
        )
        .unwrap();

        let config = load_plugins_config(&paths).unwrap();

        assert_eq!(config.paths, vec!["./plugins/demo"]);
    }
}
