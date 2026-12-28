//! Runtime registry: layers user config over the catalog and resolves API
//! keys from config/env. The router asks the registry for routes; the TUI
//! asks for provider summaries.

use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

use anyhow::{bail, Result};

use miumiu_contracts::llm::{
    Capabilities, LlmConfig, LlmProviderConfig, Modalities, Modality, ModelInfo, ModelLimit,
    PartialModelInfo, ProviderId, ReasoningEffort, RouteConfig, SecretString, TaskType,
};

pub use miumiu_contracts::model::{
    KeySource, ModelSource, ProviderEntry, ResolvedModel, RoutedModel,
};

#[derive(Debug)]
struct RegistryState {
    generation: u64,
    providers: HashMap<ProviderId, ProviderEntry>,
    models: BTreeMap<(ProviderId, String), ResolvedModel>,
    routing: HashMap<TaskType, RouteConfig>,
    trusted_memory_providers: Vec<ProviderId>,
}

#[derive(Debug)]
pub struct Registry {
    /// Providers, models, and routing behind a single lock so live settings
    /// reloads swap credentials and routes atomically.
    state: RwLock<RegistryState>,
}

impl Registry {
    fn build_state(
        catalog: Vec<ModelInfo>,
        cfg: &LlmConfig,
        generation: u64,
    ) -> Result<RegistryState> {
        // 1. Seed `models` from the catalog as Source::Catalog.
        let mut models: BTreeMap<(ProviderId, String), ResolvedModel> = BTreeMap::new();
        for m in catalog {
            let key = (m.provider, m.id.clone());
            models.insert(
                key,
                ResolvedModel {
                    info: m,
                    source: ModelSource::Catalog,
                },
            );
        }

        // 2. Apply user overrides per provider.
        for (raw_pid, pcfg) in &cfg.providers {
            let Some(pid) = ProviderId::from_route_name(raw_pid) else {
                tracing::warn!("config references unknown provider '{raw_pid}'; ignoring");
                continue;
            };
            apply_provider_overrides(pid, pcfg, &mut models)?;
            apply_provider_filters(pid, pcfg, &mut models);
        }

        // 3. Compute provider entries (enabled, key source, key, base_url).
        let enabled_set = cfg
            .enabled_providers
            .as_ref()
            .map(|v| v.iter().copied().collect::<std::collections::HashSet<_>>());
        let disabled_set: std::collections::HashSet<ProviderId> =
            cfg.disabled_providers.iter().copied().collect();

        let mut providers: HashMap<ProviderId, ProviderEntry> = HashMap::new();
        for id in ProviderId::ALL {
            let pcfg = cfg.providers.get(id.as_route_name());
            let enabled = match (&enabled_set, &disabled_set) {
                (Some(allow), _) if !allow.contains(&id) => false,
                (_, deny) if deny.contains(&id) => false,
                _ => true,
            };
            let (api_key, key_source) = resolve_key(id, pcfg);
            let model_count = models
                .range((id, String::new())..)
                .take_while(|((p, _), _)| *p == id)
                .count();
            providers.insert(
                id,
                ProviderEntry {
                    id,
                    api_key,
                    base_url: pcfg.and_then(|c| c.base_url.clone()),
                    session_id: pcfg.and_then(|c| c.session_id.clone()),
                    key_source,
                    enabled,
                    model_count,
                },
            );
        }

        // 4. Validate routing: every TaskType in cfg.routing points to a model
        //    that exists in the registry.
        for (task, route) in &cfg.routing {
            let Some(pid) = ProviderId::from_route_name(&route.provider) else {
                bail!(
                    "routing.{task:?} points at unknown provider '{}'",
                    route.provider
                );
            };
            let key = (pid, route.model.clone());
            if !models.contains_key(&key) {
                bail!(
                    "routing.{task:?} points at model {}/{} which is not in the catalog or any override",
                    route.provider,
                    route.model,
                );
            }
        }

        Ok(RegistryState {
            generation,
            providers,
            models,
            routing: cfg.routing.clone(),
            trusted_memory_providers: cfg.memory_inference.trusted_providers.clone(),
        })
    }

    pub fn build(catalog: Vec<ModelInfo>, cfg: &LlmConfig) -> Result<Self> {
        let state = Self::build_state(catalog, cfg, 1)?;
        Ok(Self {
            state: RwLock::new(state),
        })
    }

    /// Rebuild providers, models, and routing from fresh config and catalog,
    /// atomically swapping state and advancing the generation counter if valid.
    pub fn reload(&self, catalog: Vec<ModelInfo>, cfg: &LlmConfig) -> Result<()> {
        let mut next = Self::build_state(catalog, cfg, 0)?;
        let mut guard = self.state.write().expect("registry lock poisoned");
        next.generation = guard.generation.saturating_add(1);
        *guard = next;
        Ok(())
    }

    /// Monotonic generation incremented on every successful `reload`.
    pub fn generation(&self) -> u64 {
        self.state.read().expect("registry lock poisoned").generation
    }

    pub fn resolve_route(&self, task: TaskType) -> Result<RoutedModel> {
        Ok(self.resolve_with_trust(task, None)?.0)
    }

    /// Freeze a destination and its permission to receive personal content
    /// under the same settings read. A pin replaces the entire route chain.
    pub(super) fn resolve_with_trust(
        &self,
        task: TaskType,
        pinned: Option<(ProviderId, &str)>,
    ) -> Result<(RoutedModel, bool)> {
        let state = self.state.read().expect("registry lock poisoned");
        let route = match pinned {
            Some((pid, model_id)) => RouteConfig {
                provider: pid.as_route_name().to_string(),
                model: model_id.to_string(),
                fallback: None,
                reasoning_effort: None,
            },
            None => state.routing.get(&task).cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "no route configured for {task:?}; configure a model provider in Settings"
                )
            })?,
        };
        let pid = ProviderId::from_route_name(&route.provider).ok_or_else(|| {
            anyhow::anyhow!("route {task:?} provider '{}' unknown", route.provider)
        })?;
        let trusted = chain_trusted(&state, &route);
        let model = route.model.clone();
        Ok((resolve_locked(&state, pid, &model, route)?, trusted))
    }

    /// Swap the chat task's route at runtime (the `/model` command). Validates
    /// that the target model exists and that the provider is authenticated,
    /// before committing.
    pub fn set_chat_route(
        &self,
        provider: &str,
        model: &str,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<()> {
        let pid = ProviderId::from_route_name(provider)
            .ok_or_else(|| anyhow::anyhow!("unknown provider '{provider}'"))?;
        let mut state = self.state.write().expect("registry lock poisoned");
        let entry = state
            .providers
            .get(&pid)
            .ok_or_else(|| anyhow::anyhow!("provider {pid} missing from registry"))?;
        if !entry.enabled {
            bail!("provider {pid} is disabled by config");
        }
        if !entry.is_authenticated() {
            if pid.uses_subscription() {
                bail!("provider {pid} is not logged in — run `codex login`");
            }
            bail!(
                "provider {pid} has no API key — set providers.{}.apiKey or export {}",
                pid.as_route_name(),
                pid.api_key_env_var().unwrap_or("the provider API key")
            );
        }
        let catalog_model = state.models.get(&(pid, model.to_string()));
        if catalog_model.is_none() {
            bail!(
                "model {pid}/{model} not in registry — add it under providers.{}.models",
                pid.as_route_name()
            );
        }
        let normalized_effort = if catalog_model.is_some_and(|m| !m.info.capabilities.reasoning) {
            None
        } else {
            reasoning_effort
        };
        let canonical_provider = pid.as_route_name().to_string();
        state.routing.insert(
            TaskType::Chat,
            RouteConfig {
                provider: canonical_provider.clone(),
                model: model.to_string(),
                fallback: None,
                reasoning_effort: normalized_effort,
            },
        );
        state.routing.entry(TaskType::General).or_insert_with(|| RouteConfig {
            provider: canonical_provider.clone(),
            model: model.to_string(),
            fallback: None,
            reasoning_effort: None,
        });
        Ok(())
    }

    pub fn provider(&self, id: ProviderId) -> Option<ProviderEntry> {
        self.state
            .read()
            .expect("registry lock poisoned")
            .providers
            .get(&id)
            .cloned()
    }

    pub fn list_providers(&self) -> Vec<ProviderEntry> {
        let state = self.state.read().expect("registry lock poisoned");
        let mut entries: Vec<_> = state.providers.values().cloned().collect();
        entries.sort_by_key(|e| e.id.as_route_name());
        entries
    }

    pub fn list_models(&self, by: Option<ProviderId>) -> Vec<ResolvedModel> {
        self.state
            .read()
            .expect("registry lock poisoned")
            .models
            .values()
            .filter(|m| by.is_none_or(|p| m.info.provider == p))
            .cloned()
            .collect()
    }

    pub fn get_model(&self, p: ProviderId, m: &str) -> Option<ResolvedModel> {
        self.state
            .read()
            .expect("registry lock poisoned")
            .models
            .get(&(p, m.to_string()))
            .cloned()
    }

    /// Resolve an arbitrary (provider, model) pair into a `RoutedModel`,
    /// without looking at the per-task routing table. Used for fallback
    /// routes that aren't the primary configured task route.
    pub fn resolve_provider_model(&self, pid: ProviderId, model_id: &str) -> Result<RoutedModel> {
        Ok(self.resolve_with_trust(TaskType::Chat, Some((pid, model_id)))?.0)
    }

    /// Current route for a task, if configured. Clones out from under the
    /// read lock.
    pub fn route_for(&self, task: TaskType) -> Option<RouteConfig> {
        self.state
            .read()
            .expect("registry lock poisoned")
            .routing
            .get(&task)
            .cloned()
    }

    /// Explicitly trusted non-chat providers configured under `llm.memoryInference.trustedProviders`.
    pub fn trusted_memory_providers(&self) -> Vec<ProviderId> {
        self.state
            .read()
            .expect("registry lock poisoned")
            .trusted_memory_providers
            .clone()
    }

    /// Whether `task`'s route may carry session content: every provider on its
    /// chain, fallbacks included, is the chat route's provider or one listed
    /// under `llm.memoryInference.trustedProviders`. A task without a route is
    /// not trusted; without a chat route there is nothing to compare against,
    /// and the route is.
    pub fn route_trusted(&self, task: TaskType) -> bool {
        let state = self.state.read().expect("registry lock poisoned");
        state
            .routing
            .get(&task)
            .is_some_and(|route| chain_trusted(&state, route))
    }

    /// [`Self::route_trusted`] for a route that is no task's, such as the
    /// model a harness profile pins.
    pub fn chain_trusted(&self, route: &RouteConfig) -> bool {
        chain_trusted(&self.state.read().expect("registry lock poisoned"), route)
    }
}

/// Whether every provider on `route`'s chain is the chat route's provider or
/// one listed under `llm.memoryInference.trustedProviders`.
fn chain_trusted(state: &RegistryState, route: &RouteConfig) -> bool {
    let Some(chat) = state.routing.get(&TaskType::Chat) else {
        return true;
    };
    let trusted = |provider: &str| {
        provider == chat.provider
            || state
                .trusted_memory_providers
                .iter()
                .any(|p| p.as_route_name() == provider)
    };
    let mut link = Some(route);
    while let Some(route) = link {
        if !trusted(&route.provider) {
            return false;
        }
        link = route.fallback.as_deref();
    }
    true
}

fn resolve_locked(
    state: &RegistryState,
    pid: ProviderId,
    model_id: &str,
    route: RouteConfig,
) -> Result<RoutedModel> {
    let provider = state
        .providers
        .get(&pid)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("provider {pid} missing from registry"))?;
    if !provider.enabled {
        bail!("provider {pid} is disabled by config");
    }
    let model = state
        .models
        .get(&(pid, model_id.to_string()))
        .cloned()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "model {pid}/{model_id} not in registry — add it under providers.{}.models",
                pid.as_route_name()
            )
        })?;
    Ok(RoutedModel { provider, model, route })
}

fn apply_provider_overrides(
    pid: ProviderId,
    pcfg: &LlmProviderConfig,
    models: &mut BTreeMap<(ProviderId, String), ResolvedModel>,
) -> Result<()> {
    for (mid, partial) in &pcfg.models {
        let key = (pid, mid.clone());
        if let Some(existing) = models.get_mut(&key) {
            merge_partial_onto(&mut existing.info, partial);
            existing.source = ModelSource::UserOverride;
        } else {
            let info = build_user_added(pid, mid, partial).map_err(|e| {
                anyhow::anyhow!(
                    "providers.{}.models[{}]: {e} — full ModelInfo required for user-added entries",
                    pid.as_route_name(),
                    mid,
                )
            })?;
            models.insert(
                key,
                ResolvedModel {
                    info,
                    source: ModelSource::UserAdded,
                },
            );
        }
    }
    Ok(())
}

fn apply_provider_filters(
    pid: ProviderId,
    pcfg: &LlmProviderConfig,
    models: &mut BTreeMap<(ProviderId, String), ResolvedModel>,
) {
    if let Some(allow) = &pcfg.whitelist {
        let allow_set: std::collections::HashSet<&str> = allow.iter().map(String::as_str).collect();
        models.retain(|(p, mid), _| *p != pid || allow_set.contains(mid.as_str()));
    }
    if !pcfg.blacklist.is_empty() {
        let deny_set: std::collections::HashSet<&str> =
            pcfg.blacklist.iter().map(String::as_str).collect();
        models.retain(|(p, mid), _| *p != pid || !deny_set.contains(mid.as_str()));
    }
}

fn merge_partial_onto(info: &mut ModelInfo, partial: &PartialModelInfo) {
    if let Some(name) = &partial.name {
        info.name = name.clone();
    }
    if let Some(family) = &partial.family {
        info.family = Some(family.clone());
    }
    if let Some(limit) = &partial.limit {
        if let Some(context) = limit.context {
            info.limit.context = context;
        }
        if let Some(output) = limit.output {
            info.limit.output = output;
        }
        if let Some(input) = limit.input {
            info.limit.input = Some(input);
        }
    }
    if let Some(caps) = &partial.capabilities {
        if let Some(tools) = caps.tools {
            info.capabilities.tools = tools;
        }
        if let Some(reasoning) = caps.reasoning {
            info.capabilities.reasoning = reasoning;
        }
        if let Some(attachment) = caps.attachment {
            info.capabilities.attachment = attachment;
        }
        if let Some(modalities) = &caps.modalities {
            if let Some(input) = &modalities.input {
                info.capabilities.modalities.input = input.clone();
            }
            if let Some(output) = &modalities.output {
                info.capabilities.modalities.output = output.clone();
            }
        }
    }
    if let Some(cost) = &partial.cost {
        info.cost = Some(cost.clone());
    }
}

fn build_user_added(pid: ProviderId, mid: &str, partial: &PartialModelInfo) -> Result<ModelInfo> {
    let limit = partial
        .limit
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("limit is required"))?;
    let context = limit
        .context
        .ok_or_else(|| anyhow::anyhow!("limit.context is required"))?;
    let output = limit
        .output
        .ok_or_else(|| anyhow::anyhow!("limit.output is required"))?;
    let mut info = ModelInfo {
        id: partial.id.clone().unwrap_or_else(|| mid.to_string()),
        provider: pid,
        name: mid.to_string(),
        family: None,
        limit: ModelLimit { context, output, input: None },
        capabilities: Capabilities {
            tools: false,
            reasoning: false,
            attachment: false,
            modalities: Modalities {
                input: vec![Modality::Text],
                output: vec![Modality::Text],
            },
        },
        cost: None,
    };
    merge_partial_onto(&mut info, partial);
    Ok(info)
}

fn resolve_key(
    id: ProviderId,
    pcfg: Option<&LlmProviderConfig>,
) -> (Option<SecretString>, KeySource) {
    if id.uses_subscription() {
        return (
            None,
            if crate::llm::codex::status().chatgpt_logged_in {
                KeySource::Subscription
            } else {
                KeySource::None
            },
        );
    }
    if let Some(key) = pcfg.and_then(|c| c.api_key.as_ref()).filter(|k| !k.is_empty()) {
        return (Some(key.clone()), KeySource::Config);
    }
    if let Some(env_name) = id.api_key_env_var() {
        if let Some(value) = std::env::var(env_name).ok().filter(|v| !v.is_empty()) {
            return (Some(SecretString::from(value)), KeySource::Env(env_name.to_string()));
        }
    }
    (None, KeySource::None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::llm::{PartialModelLimit, RouteConfig};

    fn catalog_sample() -> Vec<ModelInfo> {
        let caps = |img| Capabilities {
            tools: true,
            reasoning: true,
            attachment: true,
            modalities: Modalities {
                input: if img { vec![Modality::Text, Modality::Image] } else { vec![Modality::Text] },
                output: vec![Modality::Text],
            },
        };
        vec![
            ModelInfo {
                id: "claude-sonnet-4-6".into(), provider: ProviderId::Anthropic,
                name: "Claude Sonnet 4.6".into(), family: Some("claude-sonnet".into()),
                limit: ModelLimit { context: 200000, output: 8192, input: None },
                capabilities: caps(true), cost: None,
            },
            ModelInfo {
                id: "gpt-5.2".into(), provider: ProviderId::OpenAi,
                name: "GPT-5.2".into(), family: Some("gpt".into()),
                limit: ModelLimit { context: 400000, output: 128000, input: Some(272000) },
                capabilities: caps(false), cost: None,
            },
        ]
    }

    fn cfg_routed_to(provider: &str, model: &str) -> LlmConfig {
        let routing = [TaskType::Chat, TaskType::General]
            .into_iter()
            .map(|t| (t, RouteConfig { provider: provider.into(), model: model.into(), fallback: None, reasoning_effort: None }))
            .collect();
        LlmConfig { providers: HashMap::new(), routing, enabled_providers: None, disabled_providers: Vec::new(), memory_inference: Default::default() }
    }

    fn empty_cfg() -> LlmConfig {
        LlmConfig { providers: HashMap::new(), routing: HashMap::new(), enabled_providers: None, disabled_providers: Vec::new(), memory_inference: Default::default() }
    }

    #[test]
    fn build_and_validation_rules() {
        let reg = Registry::build(catalog_sample(), &cfg_routed_to("anthropic", "claude-sonnet-4-6")).unwrap();
        let routed = reg.resolve_route(TaskType::Chat).unwrap();
        assert_eq!((routed.model.info.id.as_str(), routed.model.source), ("claude-sonnet-4-6", ModelSource::Catalog));

        assert!(Registry::build(catalog_sample(), &cfg_routed_to("anthropic", "ghost")).unwrap_err().to_string().contains("not in the catalog"));
        assert!(Registry::build(catalog_sample(), &cfg_routed_to("openai", "weird/openai/model")).unwrap_err().to_string().contains("not in the catalog"));

        let mut disabled = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        disabled.disabled_providers.push(ProviderId::Anthropic);
        assert!(Registry::build(catalog_sample(), &disabled).unwrap().resolve_route(TaskType::Chat).unwrap_err().to_string().contains("disabled"));

        let mut blocked = cfg_routed_to("openai", "gpt-5.2");
        blocked.providers.insert("openai".into(), LlmProviderConfig { blacklist: vec!["gpt-5.2".into()], ..Default::default() });
        assert!(Registry::build(catalog_sample(), &blocked).unwrap_err().to_string().contains("not in the catalog"));
    }

    #[test]
    fn overrides_and_user_added_models() {
        let mut cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        let mut pcfg = LlmProviderConfig::default();
        pcfg.models.insert("claude-sonnet-4-6".into(), PartialModelInfo {
            name: Some("Custom".into()),
            limit: Some(PartialModelLimit { context: Some(500000), output: None, input: None }),
            ..Default::default()
        });
        pcfg.models.insert("my-private-claude".into(), PartialModelInfo {
            name: Some("Private".into()),
            limit: Some(PartialModelLimit { context: Some(64000), output: Some(2048), input: None }),
            ..Default::default()
        });
        cfg.providers.insert("anthropic".into(), pcfg);

        let reg = Registry::build(catalog_sample(), &cfg).unwrap();
        let m = reg.get_model(ProviderId::Anthropic, "claude-sonnet-4-6").unwrap();
        assert_eq!((m.source, m.info.name.as_str(), m.info.limit.context, m.info.limit.output), (ModelSource::UserOverride, "Custom", 500000, 8192));
        let added = reg.get_model(ProviderId::Anthropic, "my-private-claude").unwrap();
        assert_eq!((added.source, added.info.limit.context), (ModelSource::UserAdded, 64000));
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn config_key_beats_env_key_and_subscription_authenticates() {
        assert!(ProviderEntry { id: ProviderId::Codex, api_key: None, base_url: None, session_id: None, key_source: KeySource::Subscription, enabled: true, model_count: 1 }.is_authenticated());

        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("ANTHROPIC_API_KEY");
        let mut cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        cfg.providers.insert("anthropic".into(), LlmProviderConfig { api_key: Some(SecretString::from("from-cfg")), ..Default::default() });
        std::env::set_var("ANTHROPIC_API_KEY", "from-env");
        let provider = Registry::build(catalog_sample(), &cfg).unwrap().provider(ProviderId::Anthropic).unwrap();
        assert_eq!((&provider.key_source, provider.api_key.as_ref().unwrap().expose()), (&KeySource::Config, "from-cfg"));
        match prev {
            Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
            None => std::env::remove_var("ANTHROPIC_API_KEY"),
        }
    }

    #[test]
    fn set_chat_route_and_reload_behavior() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_openai = std::env::var_os("OPENAI_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
        let mut cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        cfg.providers.insert("anthropic".into(), LlmProviderConfig { api_key: Some(SecretString::from("k1")), ..Default::default() });
        let reg_no_openai = Registry::build(catalog_sample(), &cfg).unwrap();
        assert!(reg_no_openai.set_chat_route("openai", "gpt-5.2", None).unwrap_err().to_string().contains("no API key"));

        cfg.providers.insert("openai".into(), LlmProviderConfig { api_key: Some(SecretString::from("k2")), ..Default::default() });
        let reg = Registry::build(catalog_sample(), &cfg).unwrap();

        reg.set_chat_route("openai", "gpt-5.2", Some(ReasoningEffort::High)).unwrap();
        let routed = reg.resolve_route(TaskType::Chat).unwrap();
        assert_eq!((routed.model.info.id.as_str(), routed.route.provider.as_str(), routed.route.reasoning_effort), ("gpt-5.2", "openai", Some(ReasoningEffort::High)));
        assert_eq!(reg.resolve_route(TaskType::General).unwrap().model.info.id, "claude-sonnet-4-6");
        assert!(reg.set_chat_route("openai", "ghost", None).unwrap_err().to_string().contains("not in registry"));
        assert_eq!(reg.resolve_route(TaskType::Chat).unwrap().model.info.id, "gpt-5.2");
        assert!(reg.set_chat_route("nope", "x", None).unwrap_err().to_string().contains("unknown provider"));

        let prev = std::env::var_os("ANTHROPIC_API_KEY");
        std::env::remove_var("ANTHROPIC_API_KEY");
        let empty = Registry::build(catalog_sample(), &empty_cfg()).unwrap();
        assert_eq!((empty.generation(), empty.route_for(TaskType::Chat).is_none()), (1, true));
        assert!(empty.reload(catalog_sample(), &cfg_routed_to("anthropic", "nonexistent-model")).is_err());
        assert_eq!(empty.generation(), 1);
        let mut reloaded_cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        reloaded_cfg.providers.insert("anthropic".into(), LlmProviderConfig { api_key: Some(SecretString::from("sk-new")), base_url: Some("https://anthropic.example/v1".into()), ..Default::default() });
        empty.reload(catalog_sample(), &reloaded_cfg).unwrap();
        assert_eq!(empty.generation(), 2);
        assert_eq!(empty.provider(ProviderId::Anthropic).unwrap().base_url.as_deref(), Some("https://anthropic.example/v1"));
        if let Some(v) = prev { std::env::set_var("ANTHROPIC_API_KEY", v); }
        if let Some(v) = prev_openai { std::env::set_var("OPENAI_API_KEY", v); }

        let mut seed_cfg = empty_cfg();
        seed_cfg.providers.insert("anthropic".into(), LlmProviderConfig { api_key: Some(SecretString::from("k1")), ..Default::default() });
        let seeded = Registry::build(catalog_sample(), &seed_cfg).unwrap();
        seeded.set_chat_route("anthropic", "claude-sonnet-4-6", None).unwrap();
        assert_eq!(seeded.resolve_route(TaskType::General).unwrap().model.info.id, "claude-sonnet-4-6");
    }
}
