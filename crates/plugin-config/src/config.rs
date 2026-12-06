use crate::load_llm_config;
use crate::RuntimePaths;
use miumiu_contracts::llm::{ProviderId, REQUIRED_TASK_TYPES};
use miumiu_contracts::mcp::McpStdioConfig;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct DesktopConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appearance: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub harness_advisor: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_harnesses: Vec<String>,
    #[serde(default, rename = "shadowPlannerEnabled")]
    pub shadow_planner_enabled: bool,
    pub llm: miumiu_contracts::llm::LlmConfig,
    pub agents: AgentProfilesConfig,
    /// Filesystem root that the LLM-driven file tools (`read`, `write`, `edit`,
    /// `glob`, `grep`) are allowed to touch. If unset, defaults to the process
    /// working directory at runtime startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    #[serde(default)]
    pub desktop: DesktopConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub plugins: PluginsConfig,
    #[serde(default)]
    pub workflows: WorkflowsConfig,
    #[serde(default)]
    pub work: WorkConfig,
    #[serde(default)]
    pub standing_orders: Vec<serde_json::Value>,
    #[serde(default)]
    pub daemon: DaemonConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct WorkConfig {
    pub max_active_work: usize,
}
impl Default for WorkConfig {
    fn default() -> Self {
        Self { max_active_work: 1 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfilesConfig {
    pub default_profile: String,
    pub profiles: BTreeMap<String, miumiu_core::profiles::FeatureProfile>,
    #[serde(default, skip_serializing_if = "AgentRunBudgetConfig::is_unlimited")]
    pub run_budget: AgentRunBudgetConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct AgentRunBudgetConfig {
    pub max_model_iterations: Option<NonZeroUsize>,
    pub max_total_tokens: Option<NonZeroU64>,
    pub max_duration_secs: Option<NonZeroU64>,
}

impl AgentRunBudgetConfig {
    fn is_unlimited(&self) -> bool {
        self.max_model_iterations.is_none()
            && self.max_total_tokens.is_none()
            && self.max_duration_secs.is_none()
    }

    pub fn to_runtime(&self) -> miumiu_contracts::llm::AgentRunBudget {
        miumiu_contracts::llm::AgentRunBudget {
            max_model_iterations: self.max_model_iterations,
            max_total_tokens: self.max_total_tokens,
            max_duration: self
                .max_duration_secs
                .map(|seconds| Duration::from_secs(seconds.get())),
        }
    }
}

impl AgentProfilesConfig {
    /// Existing pre-profile configurations retain their original bundle grants.
    /// Only a newly created configuration receives the current template.
    pub fn for_legacy_config(
        bundle_profile: &miumiu_core::profiles::FeatureProfile,
    ) -> Result<Self, ConfigError> {
        miumiu_core::profiles::legacy_profile(&bundle_profile.id)
            .map(Self::from_profile)
            .ok_or_else(|| {
                ConfigError::Validation(format!(
                    "existing configuration requires an explicit agents section for profile `{}`",
                    bundle_profile.id
                ))
            })
    }

    pub fn from_profile(profile: miumiu_core::profiles::FeatureProfile) -> Self {
        Self {
            default_profile: profile.id.clone(),
            profiles: BTreeMap::from([(profile.id.clone(), profile)]),
            run_budget: AgentRunBudgetConfig::default(),
        }
    }

    pub fn default_snapshot(&self) -> Result<miumiu_core::profiles::FeatureSnapshot, ConfigError> {
        let profile = self.profiles.get(&self.default_profile).ok_or_else(|| {
            ConfigError::Validation(format!(
                "agents.defaultProfile references unknown profile `{}`",
                self.default_profile
            ))
        })?;
        if profile.id != self.default_profile {
            return Err(ConfigError::Validation(format!(
                "agent profile map key `{}` must match profile id `{}`",
                self.default_profile, profile.id
            )));
        }
        profile
            .snapshot()
            .map_err(|error| ConfigError::Validation(error.to_string()))
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        self.default_snapshot()?;
        for (id, profile) in &self.profiles {
            if id != &profile.id {
                return Err(ConfigError::Validation(format!(
                    "agent profile map key `{id}` must match profile id `{}`",
                    profile.id
                )));
            }
            profile
                .snapshot()
                .map_err(|error| ConfigError::Validation(error.to_string()))?;
        }
        Ok(())
    }
}

impl Default for AgentProfilesConfig {
    fn default() -> Self {
        Self::from_profile(crate::compiled_default_profile())
    }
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

#[derive(Debug)]
pub enum LoadConfigResult {
    Ok(Box<AppConfig>),
    StubWritten { path: String },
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

/// Read only daemon connection settings for local CLI forwarding. This path
/// does not validate LLM credentials or mutate a missing configuration file.
fn work_config(parsed: &serde_json::Value) -> Result<WorkConfig, ConfigError> {
    let work: WorkConfig = parsed
        .get("work")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::Validation(format!("work configuration: {e}")))?
        .unwrap_or_default();
    if !(1..=4).contains(&work.max_active_work) {
        return Err(ConfigError::Validation(
            "work.maxActiveWork must be an integer between 1 and 4".into(),
        ));
    }
    Ok(work)
}

pub fn load_daemon_config(paths: &RuntimePaths) -> Result<DaemonConfig, ConfigError> {
    let raw = match std::fs::read_to_string(&paths.config) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DaemonConfig::default());
        }
        Err(error) => return Err(ConfigError::Io(error)),
    };
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: error.to_string(),
        })?;
    work_config(&parsed)?;
    let config: DaemonConfig = parsed
        .get("daemon")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("daemon config: {error}"),
        })?
        .unwrap_or_default();
    if config.port == 0 {
        return Err(ConfigError::Validation(
            "daemon.port must be a valid port (1-65535)".into(),
        ));
    }
    if config
        .auth_token
        .as_ref()
        .is_some_and(|token| token.trim().is_empty())
    {
        return Err(ConfigError::Validation(
            "daemon.authToken must not be empty when set".into(),
        ));
    }
    Ok(config)
}

fn stub_config_json(default_profile: &miumiu_core::profiles::FeatureProfile) -> serde_json::Value {
    let agents = AgentProfilesConfig::from_profile(default_profile.clone());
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
                "memory_dream": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "memory_lawyer": {
                    "provider": "openrouter",
                    "model": "meta-llama/llama-3.1-8b-instruct:free"
                },
                "general": {
                    "provider": "openrouter",
                    "model": "nvidia/nemotron-3-super-120b-a12b:free"
                }
            },
            "memoryInference": {
                "trustedProviders": []
            }
        },
        "agents": agents,
        "mcp": {
            "servers": {}
        },
        "skills": {
            "roots": []
        },
        "plugins": {
            "paths": []
        },
        "work":{"maxActiveWork":1},
        "workflows": {
            "paths": [],
            "tickIntervalSecs": 60
        },
        "standingOrders": [],
        "daemon": {
            "port": 3141,
            "maxSessions": 50,
            "sessionIdleTimeoutSecs": 3600,
            "sessionCleanupIntervalSecs": 300
        }
    })
}

fn env_key_name(provider: &str) -> String {
    if let Some(name) = miumiu_contracts::llm::ProviderId::from_route_name(provider)
        .and_then(|id| id.api_key_env_var())
    {
        return name.to_owned();
    }
    format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"))
}

/// Recursively validate a route config: model must be non-empty, provider
/// must be non-empty, and fallback routes (if any) must also be valid.
fn validate_route(
    route: &miumiu_contracts::llm::RouteConfig,
    task_type: miumiu_contracts::llm::TaskType,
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
    load_config_impl(paths, &crate::compiled_default_profile(), false)
}

pub fn load_config_for_profile(
    paths: &RuntimePaths,
    default_profile: &miumiu_core::profiles::FeatureProfile,
) -> Result<LoadConfigResult, ConfigError> {
    load_config_impl(paths, default_profile, true)
}

fn load_config_impl(
    paths: &RuntimePaths,
    default_profile: &miumiu_core::profiles::FeatureProfile,
    require_agents: bool,
) -> Result<LoadConfigResult, ConfigError> {
    let raw = match std::fs::read_to_string(&paths.config) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let json = serde_json::to_string_pretty(&stub_config_json(default_profile))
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
    let agents_value = parsed.get("agents").cloned();
    if require_agents && agents_value.is_none() {
        return Err(ConfigError::Validation(
            "config v2 requires an `agents` section; regenerate config.json for the selected bundle"
                .to_string(),
        ));
    }
    let agents: AgentProfilesConfig = match agents_value
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("agents config: {error}"),
        })? {
        Some(agents) => agents,
        None => AgentProfilesConfig::for_legacy_config(default_profile)?,
    };
    agents.validate()?;
    let workspace_root = parsed
        .get("workspaceRoot")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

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

    let work = work_config(&parsed)?;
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
        validate_workspace_root(root)?;
    }

    let codex_status = llm
        .routing
        .values()
        .any(|route| ProviderId::from_route_name(&route.provider) == Some(ProviderId::Codex))
        .then(crate::codex::status);

    llm.validate_endpoints().map_err(ConfigError::Validation)?;
    if !llm.routing.is_empty() {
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
                .get(
                    ProviderId::from_route_name(provider)
                        .map(|p| p.as_route_name())
                        .unwrap_or(provider),
                )
                .and_then(|p| p.api_key.as_ref())
                .map(|s| s.expose())
                .unwrap_or("");

            if api_key.is_empty() {
                let env_key = env_key_name(provider);
                let id = ProviderId::from_route_name(provider);
                let authenticated = std::iter::once(env_key.as_str())
                    .chain(
                        id.into_iter()
                            .flat_map(|p| p.api_key_env_var_aliases().iter().copied()),
                    )
                    .any(|name| std::env::var(name).is_ok_and(|v| !v.is_empty()));
                if !authenticated {
                    return Err(ConfigError::Validation(format!(
                        "missing API key for provider '{}' (used by routing.{:?}), \
                         set llm.providers.{}.apiKey in {} or export {}",
                        provider, task_type, provider, paths.config, env_key
                    )));
                }
            }
        }
    }

    let shadow_planner_enabled = parsed
        .get("shadowPlannerEnabled")
        .map(|v| {
            v.as_bool().ok_or_else(|| {
                ConfigError::Validation("shadowPlannerEnabled must be a boolean".to_owned())
            })
        })
        .transpose()?
        .unwrap_or(false);

    let disabled_harnesses: Vec<String> = parsed
        .get("disabledHarnesses")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::Validation(format!("disabledHarnesses: {e}")))?
        .unwrap_or_default();
    let desktop: DesktopConfig = parsed
        .get("desktop")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: format!("desktop config: {e}"),
        })?
        .unwrap_or_default();
    if let Some(ref mode) = desktop.appearance {
        if !matches!(mode.as_str(), "system" | "light" | "dark") {
            return Err(ConfigError::Validation(format!(
                "desktop.appearance must be 'system', 'light', or 'dark', got '{mode}'"
            )));
        }
    }
    Ok(LoadConfigResult::Ok(Box::new(AppConfig {
        harness_advisor: parsed
            .get("harnessAdvisor")
            .map(|v| {
                v.as_bool()
                    .ok_or_else(|| ConfigError::Validation("harnessAdvisor must be boolean".into()))
            })
            .transpose()?
            .unwrap_or(false),
        disabled_harnesses,
        shadow_planner_enabled,
        llm,
        agents,
        workspace_root,
        desktop,
        mcp,
        skills,
        plugins,
        workflows,
        work,
        standing_orders,
        daemon,
    })))
}

pub fn validate_workspace_root(root: &str) -> Result<std::path::PathBuf, ConfigError> {
    let trimmed = root.trim();
    if trimmed.is_empty() {
        return Err(ConfigError::Validation(
            "workspaceRoot must not be empty".into(),
        ));
    }
    let canonical = std::fs::canonicalize(trimmed).map_err(|e| {
        ConfigError::Validation(format!(
            "workspaceRoot '{}' cannot be canonicalized: {e}",
            root
        ))
    })?;
    if canonical.parent().is_none() || canonical == std::path::Path::new("/") {
        return Err(ConfigError::Validation(
            "workspaceRoot cannot be '/' — refusing to grant access to entire filesystem"
                .into(),
        ));
    }
    if !canonical.is_dir() {
        return Err(ConfigError::Validation(format!(
            "workspaceRoot '{}' must be a directory",
            root
        )));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RuntimePaths;

    #[test]
    fn stub_config_json_is_valid() {
        let stub = stub_config_json(&crate::compiled_default_profile());
        let config: miumiu_contracts::llm::LlmConfig =
            serde_json::from_value(stub["llm"].clone()).unwrap();
        assert_eq!(config.routing.len(), 4);
        assert!(config.providers.contains_key("openrouter"));
        assert!(config.memory_inference.trusted_providers.is_empty());
    }

    #[test]
    fn env_key_name_transforms_provider() {
        assert_eq!(env_key_name("openrouter"), "OPENROUTER_API_KEY");
        assert_eq!(env_key_name("my-cool-provider"), "MY_COOL_PROVIDER_API_KEY");
    }

    #[test]
    fn agent_run_budget_defaults_to_unlimited_and_accepts_explicit_ceilings() {
        let default = AgentProfilesConfig::default();
        assert!(default.run_budget.max_model_iterations.is_none());
        assert!(default.run_budget.max_total_tokens.is_none());
        assert!(default.run_budget.max_duration_secs.is_none());

        let value = serde_json::json!({
            "defaultProfile": "minimal",
            "profiles": {
                "minimal": miumiu_core::profiles::minimal_profile()
            },
            "runBudget": {
                "maxModelIterations": 200,
                "maxTotalTokens": 500000,
                "maxDurationSecs": 7200
            }
        });
        let configured: AgentProfilesConfig = serde_json::from_value(value).unwrap();
        let runtime = configured.run_budget.to_runtime();
        assert_eq!(
            runtime.max_model_iterations.map(|value| value.get()),
            Some(200)
        );
        assert_eq!(
            runtime.max_total_tokens.map(|value| value.get()),
            Some(500_000)
        );
        assert_eq!(
            runtime.max_duration.map(|value| value.as_secs()),
            Some(7_200)
        );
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
                    "memory_dream": { "provider": "testprov", "model": "m2" },
                    "memory_lawyer": { "provider": "testprov", "model": "m3" },
                    "general": { "provider": "testprov", "model": "m4" }
                }
            }
        });
        std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();

        let result = load_config(&paths).unwrap();
        match result {
            LoadConfigResult::Ok(config) => {
                assert_eq!(config.llm.routing.len(), 4);
                let snapshot = config.agents.default_snapshot().unwrap();
                assert!(!snapshot.contains_feature_id(miumiu_core::profiles::ORCHESTRATION_WORK));
                assert_eq!(
                    config.agents.profiles[&config.agents.default_profile].revision,
                    1
                );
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
                let saved: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
                let agents: AgentProfilesConfig =
                    serde_json::from_value(saved["agents"].clone()).unwrap();
                assert_eq!(
                    agents.default_snapshot().unwrap(),
                    crate::compiled_default_profile().snapshot().unwrap()
                );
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
                    "memory_dream": { "provider": "fakeprov", "model": "m2" },
                    "memory_lawyer": { "provider": "fakeprov", "model": "m3" },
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

    #[test]
    fn validate_workspace_root_checks_path_safety() {
        assert!(validate_workspace_root("").is_err());
        assert!(validate_workspace_root("/").is_err());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hi").unwrap();
        assert!(validate_workspace_root(file.to_str().unwrap()).is_err());
        assert!(validate_workspace_root(dir.path().to_str().unwrap()).is_ok());
    }

    #[test]
    fn load_config_validates_desktop_appearance() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };

        for valid in ["system", "light", "dark"] {
            let json = serde_json::json!({
                "llm": {
                    "providers": { "testprov": { "apiKey": "sk-test" } },
                    "routing": {
                        "chat": { "provider": "testprov", "model": "m1" },
                        "memory_dream": { "provider": "testprov", "model": "m2" },
                        "memory_lawyer": { "provider": "testprov", "model": "m3" },
                        "general": { "provider": "testprov", "model": "m4" }
                    }
                },
                "desktop": { "appearance": valid }
            });
            std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();
            let result = load_config(&paths).unwrap();
            match result {
                LoadConfigResult::Ok(cfg) => {
                    assert_eq!(cfg.desktop.appearance.as_deref(), Some(valid));
                }
                LoadConfigResult::StubWritten { .. } => panic!("expected Ok"),
            }
        }

        let invalid = serde_json::json!({
            "llm": {
                "providers": { "testprov": { "apiKey": "sk-test" } },
                "routing": {
                    "chat": { "provider": "testprov", "model": "m1" },
                    "memory_dream": { "provider": "testprov", "model": "m2" },
                    "memory_lawyer": { "provider": "testprov", "model": "m3" },
                    "general": { "provider": "testprov", "model": "m4" }
                }
            },
            "desktop": { "appearance": "sepia" }
        });
        std::fs::write(&config_path, serde_json::to_string(&invalid).unwrap()).unwrap();
        let err = load_config(&paths).unwrap_err();
        assert!(matches!(err, ConfigError::Validation(msg) if msg.contains("desktop.appearance")));
    }

    #[test]
    fn load_config_allows_unconfigured_empty_routing() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.json");
        let paths = RuntimePaths {
            config: config_path.to_string_lossy().to_string(),
            ..RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
        };
        let json = serde_json::json!({
            "agents": AgentProfilesConfig::default(),
            "llm": {
                "providers": {},
                "routing": {}
            }
        });
        std::fs::write(&config_path, serde_json::to_string(&json).unwrap()).unwrap();

        let result = load_config_for_profile(&paths, &crate::compiled_default_profile()).unwrap();
        match result {
            LoadConfigResult::Ok(cfg) => {
                assert!(cfg.llm.routing.is_empty());
            }
            LoadConfigResult::StubWritten { .. } => panic!("expected Ok"),
        }
    }
}
