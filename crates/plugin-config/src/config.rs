use crate::load_llm_config;
use crate::RuntimePaths;
use miumiu_core::llm::{LlmConfig, LlmProviderConfig, ProviderId, RouteConfig, TaskType};
use miumiu_core::mcp::McpServerConfig;
use miumiu_core::permission::RuntimeMode;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::num::{NonZeroU64, NonZeroUsize};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("{0}")]
    Validation(String),
    #[error("unknown feature `{feature}` in profile `{profile}`")]
    UnknownFeature { profile: String, feature: miumiu_core::FeatureId },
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<DesktopLanguage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keymap: Option<DesktopKeymap>,
}

/// Preserve authored bindings verbatim. Only NSH interprets keys and contexts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<serde_json::Value>")]
pub struct DesktopKeymap(Vec<serde_json::Value>);

impl TryFrom<Vec<serde_json::Value>> for DesktopKeymap {
    type Error = &'static str;

    fn try_from(sections: Vec<serde_json::Value>) -> Result<Self, Self::Error> {
        use serde_json::Value;
        if sections.len() > 64 || serde_json::to_vec(&sections).unwrap().len() > 64 * 1024 {
            return Err("desktop.keymap exceeds 64 sections or 64 KiB");
        }
        for section in &sections {
            let Some(bindings) = section.get("bindings").and_then(Value::as_object) else {
                return Err("desktop.keymap requires a bindings object per section");
            };
            if section.get("context").is_some_and(|v| !v.is_string())
                || section.as_object().unwrap().keys().any(|k| k != "bindings" && k != "context")
                || !bindings.values().all(|v| {
                    v.is_null() || v.is_string()
                        || v.as_array().is_some_and(|a| a.len() == 2 && a[0].is_string())
                })
            {
                return Err("invalid desktop.keymap section");
            }
        }
        Ok(Self(sections))
    }
}

/// The language the desktop shows: the system's, or one the owner chose.
/// Written as `"system"`, `"zh"` or `"en"` (`desktop.language`); `zh` and
/// `en` are the desktop's locale tags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum DesktopLanguage {
    #[default]
    System,
    Zh,
    En,
}

impl DesktopLanguage {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "system" => Some(Self::System),
            "zh" => Some(Self::Zh),
            "en" => Some(Self::En),
            _ => None,
        }
    }
}

impl TryFrom<String> for DesktopLanguage {
    type Error = String;

    fn try_from(name: String) -> Result<Self, String> {
        Self::parse(&name).ok_or_else(|| format!("language must be 'system', 'zh', or 'en', got '{name}'"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub harness_advisor: bool,
    /// The widest runtime mode any harness attempt runs at. A turn that asks
    /// for a wider one is refused; one that asks for none is lowered to it.
    #[serde(default = "widest_runtime_mode", skip_serializing_if = "is_widest_runtime_mode")]
    pub max_runtime_mode: RuntimeMode,
    /// Environment variables a shell inherits from the daemon besides the
    /// fixed allowlist; each is a variable name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shell_env: Vec<String>,
    /// Agents run over the Agent Client Protocol, by the id of the harness
    /// driver each registers; removing the entry turns the agent off.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harnesses: BTreeMap<String, HarnessEntry>,
    #[serde(default, rename = "shadowPlannerEnabled")]
    pub shadow_planner_enabled: bool,
    pub llm: miumiu_core::llm::LlmConfig,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ontology: Option<OntologyConfig>,
    #[serde(default)]
    pub skills: SkillsConfig,
    #[serde(default)]
    pub memory: MemoryConfig,
    #[serde(default)]
    pub standing_orders: Vec<serde_json::Value>,
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// Renamed or retired settings for the composition root to log.
    /// Warnings are never written back to the config.
    #[serde(skip)]
    pub read_warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OntologyConfig {
    #[serde(deserialize_with = "ontology_url")]
    pub url: String,
    #[serde(deserialize_with = "absolute_token_file")]
    pub token_file: std::path::PathBuf,
    #[serde(default)]
    pub drafts: bool,
}

fn ontology_url<'de, D: serde::Deserializer<'de>>(de: D) -> Result<String, D::Error> {
    use serde::de::Error;
    let url = url::Url::parse(&String::deserialize(de)?)
        .map_err(|_| D::Error::custom("invalid ontology.url"))?;
    let loopback = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    };
    if !url.username().is_empty() || url.password().is_some()
        || !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
    {
        return Err(D::Error::custom("ontology.url requires HTTPS or loopback HTTP without userinfo"));
    }
    Ok(url.into())
}

fn absolute_token_file<'de, D: serde::Deserializer<'de>>(de: D) -> Result<std::path::PathBuf, D::Error> {
    let path = std::path::PathBuf::deserialize(de)?;
    if !path.is_absolute() {
        return Err(serde::de::Error::custom("ontology.tokenFile must be absolute"));
    }
    Ok(path)
}

fn widest_runtime_mode() -> RuntimeMode {
    RuntimeMode::FullAccess
}

/// Each entry enables one driver under the owner's chosen profile id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum HarnessEntry {
    Codex(LaunchHeld),
    Claude(LaunchHeld),
    Antigravity(SessionHeld),
    Grok(SessionHeld),
    Acp(CustomAgent),
}

/// Permission mode and model are fixed before the process starts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LaunchHeld {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// The adapter supplies the command line. The session must confirm its mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SessionHeld {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub modes: AcpModes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CustomAgent {
    /// The agent's executable: an absolute path, or a name looked up on the
    /// daemon's `PATH`, then in `~/.local/bin`, `/opt/homebrew/bin` and
    /// `/usr/local/bin`.
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Variables the agent inherits from the daemon by name, beyond the ones
    /// it always gets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// The value the agent's sessions set their model option to; none keeps
    /// the agent's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The agent's session mode for each of MiuMiu's modes.
    pub modes: AcpModes,
}

/// An agent's session mode id for each of MiuMiu's modes; a mode left out is
/// one the agent does not run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpModes {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, rename = "approval-required", skip_serializing_if = "Option::is_none")]
    pub approval_required: Option<String>,
    #[serde(default, rename = "auto-accept-edits", skip_serializing_if = "Option::is_none")]
    pub auto_accept_edits: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<String>,
    #[serde(default, rename = "full-access", skip_serializing_if = "Option::is_none")]
    pub full_access: Option<String>,
}

impl AcpModes {
    fn ids(&self) -> impl Iterator<Item = &String> {
        [&self.plan, &self.approval_required, &self.auto_accept_edits, &self.auto, &self.full_access]
            .into_iter()
            .flatten()
    }
}

fn is_widest_runtime_mode(mode: &RuntimeMode) -> bool {
    *mode == widest_runtime_mode()
}

/// Memory upkeep: distilling chat sessions into memories and expiring the
/// ones left idle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct MemoryConfig {
    pub distill: DistillConfig,
    /// Days a chat session stays idle before its history expires; 0 never.
    pub decay_after_days: u32,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self { distill: DistillConfig::default(), decay_after_days: 90 }
    }
}

/// When a chat session is distilled: once idle this long, or once this many
/// chat turns closed since it last was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct DistillConfig {
    pub enabled: bool,
    pub idle_minutes: u32,
    pub turns: u32,
}

impl Default for DistillConfig {
    fn default() -> Self {
        Self { enabled: true, idle_minutes: 10, turns: 32 }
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

    pub fn to_runtime(&self) -> miumiu_core::llm::AgentRunBudget {
        miumiu_core::llm::AgentRunBudget {
            max_model_iterations: self.max_model_iterations,
            max_total_tokens: self.max_total_tokens,
            max_duration: self
                .max_duration_secs
                .map(|seconds| Duration::from_secs(seconds.get())),
        }
    }
}

impl AgentProfilesConfig {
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
            let snapshot = profile
                .snapshot()
                .map_err(|error| ConfigError::Validation(error.to_string()))?;
            for feature in snapshot.grants.keys() {
                if !miumiu_core::profiles::KNOWN_FEATURES.contains(&feature.as_str()) {
                    return Err(ConfigError::UnknownFeature { profile: id.clone(), feature: feature.clone() });
                }
            }
        }
        Ok(())
    }
}

impl Default for AgentProfilesConfig {
    fn default() -> Self {
        Self::from_profile(miumiu_core::profiles::standard_profile())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillsConfig {
    #[serde(default)]
    pub roots: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DaemonConfig {
    /// Optional bearer token for HTTP authentication. When set, all daemon
    /// endpoints require `Authorization: Bearer <token>`. Leave empty to
    /// disable auth (only safe on single-user machines with no remote access).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    /// TCP port for the daemon HTTP server.
    pub port: u16,
    /// Maximum number of concurrent chat sessions before eviction kicks in.
    pub max_sessions: usize,
    /// How long (seconds) a session can be idle before it's evicted by the
    /// periodic cleanup. Sessions are marked active on each turn start.
    /// Defaults to 3600 (1 hour).
    pub session_idle_timeout_secs: u64,
    /// How often (seconds) the daemon runs idle-session cleanup.
    /// Defaults to 300 (5 minutes).
    pub session_cleanup_interval_secs: u64,
}

impl DaemonConfig {
    pub fn effective_auth_token(&self) -> Option<String> {
        self.auth_token
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| {
                std::env::var("MIUMIU_DAEMON_TOKEN")
                    .ok()
                    .filter(|t| !t.is_empty())
            })
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            auth_token: None,
            port: 3141,
            max_sessions: 50,
            session_idle_timeout_secs: 3600,
            session_cleanup_interval_secs: 300,
        }
    }
}

#[derive(Debug)]
pub enum LoadConfigResult {
    Ok(Box<AppConfig>),
    StubWritten { path: String },
}

fn read_config_json(paths: &RuntimePaths) -> Result<Option<serde_json::Value>, ConfigError> {
    let raw = match std::fs::read_to_string(&paths.config) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ConfigError::Io(error)),
    };
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|error| ConfigError::InvalidJson {
            path: paths.config.clone(),
            reason: error.to_string(),
        })
}

pub fn read_configured_appearance(paths: &RuntimePaths) -> Option<String> {
    read_config_json(paths)
        .ok()
        .flatten()?
        .get("desktop")?
        .get("appearance")?
        .as_str()
        .filter(|s| matches!(*s, "system" | "light" | "dark"))
        .map(str::to_owned)
}

/// `desktop.language` as the config file has it, without loading the rest
/// (the desktop reads it before the daemon runs); `None` when unset or not
/// a language the desktop has.
pub fn read_configured_language(paths: &RuntimePaths) -> Option<DesktopLanguage> {
    read_config_json(paths)
        .ok()
        .flatten()?
        .get("desktop")?
        .get("language")?
        .as_str()
        .and_then(DesktopLanguage::parse)
}

fn validate_memory_config(memory: &MemoryConfig) -> Result<(), ConfigError> {
    let distill = &memory.distill;
    if !(1..=10_080).contains(&distill.idle_minutes) {
        return Err(ConfigError::Validation(format!(
            "memory.distill.idleMinutes must be between 1 and 10080, got {}",
            distill.idle_minutes
        )));
    }
    if !(1..=1_000).contains(&distill.turns) {
        return Err(ConfigError::Validation(format!(
            "memory.distill.turns must be between 1 and 1000, got {}",
            distill.turns
        )));
    }
    if memory.decay_after_days > 3_650 {
        return Err(ConfigError::Validation(format!(
            "memory.decayAfterDays must be between 0 and 3650, got {}",
            memory.decay_after_days
        )));
    }
    Ok(())
}

fn is_variable_name(name: &str) -> bool {
    name.chars().next().is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn validate_shell_env(names: &[String]) -> Result<(), ConfigError> {
    match names.iter().find(|name| !is_variable_name(name)) {
        Some(name) => Err(ConfigError::Validation(format!(
            "shellEnv entry {name:?} is not an environment variable name"
        ))),
        None => Ok(()),
    }
}

/// Each id names a harness profile, so it takes a custom profile's form; the
/// harness refuses one that a built-in driver already holds.
fn validate_harnesses(agents: &BTreeMap<String, HarnessEntry>) -> Result<(), ConfigError> {
    let invalid = |id: &str, reason: &str| Err(ConfigError::Validation(format!("harnesses.{id}: {reason}")));
    for (id, agent) in agents {
        if id == miumiu_core::agents::BUILTIN {
            return invalid(id, "builtin is reserved for the built-in harness");
        }
        if !miumiu_core::agents::is_profile_id(id) {
            return invalid(id, "the id must be 1 to 64 lowercase letters, digits or '-'");
        }
        let (command, env, model, modes) = match agent {
            HarnessEntry::Codex(c) | HarnessEntry::Claude(c) => (c.command.as_ref(), &c.env, &c.model, None),
            HarnessEntry::Grok(c) | HarnessEntry::Antigravity(c) => (c.command.as_ref(), &c.env, &c.model, Some(&c.modes)),
            HarnessEntry::Acp(c) => {
                if c.args.iter().any(|arg| arg.contains('\0')) {
                    return invalid(id, "args must not contain NUL");
                }
                (Some(&c.command), &c.env, &c.model, Some(&c.modes))
            }
        };
        let empty_or_nul = |value: &String| value.trim().is_empty() || value.contains('\0');
        if command.is_some_and(empty_or_nul) {
            return invalid(id, "command must name an executable");
        }
        if let Some(name) = env.iter().find(|name| !is_variable_name(name)) {
            return invalid(id, &format!("env entry {name:?} is not an environment variable name"));
        }
        if model.as_ref().is_some_and(empty_or_nul) {
            return invalid(id, "model must not be empty or contain NUL");
        }
        let Some(modes) = modes else { continue };
        if modes.ids().next().is_none() {
            return invalid(id, "modes maps none of MiuMiu's modes to a session mode of the agent");
        }
        if modes.ids().any(empty_or_nul) {
            return invalid(id, "a session mode id must not be empty or contain NUL");
        }
    }
    Ok(())
}

/// Deserialization already fixed each server's transport; what remains is what
/// serde cannot check: a streamable HTTP server needs an absolute http(s) URL
/// and headers that are valid on the wire.
fn validate_mcp_config(config: &McpConfig) -> Result<(), ConfigError> {
    for (name, server) in &config.servers {
        let McpServerConfig::StreamableHttp(http) = server else {
            continue;
        };
        let url = url::Url::parse(&http.url).map_err(|error| {
            ConfigError::Validation(format!(
                "mcp.servers.{name}.url must be an absolute http:// or https:// URL, got `{}`: {error}",
                http.url
            ))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(ConfigError::Validation(format!(
                "mcp.servers.{name}.url must use http or https, got `{}`",
                http.url
            )));
        }
        for (header, value) in &http.headers {
            if http::HeaderName::from_bytes(header.as_bytes()).is_err() {
                return Err(ConfigError::Validation(format!(
                    "mcp.servers.{name}.headers has an invalid header name `{header}`"
                )));
            }
            if http::HeaderValue::from_str(value).is_err() {
                return Err(ConfigError::Validation(format!(
                    "mcp.servers.{name}.headers.{header} is not a valid header value"
                )));
            }
        }
    }
    Ok(())
}

fn validate_daemon_config(config: &DaemonConfig, check_bounds: bool) -> Result<(), ConfigError> {
    if config.port == 0 {
        return Err(ConfigError::Validation("daemon.port must be a valid port (1-65535)".into()));
    }
    if config.auth_token.as_ref().is_some_and(|t| t.trim().is_empty()) {
        return Err(ConfigError::Validation("daemon.authToken must not be empty when set".into()));
    }
    if check_bounds {
        if config.max_sessions == 0 || config.max_sessions > 1000 {
            return Err(ConfigError::Validation(format!(
                "daemon.maxSessions must be between 1 and 1000, got {}",
                config.max_sessions
            )));
        }
        if config.session_idle_timeout_secs == 0 || config.session_idle_timeout_secs > 86400 * 7 {
            return Err(ConfigError::Validation(format!(
                "daemon.sessionIdleTimeoutSecs must be between 1 and 604800, got {}",
                config.session_idle_timeout_secs
            )));
        }
        if config.session_cleanup_interval_secs == 0 || config.session_cleanup_interval_secs > 3600 {
            return Err(ConfigError::Validation(format!(
                "daemon.sessionCleanupIntervalSecs must be between 1 and 3600, got {}",
                config.session_cleanup_interval_secs
            )));
        }
    }
    Ok(())
}

/// Read only daemon connection settings for local CLI forwarding. This path
/// does not validate LLM credentials or mutate a missing configuration file.
pub fn load_daemon_config(paths: &RuntimePaths) -> Result<DaemonConfig, ConfigError> {
    let Some(parsed) = read_config_json(paths)? else {
        return Ok(DaemonConfig::default());
    };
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
    validate_daemon_config(&config, false)?;
    Ok(config)
}

pub fn stub_config_json() -> serde_json::Value {
    let route = |model: &str| RouteConfig {
        provider: "openai".into(),
        model: model.into(),
        fallback: None,
        reasoning_effort: None,
    };
    let cfg = AppConfig {
        harness_advisor: false,
        max_runtime_mode: widest_runtime_mode(),
        shell_env: Vec::new(),
        harnesses: BTreeMap::new(),
        shadow_planner_enabled: false,
        llm: LlmConfig {
            providers: HashMap::from([(
                "openai".into(),
                LlmProviderConfig {
                    api_key: Some("".into()),
                    ..Default::default()
                },
            )]),
            routing: HashMap::from([
                (TaskType::Chat, route("gpt-4o")),
                (TaskType::General, route("gpt-4o")),
            ]),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        },
        agents: AgentProfilesConfig::default(),
        workspace_root: None,
        desktop: DesktopConfig::default(),
        mcp: McpConfig::default(),
        ontology: None,
        skills: SkillsConfig::default(),
        memory: MemoryConfig::default(),
        standing_orders: Vec::new(),
        daemon: DaemonConfig::default(),
        read_warnings: Vec::new(),
    };
    serde_json::to_value(cfg).expect("stub config is always valid JSON")
}

/// Validate every provider in the fallback chain before opening storage.
fn validate_route(
    route: &miumiu_core::llm::RouteConfig,
    task_type: miumiu_core::llm::TaskType,
    config_path: &str,
) -> Result<ProviderId, ConfigError> {
    let provider = ProviderId::from_route_name(&route.provider).ok_or_else(|| {
        ConfigError::Validation(format!(
            "routing.{task_type:?} names unknown provider `{}` in {config_path}", route.provider
        ))
    })?;
    if route.model.is_empty() {
        return Err(ConfigError::Validation(format!(
            "routing.{task_type:?}.model must not be empty in {config_path}"
        )));
    }
    if let Some(ref fallback) = route.fallback {
        validate_route(fallback, task_type, config_path)?;
    }
    Ok(provider)
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawAppConfig {
    harness_advisor: bool,
    max_runtime_mode: Option<RuntimeMode>,
    shell_env: Vec<String>,
    harnesses: BTreeMap<String, HarnessEntry>,
    shadow_planner_enabled: bool,
    agents: Option<AgentProfilesConfig>,
    workspace_root: Option<String>,
    desktop: DesktopConfig,
    mcp: McpConfig,
    ontology: Option<OntologyConfig>,
    skills: SkillsConfig,
    memory: MemoryConfig,
    standing_orders: Vec<serde_json::Value>,
    daemon: DaemonConfig,
}

/// Older configs named each grant with an instance id equal to its feature.
/// A distinct instance cannot be represented by a feature grant.
fn remove_instance_id(entry: &mut serde_json::Value, profile: &str, index: usize) -> Result<(), ConfigError> {
    let Some(id) = entry.as_object_mut().and_then(|entry| entry.remove("id")) else {
        return Ok(());
    };
    let feature = &entry["feature"];
    if id.is_string() && id == *feature {
        return Ok(());
    }
    Err(ConfigError::Validation(format!(
        "agents.profiles.{profile}.features[{index}] has instance id {id} for feature {feature}: \
         feature instance ids were removed; list each feature once, without an id"
    )))
}

/// Reset leaves config.json intact. Drop retired grants only in memory, pointing
/// the owner to their original positions in the file.
fn read_older_profile_features(config: &mut serde_json::Value) -> Result<Vec<String>, ConfigError> {
    let mut warnings = Vec::new();
    let Some(profiles) = config
        .pointer_mut("/agents/profiles")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return Ok(warnings);
    };
    for (name, profile) in profiles {
        let Some(entries) = profile
            .get_mut("features")
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        for (index, mut entry) in std::mem::take(entries).into_iter().enumerate() {
            if let Some(feature @ ("orchestration/work" | "orchestration/work-graph" | "orchestration/workflow")) =
                entry.get("feature").and_then(serde_json::Value::as_str)
            {
                warnings.push(format!(
                    "agents.profiles.{name}.features[{index}]: feature `{feature}` was retired. Remove it from config.json."
                ));
                continue;
            }
            remove_instance_id(&mut entry, name, index)?;
            entries.push(entry);
        }
    }
    Ok(warnings)
}

/// Write a standard stub when config.json is missing. Existing profiles are explicit grants.
pub fn load_config(paths: &RuntimePaths) -> Result<LoadConfigResult, ConfigError> {
    let Some(mut parsed) = read_config_json(paths)? else {
        let json = serde_json::to_string_pretty(&stub_config_json())
            .expect("stub config is always valid JSON");
        std::fs::write(&paths.config, format!("{json}\n"))?;
        return Ok(LoadConfigResult::StubWritten { path: paths.config.clone() });
    };

    let llm = load_llm_config(&parsed).map_err(|e| ConfigError::LlmConfig(e.to_string()))?;
    for legacy in ["acpAgents", "codexAppServer", "claudeCode", "disabledHarnesses"] {
        if parsed.get(legacy).is_some() {
            return Err(ConfigError::Validation(format!(
                "`{legacy}` was removed; configure external agents under `harnesses` instead"
            )));
        }
    }
    let mut read_warnings = read_older_profile_features(&mut parsed)?;
    let retired = miumiu_core::llm::RETIRED_TOPIC_ROUTE;
    if parsed["llm"]["routing"].get(retired).is_some() {
        read_warnings.push(format!("Topic routing was retired. Remove the ignored `llm.routing.{retired}` from config.json."));
    }
    if parsed.get("work").is_some() {
        read_warnings.push("Work was retired. Remove the ignored `work` section from config.json.".into());
    }
    let raw_cfg: RawAppConfig = serde_json::from_value(parsed).map_err(|e| ConfigError::InvalidJson {
        path: paths.config.clone(),
        reason: e.to_string(),
    })?;
    let agents = raw_cfg.agents.unwrap_or_default();
    agents.validate()?;
    validate_memory_config(&raw_cfg.memory)?;
    validate_daemon_config(&raw_cfg.daemon, true)?;
    validate_mcp_config(&raw_cfg.mcp)?;
    validate_shell_env(&raw_cfg.shell_env)?;
    validate_harnesses(&raw_cfg.harnesses)?;
    if let Some(ref root) = raw_cfg.workspace_root {
        validate_workspace_root(root)?;
    }
    if let Some(ref mode) = raw_cfg.desktop.appearance {
        if !matches!(mode.as_str(), "system" | "light" | "dark") {
            return Err(ConfigError::Validation(format!(
                "desktop.appearance must be 'system', 'light', or 'dark', got '{mode}'"
            )));
        }
    }

    let codex_status = llm
        .routing
        .values()
        .any(|route| ProviderId::from_route_name(&route.provider) == Some(ProviderId::Codex))
        .then(crate::codex::status);
    for (&task_type, route) in &llm.routing {
        let provider = validate_route(route, task_type, &paths.config)?;
        if provider == ProviderId::Codex {
            let status = codex_status.as_ref().expect("Codex status must be loaded for a Codex route");
            if !status.chatgpt_logged_in {
                return Err(ConfigError::Validation(format!(
                    "Codex is not logged in with ChatGPT (used by routing.{task_type:?}): {}; run `codex login`",
                    status.detail
                )));
            }
            continue;
        }
        let api_key = llm
            .providers
            .get(provider.as_route_name())
            .and_then(|p| p.api_key.as_ref())
            .map(|s| s.expose())
            .unwrap_or("");
        if api_key.is_empty() {
            let env_key = provider.api_key_env_var().expect("API key provider");
            let authenticated = std::env::var(env_key).is_ok_and(|v| !v.is_empty());
            if !authenticated {
                return Err(ConfigError::Validation(format!(
                    "missing API key for provider '{}' (used by routing.{:?}), set llm.providers.{}.apiKey in {} or export {}",
                    provider, task_type, provider, paths.config, env_key
                )));
            }
        }
    }

    Ok(LoadConfigResult::Ok(Box::new(AppConfig {
        harness_advisor: raw_cfg.harness_advisor,
        max_runtime_mode: raw_cfg.max_runtime_mode.unwrap_or_else(widest_runtime_mode),
        shell_env: raw_cfg.shell_env,
        harnesses: raw_cfg.harnesses,
        shadow_planner_enabled: raw_cfg.shadow_planner_enabled,
        llm,
        agents,
        workspace_root: raw_cfg.workspace_root,
        desktop: raw_cfg.desktop,
        mcp: raw_cfg.mcp,
        ontology: raw_cfg.ontology,
        skills: raw_cfg.skills,
        memory: raw_cfg.memory,
        standing_orders: raw_cfg.standing_orders,
        daemon: raw_cfg.daemon,
        read_warnings,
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
    #[test]
    fn desktop_keymap_checks_structure_and_limits_without_parsing_keys() {
        use serde_json::{from_value, json, to_value};
        let table = json!([{"context":"Editor","bindings":{
            "opaque key":"action", "mod+k":null, "mod+j":["action",{"arg":1}]
        }}]);
        let config: DesktopConfig = from_value(json!({"keymap":table})).unwrap();
        assert_eq!(to_value(config).unwrap()["keymap"], table);
        for bad in [
            json!(vec![json!({"bindings":{}}); 65]),
            json!([{"bindings":{"k":"x".repeat(65536)}}]),
            json!([{"bindings":{"k":[false,1]}}]),
            json!([{"context":1,"bindings":{}}]),
            json!([{}]),
        ] {
            assert!(from_value::<DesktopConfig>(json!({"keymap":bad})).is_err());
        }
    }

    use super::*;
    use crate::RuntimePaths;

    fn paths_for(dir: &tempfile::TempDir) -> RuntimePaths {
        RuntimePaths::resolve(dir.path().to_string_lossy().as_ref())
    }

    fn base_llm_json(provider: &str, api_key: &str) -> serde_json::Value {
        serde_json::json!({
            "providers": { provider: { "apiKey": api_key } },
            "routing": {
                "chat": { "provider": provider, "model": "m1" },
                "general": { "provider": provider, "model": "m2" }
            }
        })
    }

    #[test]
    fn stub_env_and_run_budget_helpers() {
        let stub = stub_config_json();
        let config: LlmConfig = serde_json::from_value(stub["llm"].clone()).unwrap();
        assert_eq!((config.routing.len(), config.providers.contains_key("openai"), config.memory_inference.trusted_providers.is_empty()), (2, true, true));
        assert_eq!(ProviderId::OpenAi.api_key_env_var(), Some("OPENAI_API_KEY"));

        let default = AgentProfilesConfig::default();
        assert_eq!((default.run_budget.max_model_iterations, default.run_budget.max_total_tokens, default.run_budget.max_duration_secs), (None, None, None));
        let configured: AgentProfilesConfig = serde_json::from_value(serde_json::json!({
            "defaultProfile": "minimal",
            "profiles": { "minimal": { "id": "minimal", "revision": 1, "features": [{ "feature": "workspace/read" }] } },
            "runBudget": { "maxModelIterations": 200, "maxTotalTokens": 500000, "maxDurationSecs": 7200 }
        })).unwrap();
        let rt = configured.run_budget.to_runtime();
        assert_eq!((rt.max_model_iterations.map(|v| v.get()), rt.max_total_tokens.map(|v| v.get()), rt.max_duration.map(|v| v.as_secs())), (Some(200), Some(500_000), Some(7_200)));
    }

    #[test]
    fn load_config_reads_valid_stub_and_empty_routing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        match load_config(&paths).unwrap() {
            LoadConfigResult::StubWritten { path } => {
                let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
                assert!(saved.get("work").is_none());
                let agents: AgentProfilesConfig = serde_json::from_value(saved["agents"].clone()).unwrap();
                assert_eq!(agents.default_snapshot().unwrap(), miumiu_core::profiles::standard_profile().snapshot().unwrap());
            }
            LoadConfigResult::Ok(_) => panic!("expected StubWritten"),
        }

        std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("openai", "sk-test") }).to_string()).unwrap();
        match load_config(&paths).unwrap() {
            LoadConfigResult::Ok(cfg) => {
                assert_eq!(cfg.llm.routing.len(), 2);
                // A config without an `agents` section uses the standard profile.
                assert_eq!(cfg.agents.default_snapshot().unwrap(), miumiu_core::profiles::standard_profile().snapshot().unwrap());
            }
            _ => panic!("expected Ok"),
        }

        std::fs::write(&paths.config, serde_json::json!({ "agents": AgentProfilesConfig::default(), "llm": { "providers": {}, "routing": {} } }).to_string()).unwrap();
        assert!(matches!(load_config(&paths).unwrap(), LoadConfigResult::Ok(cfg) if cfg.llm.routing.is_empty()));

        // Sections of deleted features that older configs still carry are ignored,
        // even with values the old validation would have refused.
        std::fs::write(&paths.config, serde_json::json!({
            "llm": base_llm_json("openai", "sk-test"),
            "workflows": { "paths": ["/gone"], "tickIntervalSecs": 0 },
            "plugins": { "paths": ["./plugins/demo", 42] },
        }).to_string()).unwrap();
        assert!(matches!(load_config(&paths).unwrap(), LoadConfigResult::Ok(_)));
    }

    #[test]
    fn retired_work_settings_warn_without_blocking_startup_or_cli_forwarding() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let config = serde_json::json!({
            "llm": base_llm_json("openai", "sk-test"),
            "work": { "maxActiveWork": 0 }
        });
        std::fs::write(&paths.config, config.to_string()).unwrap();

        load_daemon_config(&paths).unwrap();
        let LoadConfigResult::Ok(cfg) = load_config(&paths).unwrap() else { panic!("expected Ok") };
        assert_eq!(cfg.read_warnings, ["Work was retired. Remove the ignored `work` section from config.json."]);
        assert!(serde_json::to_value(cfg).unwrap().get("work").is_none());
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), config.to_string());
    }

    #[test]
    fn retired_grants_warn_at_their_original_positions_without_replacing_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let config = serde_json::json!({
            "llm": { "providers": {}, "routing": {} },
            "agents": { "defaultProfile": "personal", "profiles": {
                "personal": { "id": "personal", "revision": 2, "features": [
                    { "feature": "orchestration/work" },
                    { "id": "workspace/read", "feature": "workspace/read", "config": { "limit": 8 } },
                    { "id": "orchestration/workflow", "feature": "orchestration/work-graph" }
                ] },
                "other": { "id": "other", "revision": 1, "features": [
                    { "id": "orchestration/workflow", "feature": "orchestration/workflow" }
                ] }
            } }
        }).to_string();
        std::fs::write(&paths.config, &config).unwrap();
        let LoadConfigResult::Ok(cfg) = load_config(&paths).unwrap() else { panic!("expected Ok") };
        let profile = &cfg.agents.profiles["personal"];
        assert_eq!(profile.revision, 2);
        assert_eq!(profile.features.len(), 1);
        assert_eq!(profile.features[0].feature.as_str(), "workspace/read");
        assert_eq!(profile.features[0].config["limit"], 8);
        assert!(cfg.agents.profiles["other"].snapshot().unwrap().grants.is_empty());
        assert_eq!(cfg.read_warnings.len(), 3);
        for (profile, index, feature) in [
            ("personal", 0, "orchestration/work"),
            ("personal", 2, "orchestration/work-graph"),
            ("other", 0, "orchestration/workflow"),
        ] {
            assert!(cfg.read_warnings.contains(&format!(
                "agents.profiles.{profile}.features[{index}]: feature `{feature}` was retired. Remove it from config.json."
            )));
        }
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), config);
    }

    #[test]
    fn standard_stub_uses_revision_four_without_retired_grants() {
        let stub = stub_config_json();
        let standard = &stub["agents"]["profiles"]["standard"];
        assert_eq!(standard["revision"], 4);
        assert!(standard["features"].as_array().unwrap().iter().all(|grant| {
            !grant["feature"].as_str().unwrap().starts_with("orchestration/work")
        }));
    }

    #[test]
    fn load_config_reads_older_profile_feature_entries() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let write = |features: serde_json::Value| {
            let agents = serde_json::json!({
                "defaultProfile": "personal",
                "profiles": { "personal": { "id": "personal", "revision": 3, "features": features } },
            });
            std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "agents": agents }).to_string()).unwrap();
        };

        // Older configs named each entry with an instance id equal to its feature.
        write(serde_json::json!([
            { "id": "workspace/read", "feature": "workspace/read" },
            { "id": "network/web", "feature": "network/web", "config": { "limit": 8 } },
            { "feature": "workspace/write" },
        ]));
        let LoadConfigResult::Ok(cfg) = load_config(&paths).unwrap() else { panic!("expected Ok") };
        let profile = &cfg.agents.profiles["personal"];
        let features: Vec<_> = profile.features.iter().map(|entry| (entry.feature.as_str(), entry.config.clone())).collect();
        assert_eq!(features, [("workspace/read", serde_json::Value::Null), ("network/web", serde_json::json!({ "limit": 8 })), ("workspace/write", serde_json::Value::Null)]);
        assert!(cfg.read_warnings.is_empty());
        // Written back, the profile has no ids left.
        assert!(serde_json::to_value(profile).unwrap()["features"].as_array().unwrap().iter().all(|entry| entry.get("id").is_none()));

        write(serde_json::json!([{ "feature": "workspace/read" }, { "feature": "workspace/read" }]));
        let error = load_config(&paths).unwrap_err().to_string();
        assert!(error.contains("duplicate feature `workspace/read`"), "{error}");

        // An unrelated instance id is still invalid, including a retired name.
        write(serde_json::json!([{ "id": "project-read", "feature": "workspace/read" }]));
        let error = load_config(&paths).unwrap_err().to_string();
        assert!(error.contains("agents.profiles.personal.features[0]") && error.contains("\"project-read\"") && error.contains("\"workspace/read\"") && error.contains("instance ids were removed"), "{error}");
        write(serde_json::json!([{ "id": "orchestration/workflow", "feature": "workspace/read" }]));
        let error = load_config(&paths).unwrap_err().to_string();
        assert!(error.contains("\"orchestration/workflow\"") && error.contains("instance ids were removed"), "{error}");
    }

    #[test]
    fn ontology_requires_a_safe_endpoint_and_absolute_token_path() {
        let parse = |url: &str, file: &str| serde_json::from_value::<OntologyConfig>(
            serde_json::json!({"url":url,"tokenFile":file})
        );
        for url in ["https://example.org", "http://localhost", "http://127.1.2.3", "http://[::1]"] {
            assert!(!parse(url, "/token").unwrap().drafts);
        }
        for url in ["http://localhost.example", "http://[::]", "https://user:password@example.org", "file:///tmp"] {
            assert!(parse(url, "/token").is_err());
        }
        assert!(parse("https://example.org", "token").is_err());
    }

    #[test]
    fn load_config_reads_stdio_and_streamable_http_mcp_servers() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let write = |servers: serde_json::Value| {
            std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "mcp": { "servers": servers } }).to_string()).unwrap();
        };
        let stdio = serde_json::json!({ "command": "npx", "args": ["-y", "server"], "env": { "TOKEN": "t" }, "cwd": "/srv" });
        let http = serde_json::json!({ "url": "https://mcp.example.com/mcp", "headers": { "Authorization": "Bearer t" } });
        write(serde_json::json!({ "local": stdio, "remote": http }));
        let LoadConfigResult::Ok(cfg) = load_config(&paths).unwrap() else { panic!("expected Ok") };
        let McpServerConfig::Stdio(local) = &cfg.mcp.servers["local"] else { panic!("expected stdio") };
        assert_eq!((local.command.as_str(), local.args.as_slice(), local.env["TOKEN"].as_str(), local.cwd.as_deref()), ("npx", &["-y".to_string(), "server".to_string()][..], "t", Some("/srv")));
        let McpServerConfig::StreamableHttp(remote) = &cfg.mcp.servers["remote"] else { panic!("expected streamable HTTP") };
        assert_eq!((remote.url.as_str(), remote.headers["Authorization"].as_str()), ("https://mcp.example.com/mcp", "Bearer t"));
        // Serializing writes back the shape that was read.
        assert_eq!(serde_json::to_value(&cfg.mcp.servers).unwrap(), serde_json::json!({ "local": stdio, "remote": http }));

        for (url, expected) in [("ftp://mcp.example.com/mcp", "must use http or https"), ("mcp.example.com/mcp", "must be an absolute http:// or https:// URL")] {
            write(serde_json::json!({ "remote": { "url": url } }));
            assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::Validation(msg) if msg.starts_with("mcp.servers.remote.url ") && msg.contains(expected)), "{url}");
        }
        write(serde_json::json!({ "remote": { "url": "https://mcp.example.com/mcp", "headers": { "Bad Header": "x" } } }));
        assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::Validation(msg) if msg.contains("mcp.servers.remote.headers") && msg.contains("Bad Header")));
        // `.mcp.json`-style entries carry a `type` that must agree with the transport.
        write(serde_json::json!({ "local": { "type": "stdio", "command": "npx" }, "remote": { "type": "http", "url": "https://mcp.example.com/mcp" } }));
        let LoadConfigResult::Ok(cfg) = load_config(&paths).unwrap() else { panic!("expected Ok") };
        assert!(matches!(&cfg.mcp.servers["local"], McpServerConfig::Stdio(s) if s.command == "npx"));
        assert!(matches!(&cfg.mcp.servers["remote"], McpServerConfig::StreamableHttp(h) if h.url == "https://mcp.example.com/mcp"));
        for (entry, expected) in [
            (serde_json::json!({ "command": "npx", "url": "https://mcp.example.com/mcp" }), "not both"),
            (serde_json::json!({ "type": "http", "command": "npx" }), "`type` is `http` but the server has `command`"),
            (serde_json::json!({ "type": "stdio", "url": "https://mcp.example.com/mcp" }), "`type` is `stdio` but the server has no `command`"),
            (serde_json::json!({ "type": "sse", "url": "https://mcp.example.com/sse" }), "`type` must be `stdio` or `http`, got `sse`"),
            (serde_json::json!({ "url": "https://mcp.example.com/mcp", "cwd": "/srv" }), "apply only to `command` servers"),
            (serde_json::json!({ "command": "npx", "headers": {} }), "applies only to `url` servers"),
            (serde_json::json!({}), "needs `command` (stdio) or `url`"),
            (serde_json::json!({ "command": "npx", "timeout": 5 }), "unknown field `timeout`"),
        ] {
            write(serde_json::json!({ "remote": entry }));
            let error = load_config(&paths).unwrap_err();
            assert!(matches!(&error, ConfigError::InvalidJson { reason, .. } if reason.contains(expected)), "{entry}: {error}");
        }
    }

    #[test]
    fn load_config_drops_retired_routes_and_rejects_other_unknown_routes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        // Configs written before the Dream/Lawyer pipeline was deleted carry both
        // retired routes; their provider has no key, so they must be dropped
        // before credential validation.
        let mut llm = base_llm_json("openai", "sk-test");
        llm["routing"]["topic_router"] = serde_json::json!({ "provider": "retiredprov", "model": "classify" });
        llm["routing"]["memory_dream"] = serde_json::json!({ "provider": "retiredprov", "model": "dream" });
        llm["routing"]["memory_lawyer"] = serde_json::json!({ "provider": "retiredprov", "model": "lawyer" });
        std::fs::write(&paths.config, serde_json::json!({ "llm": llm }).to_string()).unwrap();
        match load_config(&paths).unwrap() {
            LoadConfigResult::Ok(cfg) => {
                assert_eq!(cfg.read_warnings, ["Topic routing was retired. Remove the ignored `llm.routing.topic_router` from config.json."]);
                let routing = &cfg.llm.routing;
                assert_eq!(routing.len(), 2);
                assert!(routing.contains_key(&TaskType::Chat) && routing.contains_key(&TaskType::General));
            }
            _ => panic!("expected Ok"),
        }

        llm["routing"]["memory_judge"] = serde_json::json!({ "provider": "openai", "model": "judge" });
        std::fs::write(&paths.config, serde_json::json!({ "llm": llm }).to_string()).unwrap();
        assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::LlmConfig(msg) if msg.contains("memory_judge")));
    }

    #[test]
    fn load_config_reads_the_memory_section_and_an_optional_memory_route() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let load = |config: serde_json::Value| {
            std::fs::write(&paths.config, config.to_string()).unwrap();
            load_config(&paths)
        };
        // Without a section the defaults apply, and no `memory` route is required.
        let LoadConfigResult::Ok(cfg) = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test") })).unwrap() else { panic!("expected Ok") };
        assert_eq!(cfg.memory, MemoryConfig { distill: DistillConfig { enabled: true, idle_minutes: 10, turns: 32 }, decay_after_days: 90 });
        assert!(!cfg.llm.routing.contains_key(&TaskType::Memory));

        let mut llm = base_llm_json("openai", "sk-test");
        llm["routing"]["memory"] = serde_json::json!({ "provider": "openai", "model": "m3" });
        let memory = serde_json::json!({ "distill": { "enabled": false, "idleMinutes": 30, "turns": 8 }, "decayAfterDays": 0 });
        let LoadConfigResult::Ok(cfg) = load(serde_json::json!({ "llm": llm, "memory": memory })).unwrap() else { panic!("expected Ok") };
        assert_eq!(cfg.memory, MemoryConfig { distill: DistillConfig { enabled: false, idle_minutes: 30, turns: 8 }, decay_after_days: 0 });
        assert_eq!(cfg.llm.routing[&TaskType::Memory].model, "m3");
        // A partial section keeps the other defaults.
        let LoadConfigResult::Ok(cfg) = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "memory": { "distill": { "turns": 4 } } })).unwrap() else { panic!("expected Ok") };
        assert_eq!((cfg.memory.distill.turns, cfg.memory.distill.idle_minutes, cfg.memory.decay_after_days), (4, 10, 90));

        for (memory, expected) in [
            (serde_json::json!({ "distill": { "idleMinutes": 0 } }), "memory.distill.idleMinutes"),
            (serde_json::json!({ "distill": { "turns": 0 } }), "memory.distill.turns"),
            (serde_json::json!({ "decayAfterDays": 4000 }), "memory.decayAfterDays"),
        ] {
            let error = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "memory": memory })).unwrap_err();
            assert!(matches!(&error, ConfigError::Validation(msg) if msg.starts_with(expected)), "{error}");
        }
        for memory in [serde_json::json!({ "decay": 3 }), serde_json::json!({ "distill": { "idle": 3 } })] {
            let error = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "memory": memory })).unwrap_err();
            assert!(matches!(&error, ConfigError::InvalidJson { reason, .. } if reason.contains("unknown field")), "{error}");
        }
    }

    /// `maxRuntimeMode` names the widest runtime mode any harness attempt
    /// runs at; left out it is full access, and the stub does not write it.
    #[test]
    fn load_config_reads_the_runtime_mode_ceiling() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let load = |config: serde_json::Value| {
            std::fs::write(&paths.config, config.to_string()).unwrap();
            load_config(&paths)
        };
        let LoadConfigResult::Ok(cfg) = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test") })).unwrap() else { panic!("expected Ok") };
        assert_eq!(cfg.max_runtime_mode, RuntimeMode::FullAccess);
        assert!(stub_config_json().get("maxRuntimeMode").is_none());
        let capped = serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "maxRuntimeMode": "auto-accept-edits" });
        let LoadConfigResult::Ok(cfg) = load(capped).unwrap() else { panic!("expected Ok") };
        assert_eq!(cfg.max_runtime_mode, RuntimeMode::AutoAcceptEdits);
        assert_eq!(serde_json::to_value(&*cfg).unwrap()["maxRuntimeMode"], "auto-accept-edits");
        let error = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "maxRuntimeMode": "everything" })).unwrap_err();
        assert!(matches!(&error, ConfigError::InvalidJson { reason, .. } if reason.contains("everything")), "{error}");
    }

    /// `shellEnv` names the variables a shell inherits beyond the allowlist; the
    /// stub leaves it out, and an entry that is no variable name is refused.
    #[test]
    fn load_config_reads_the_shell_environment_names() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let load = |config: serde_json::Value| {
            std::fs::write(&paths.config, config.to_string()).unwrap();
            load_config(&paths)
        };
        let LoadConfigResult::Ok(cfg) = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test") })).unwrap() else { panic!("expected Ok") };
        assert!(cfg.shell_env.is_empty());
        assert!(stub_config_json().get("shellEnv").is_none());
        let named = serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "shellEnv": ["GITHUB_TOKEN", "_X1"] });
        let LoadConfigResult::Ok(cfg) = load(named).unwrap() else { panic!("expected Ok") };
        assert_eq!(cfg.shell_env, ["GITHUB_TOKEN", "_X1"]);
        assert_eq!(serde_json::to_value(&*cfg).unwrap()["shellEnv"], serde_json::json!(["GITHUB_TOKEN", "_X1"]));
        for bad in ["", "A=B", "1ST", "LC_*", "a b"] {
            let error = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "shellEnv": [bad] })).unwrap_err();
            assert!(matches!(&error, ConfigError::Validation(msg) if msg.contains("shellEnv")), "{bad}: {error}");
        }
    }

    /// `harnesses` registers an agent per id, with the session mode it runs
    /// each of MiuMiu's modes at; the stub has none. An id that is no profile
    /// id, a missing command, an env entry that is no variable name, a table
    /// that maps no mode or an unknown field are refused.
    #[test]
    fn load_config_reads_harnesses() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        let load = |config: serde_json::Value| {
            std::fs::write(&paths.config, config.to_string()).unwrap();
            load_config(&paths)
        };
        let LoadConfigResult::Ok(cfg) = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test") })).unwrap() else { panic!("expected Ok") };
        assert!(cfg.harnesses.is_empty());
        assert!(stub_config_json().get("harnesses").is_none());
        let agy = serde_json::json!({
            "kind": "acp", "command": "agy",
            "args": ["acp", "--disable-telemetry"],
            "env": ["GEMINI_PROFILE"],
            "modes": { "plan": "plan", "approval-required": "default", "auto-accept-edits": "default", "auto": "auto", "full-access": "auto" }
        });
        let configured = serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "harnesses": { "agy": agy } });
        let LoadConfigResult::Ok(cfg) = load(configured).unwrap() else { panic!("expected Ok") };
        let HarnessEntry::Acp(read) = &cfg.harnesses["agy"] else { panic!("expected a custom agent") };
        assert_eq!((read.command.as_str(), read.args.as_slice(), read.model.as_deref()), ("agy", ["acp".to_owned(), "--disable-telemetry".to_owned()].as_slice(), None));
        assert_eq!((read.modes.plan.as_deref(), read.modes.auto_accept_edits.as_deref()), (Some("plan"), Some("default")));
        assert_eq!(serde_json::to_value(&*cfg).unwrap()["harnesses"]["agy"], agy);

        let entry = |patch: serde_json::Value| {
            let mut entry = serde_json::json!({ "kind": "acp", "command": "agy", "modes": { "plan": "plan" } });
            entry.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
            entry
        };
        for (agents, expected) in [
            (serde_json::json!({"builtin":{"kind":"claude"}}), "harnesses.builtin: builtin is reserved"),
            (serde_json::json!({"a":{"kind":"claude","model":"a\0"}}), "harnesses.a: model"),
            (serde_json::json!({"a":{"kind":"codex","command":" "}}), "harnesses.a: command"),
            (serde_json::json!({"a":{"kind":"grok","modes":{}}}), "harnesses.a: modes"),
            (serde_json::json!({"a":{"kind":"antigravity","env":["1BAD"],"modes":{"plan":"p"}}}), "harnesses.a: env"),
            (serde_json::json!({"a":entry(serde_json::json!({"args":["a\0"]}))}), "harnesses.a: args"),
            (serde_json::json!({ "Agy": entry(serde_json::json!({})) }), "harnesses.Agy: the id"),
            (serde_json::json!({ "agy": entry(serde_json::json!({ "command": " " })) }), "harnesses.agy: command"),
            (serde_json::json!({ "agy": entry(serde_json::json!({ "env": ["A=B"] })) }), "harnesses.agy: env entry"),
            (serde_json::json!({ "agy": entry(serde_json::json!({ "modes": {} })) }), "harnesses.agy: modes maps none"),
            (serde_json::json!({ "agy": entry(serde_json::json!({ "modes": { "plan": "" } })) }), "harnesses.agy: a session mode id"),
        ] {
            let config = serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "harnesses": agents });
            let error = load(config).unwrap_err();
            assert!(matches!(&error, ConfigError::Validation(msg) if msg.starts_with(expected)), "{expected}: {error}");
        }
        for agents in [
            serde_json::json!({ "agy": { "modes": { "plan": "plan" } } }),
            serde_json::json!({ "agy": entry(serde_json::json!({ "cwd": "/" })) }),
            serde_json::json!({ "agy": entry(serde_json::json!({ "modes": { "planning": "plan" } })) }),
        ] {
            let error = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "harnesses": agents })).unwrap_err();
            assert!(matches!(&error, ConfigError::InvalidJson { .. }), "{error}");
        }
        for legacy in ["acpAgents", "codexAppServer", "claudeCode", "disabledHarnesses"] {
            let error = load(serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), legacy: {} })).unwrap_err();
            assert!(
                matches!(&error, ConfigError::Validation(msg) if msg.contains(legacy) && msg.contains("harnesses")),
                "{legacy}: {error}"
            );
        }
    }

    #[test]
    fn tagged_harnesses_reject_unknown_fields_and_round_trip() {
        for entry in [
            serde_json::json!({"kind":"codex"}),
            serde_json::json!({"kind":"claude", "model":"sonnet"}),
            serde_json::json!({"kind":"antigravity", "modes":{"plan":"plan"}}),
            serde_json::json!({"kind":"grok", "modes":{"approval-required":"default"}}),
            serde_json::json!({"kind":"acp", "command":"custom", "modes":{"auto":"auto"}}),
        ] {
            let parsed: HarnessEntry = serde_json::from_value(entry.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), entry);
            let mut invalid = entry;
            invalid["unexpected"] = true.into();
            assert!(serde_json::from_value::<HarnessEntry>(invalid).is_err());
        }
    }

    #[test]
    fn load_config_validation_and_narrow_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_for(&dir);
        std::fs::write(&paths.config, "not json!!!").unwrap();
        assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::InvalidJson { .. }));

        std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("fakeprov", "") }).to_string()).unwrap();
        assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::Validation(msg) if msg.contains("fakeprov")));

        let mut llm = base_llm_json("openai", "sk-test");
        llm["routing"]["chat"]["fallback"] = serde_json::json!({ "provider": "no-such-provider", "model": "other" });
        std::fs::write(&paths.config, serde_json::json!({ "llm": llm }).to_string()).unwrap();
        assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::Validation(msg) if msg.contains("no-such-provider")));

        assert!(validate_workspace_root("").is_err());
        assert!(validate_workspace_root("/").is_err());
        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hi").unwrap();
        assert!(validate_workspace_root(file.to_str().unwrap()).is_err());
        assert!(validate_workspace_root(dir.path().to_str().unwrap()).is_ok());

        for valid in ["system", "light", "dark"] {
            std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "desktop": { "appearance": valid } }).to_string()).unwrap();
            assert_eq!(read_configured_appearance(&paths).as_deref(), Some(valid));
            assert!(matches!(load_config(&paths).unwrap(), LoadConfigResult::Ok(cfg) if cfg.desktop.appearance.as_deref() == Some(valid)));
        }
        std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "desktop": { "appearance": "sepia" } }).to_string()).unwrap();
        assert_eq!(read_configured_appearance(&paths), None);
        assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::Validation(msg) if msg.contains("desktop.appearance")));

        for (name, language) in [("system", DesktopLanguage::System), ("zh", DesktopLanguage::Zh), ("en", DesktopLanguage::En)] {
            std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "desktop": { "language": name } }).to_string()).unwrap();
            assert_eq!(read_configured_language(&paths), Some(language));
            assert!(matches!(load_config(&paths).unwrap(), LoadConfigResult::Ok(cfg) if cfg.desktop.language == Some(language)));
            assert_eq!(serde_json::to_value(language).unwrap(), name);
        }
        std::fs::write(&paths.config, serde_json::json!({ "llm": base_llm_json("openai", "sk-test"), "desktop": { "language": "fr" } }).to_string()).unwrap();
        assert_eq!(read_configured_language(&paths), None);
        assert!(matches!(load_config(&paths).unwrap_err(), ConfigError::InvalidJson { reason, .. } if reason.contains("language must be 'system', 'zh', or 'en', got 'fr'")));
    }
}
