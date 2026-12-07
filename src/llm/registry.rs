//! Runtime registry: layers user config over the catalog and resolves API
//! keys from config/env. The router asks the registry for routes; the TUI
//! asks for provider summaries.

use std::collections::{BTreeMap, HashMap};
use std::sync::RwLock;

use anyhow::{bail, Result};

use miumiu_contracts::llm::{
    Capabilities, Cost, LlmConfig, LlmProviderConfig, Modalities, Modality, ModelInfo, ModelLimit,
    ModelStatus, PartialCapabilities, PartialModalities, PartialModelInfo, ProviderId,
    ReasoningEffort, RouteConfig, SecretString, TaskType,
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

        cfg.validate_endpoints().map_err(anyhow::Error::msg)?;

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
            let pcfg = cfg.providers.get(id.as_route_name()).or_else(|| match id {
                ProviderId::Custom => cfg.providers.get("openai-responses"),
                ProviderId::ZAiAnthropic => cfg.providers.get("zai_anthropic"),
                _ => None,
            });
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
        //    that exists in the registry (or, for openrouter, is permissively
        //    allowed since openrouter is a meta-provider with too many SKUs
        //    to inventory).
        for (task, route) in &cfg.routing {
            let Some(pid) = ProviderId::from_route_name(&route.provider) else {
                bail!(
                    "routing.{task:?} points at unknown provider '{}'",
                    route.provider
                );
            };
            let key = (pid, route.model.clone());
            if !models.contains_key(&key) && pid != ProviderId::OpenRouter {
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
        let state = self.state.read().expect("registry lock poisoned");
        let route = state
            .routing
            .get(&task)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no route configured for {task:?}; configure a model provider in Settings"
                )
            })?;
        let pid = ProviderId::from_route_name(&route.provider).ok_or_else(|| {
            anyhow::anyhow!("route {task:?} provider '{}' unknown", route.provider)
        })?;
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
            .get(&(pid, route.model.clone()))
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "model {pid}/{} not in registry — add it under providers.{}.models",
                    route.model,
                    pid.as_route_name()
                )
            })?;
        Ok(RoutedModel {
            provider,
            model,
            route,
        })
    }

    /// Swap the chat task's route at runtime (the `/model` command). Validates
    /// that the target model exists (or the provider is OpenRouter, which is
    /// permissive) and that the provider is authenticated, before committing.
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
        if catalog_model.is_none() && pid != ProviderId::OpenRouter {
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
        for task in [
            TaskType::MemoryDream,
            TaskType::MemoryLawyer,
            TaskType::General,
        ] {
            state.routing.entry(task).or_insert_with(|| RouteConfig {
                provider: canonical_provider.clone(),
                model: model.to_string(),
                fallback: None,
                reasoning_effort: None,
            });
        }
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
        let state = self.state.read().expect("registry lock poisoned");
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
        Ok(RoutedModel {
            provider,
            model,
            route: RouteConfig {
                provider: pid.as_route_name().to_string(),
                model: model_id.to_string(),
                fallback: None,
                reasoning_effort: None,
            },
        })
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
    if let Some(status) = partial.status {
        info.status = status;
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
    let caps = partial.capabilities.clone().unwrap_or(PartialCapabilities {
        tools: Some(false),
        reasoning: Some(false),
        attachment: Some(false),
        modalities: Some(PartialModalities {
            input: Some(vec![Modality::Text]),
            output: Some(vec![Modality::Text]),
        }),
    });
    Ok(ModelInfo {
        id: partial.id.clone().unwrap_or_else(|| mid.to_string()),
        provider: pid,
        name: partial.name.clone().unwrap_or_else(|| mid.to_string()),
        family: partial.family.clone(),
        limit: ModelLimit {
            context,
            output,
            input: limit.input,
        },
        capabilities: Capabilities {
            tools: caps.tools.unwrap_or(false),
            reasoning: caps.reasoning.unwrap_or(false),
            attachment: caps.attachment.unwrap_or(false),
            modalities: caps
                .modalities
                .as_ref()
                .map(|m| Modalities {
                    input: m.input.clone().unwrap_or_else(|| vec![Modality::Text]),
                    output: m.output.clone().unwrap_or_else(|| vec![Modality::Text]),
                })
                .unwrap_or_else(|| Modalities {
                    input: vec![Modality::Text],
                    output: vec![Modality::Text],
                }),
        },
        cost: partial.cost.clone(),
        status: partial.status.unwrap_or(ModelStatus::Active),
    })
}

fn resolve_key(
    id: ProviderId,
    pcfg: Option<&LlmProviderConfig>,
) -> (Option<SecretString>, KeySource) {
    if id.uses_subscription() {
        return if crate::llm::codex::status().chatgpt_logged_in {
            (None, KeySource::Subscription)
        } else {
            (None, KeySource::None)
        };
    }
    if let Some(key) = pcfg.and_then(|c| c.api_key.as_ref()) {
        if !key.is_empty() {
            return (Some(key.clone()), KeySource::Config);
        }
    }
    let Some(env_name) = id.api_key_env_var() else {
        return (None, KeySource::None);
    };
    if let Ok(value) = std::env::var(env_name) {
        if !value.is_empty() {
            return (
                Some(SecretString::from(value)),
                KeySource::Env(env_name.to_string()),
            );
        }
    }
    // Provider-specific alias env vars (e.g. SUPER_RELAY_API_KEY for custom).
    for alias in id.api_key_env_var_aliases() {
        if let Ok(value) = std::env::var(alias) {
            if !value.is_empty() {
                return (
                    Some(SecretString::from(value)),
                    KeySource::Env((*alias).to_string()),
                );
            }
        }
    }
    (None, KeySource::None)
}

// Silence unused-import warning when both types-side and registry-side
// `Cost` symbols come through (they're identical re-exports).
#[allow(dead_code)]
fn _refs(_c: Cost) {}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_contracts::llm::{LlmProviderConfig, PartialModelLimit, RouteConfig};
    use std::collections::HashMap;

    fn catalog_sample() -> Vec<ModelInfo> {
        vec![
            ModelInfo {
                id: "claude-sonnet-4-6".into(),
                provider: ProviderId::Anthropic,
                name: "Claude Sonnet 4.6".into(),
                family: Some("claude-sonnet".into()),
                limit: ModelLimit {
                    context: 200000,
                    output: 8192,
                    input: None,
                },
                capabilities: Capabilities {
                    tools: true,
                    reasoning: true,
                    attachment: true,
                    modalities: Modalities {
                        input: vec![Modality::Text, Modality::Image],
                        output: vec![Modality::Text],
                    },
                },
                cost: None,
                status: ModelStatus::Active,
            },
            ModelInfo {
                id: "gpt-5.2".into(),
                provider: ProviderId::OpenAi,
                name: "GPT-5.2".into(),
                family: Some("gpt".into()),
                limit: ModelLimit {
                    context: 400000,
                    output: 128000,
                    input: Some(272000),
                },
                capabilities: Capabilities {
                    tools: true,
                    reasoning: true,
                    attachment: true,
                    modalities: Modalities {
                        input: vec![Modality::Text],
                        output: vec![Modality::Text],
                    },
                },
                cost: None,
                status: ModelStatus::Active,
            },
        ]
    }

    fn cfg_routed_to(provider: &str, model: &str) -> LlmConfig {
        let mut routing = HashMap::new();
        for task in [
            TaskType::Chat,
            TaskType::MemoryDream,
            TaskType::MemoryLawyer,
            TaskType::General,
        ] {
            routing.insert(
                task,
                RouteConfig {
                    provider: provider.into(),
                    model: model.into(),
                    fallback: None,
                    reasoning_effort: None,
                },
            );
        }
        LlmConfig {
            providers: HashMap::new(),
            routing,
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        }
    }

    #[test]
    fn build_catalog_only_succeeds_when_routing_matches() {
        let registry = Registry::build(
            catalog_sample(),
            &cfg_routed_to("anthropic", "claude-sonnet-4-6"),
        )
        .unwrap();
        let routed = registry.resolve_route(TaskType::Chat).unwrap();
        assert_eq!(routed.model.info.id, "claude-sonnet-4-6");
        assert_eq!(routed.model.source, ModelSource::Catalog);
    }

    #[test]
    fn build_rejects_route_to_unknown_first_class_model() {
        let err =
            Registry::build(catalog_sample(), &cfg_routed_to("anthropic", "ghost")).unwrap_err();
        assert!(err.to_string().contains("not in the catalog"));
    }

    #[test]
    fn build_allows_unknown_openrouter_models_permissively() {
        let registry = Registry::build(
            catalog_sample(),
            &cfg_routed_to("openrouter", "weird/openrouter/model"),
        )
        .unwrap();
        // resolve_route still fails because the model isn't in the catalog,
        // but build itself doesn't reject — leaving the failure to first use.
        assert!(registry.resolve_route(TaskType::Chat).is_err());
    }

    #[test]
    fn user_override_deep_merges_onto_catalog_entry() {
        let mut cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        let mut pcfg = LlmProviderConfig::default();
        pcfg.models.insert(
            "claude-sonnet-4-6".into(),
            PartialModelInfo {
                name: Some("Custom".into()),
                limit: Some(PartialModelLimit {
                    context: Some(500000),
                    output: None,
                    input: None,
                }),
                ..Default::default()
            },
        );
        cfg.providers.insert("anthropic".into(), pcfg);

        let registry = Registry::build(catalog_sample(), &cfg).unwrap();
        let model = registry
            .get_model(ProviderId::Anthropic, "claude-sonnet-4-6")
            .unwrap();
        assert_eq!(model.source, ModelSource::UserOverride);
        assert_eq!(model.info.name, "Custom");
        assert_eq!(model.info.limit.context, 500000);
        assert_eq!(model.info.limit.output, 8192); // unchanged
    }

    #[test]
    fn user_added_inserts_new_entry_when_id_missing() {
        let mut cfg = cfg_routed_to("anthropic", "my-private-claude");
        let mut pcfg = LlmProviderConfig::default();
        pcfg.models.insert(
            "my-private-claude".into(),
            PartialModelInfo {
                name: Some("Private".into()),
                limit: Some(PartialModelLimit {
                    context: Some(64000),
                    output: Some(2048),
                    input: None,
                }),
                ..Default::default()
            },
        );
        cfg.providers.insert("anthropic".into(), pcfg);

        let registry = Registry::build(catalog_sample(), &cfg).unwrap();
        let model = registry
            .get_model(ProviderId::Anthropic, "my-private-claude")
            .unwrap();
        assert_eq!(model.source, ModelSource::UserAdded);
        assert_eq!(model.info.limit.context, 64000);
    }

    #[test]
    fn disabled_provider_is_not_routable() {
        let mut cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        cfg.disabled_providers.push(ProviderId::Anthropic);
        let registry = Registry::build(catalog_sample(), &cfg).unwrap();
        let err = registry.resolve_route(TaskType::Chat).unwrap_err();
        assert!(err.to_string().contains("disabled"));
    }

    #[test]
    fn subscription_source_counts_as_authenticated() {
        let entry = ProviderEntry {
            id: ProviderId::Codex,
            api_key: None,
            base_url: None,
            session_id: None,
            key_source: KeySource::Subscription,
            enabled: true,
            model_count: 1,
        };
        assert!(entry.is_authenticated());
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn config_key_beats_env_key() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("ANTHROPIC_API_KEY");
        let mut cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        let pcfg = LlmProviderConfig {
            api_key: Some(SecretString::from("from-cfg")),
            ..Default::default()
        };
        cfg.providers.insert("anthropic".into(), pcfg);
        // Even with env var set, config wins.
        std::env::set_var("ANTHROPIC_API_KEY", "from-env");

        let registry = Registry::build(catalog_sample(), &cfg).unwrap();
        let provider = registry.provider(ProviderId::Anthropic).unwrap();
        assert_eq!(provider.key_source, KeySource::Config);
        assert_eq!(provider.api_key.as_ref().unwrap().expose(), "from-cfg");

        match prev {
            Some(v) => std::env::set_var("ANTHROPIC_API_KEY", v),
            None => std::env::remove_var("ANTHROPIC_API_KEY"),
        }
    }

    #[test]
    fn blacklist_drops_model() {
        let mut cfg = cfg_routed_to("openai", "gpt-5.2");
        let pcfg = LlmProviderConfig {
            blacklist: vec!["gpt-5.2".into()],
            ..Default::default()
        };
        cfg.providers.insert("openai".into(), pcfg);
        let err = Registry::build(catalog_sample(), &cfg).unwrap_err();
        assert!(err.to_string().contains("not in the catalog"));
    }

    /// Build a registry where both anthropic and openai carry config keys, so
    /// `set_chat_route` can validate a switch between them.
    fn keyed_registry() -> Registry {
        let mut cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        cfg.providers.insert(
            "anthropic".into(),
            LlmProviderConfig {
                api_key: Some(SecretString::from("k1")),
                ..Default::default()
            },
        );
        cfg.providers.insert(
            "openai".into(),
            LlmProviderConfig {
                api_key: Some(SecretString::from("k2")),
                ..Default::default()
            },
        );
        Registry::build(catalog_sample(), &cfg).unwrap()
    }

    #[test]
    fn set_chat_route_swaps_and_resolve_reflects_it() {
        let registry = keyed_registry();
        assert_eq!(
            registry
                .resolve_route(TaskType::Chat)
                .unwrap()
                .model
                .info
                .id,
            "claude-sonnet-4-6"
        );

        registry
            .set_chat_route("openai", "gpt-5.2", Some(ReasoningEffort::High))
            .unwrap();

        let routed = registry.resolve_route(TaskType::Chat).unwrap();
        assert_eq!(routed.model.info.id, "gpt-5.2");
        assert_eq!(routed.route.provider, "openai");
        assert_eq!(routed.route.reasoning_effort, Some(ReasoningEffort::High));
        // Non-chat tasks are unaffected by a chat-route swap.
        assert_eq!(
            registry
                .resolve_route(TaskType::General)
                .unwrap()
                .model
                .info
                .id,
            "claude-sonnet-4-6"
        );
    }

    #[test]
    fn set_chat_route_rejects_unknown_model() {
        let registry = keyed_registry();
        let err = registry
            .set_chat_route("anthropic", "ghost", None)
            .unwrap_err();
        assert!(err.to_string().contains("not in registry"));
        // Original route is untouched on failure.
        assert_eq!(
            registry
                .resolve_route(TaskType::Chat)
                .unwrap()
                .model
                .info
                .id,
            "claude-sonnet-4-6"
        );
    }

    #[test]
    fn set_chat_route_rejects_keyless_provider() {
        std::env::remove_var("DEEPSEEK_API_KEY");
        let registry = keyed_registry(); // deepseek has no key here
        let err = registry
            .set_chat_route("deepseek", "deepseek-chat", None)
            .unwrap_err();
        assert!(err.to_string().contains("no API key"));
    }

    #[test]
    fn set_chat_route_rejects_unknown_provider() {
        let registry = keyed_registry();
        let err = registry.set_chat_route("nope", "x", None).unwrap_err();
        assert!(err.to_string().contains("unknown provider"));
    }

    #[test]
    fn build_allows_empty_routing() {
        let cfg = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::new(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        let registry = Registry::build(catalog_sample(), &cfg).unwrap();
        assert_eq!(registry.generation(), 1);
        assert!(registry.route_for(TaskType::Chat).is_none());
        let err = registry.resolve_route(TaskType::Chat).unwrap_err();
        assert!(err.to_string().contains("configure a model provider"));
        assert_eq!(registry.list_models(None).len(), 2);
    }

    #[test]
    fn set_chat_route_initializes_missing_background_routes_when_routing_was_empty() {
        let mut cfg = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::new(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        cfg.providers.insert(
            "anthropic".into(),
            LlmProviderConfig {
                api_key: Some(SecretString::from("k1")),
                ..Default::default()
            },
        );
        let registry = Registry::build(catalog_sample(), &cfg).unwrap();
        assert!(registry.route_for(TaskType::Chat).is_none());
        assert!(registry.route_for(TaskType::General).is_none());

        registry
            .set_chat_route("anthropic", "claude-sonnet-4-6", Some(ReasoningEffort::High))
            .unwrap();

        for task in [
            TaskType::Chat,
            TaskType::General,
            TaskType::MemoryDream,
            TaskType::MemoryLawyer,
        ] {
            let routed = registry.resolve_route(task).unwrap();
            assert_eq!(routed.model.info.provider, ProviderId::Anthropic);
            assert_eq!(routed.model.info.id, "claude-sonnet-4-6");
        }
    }

    #[test]
    fn reload_updates_credentials_routes_and_generation_atomically() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var_os("ANTHROPIC_API_KEY");
        std::env::remove_var("ANTHROPIC_API_KEY");

        let empty_cfg = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::new(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        let registry = Registry::build(catalog_sample(), &empty_cfg).unwrap();
        assert_eq!(registry.generation(), 1);
        assert!(!registry
            .provider(ProviderId::Anthropic)
            .unwrap()
            .is_authenticated());

        // Failed reload preserves prior state and generation.
        let invalid_cfg = cfg_routed_to("anthropic", "nonexistent-model");
        assert!(registry.reload(catalog_sample(), &invalid_cfg).is_err());
        assert_eq!(registry.generation(), 1);
        assert!(registry.route_for(TaskType::Chat).is_none());

        // Valid reload swaps credentials, routes, and bumps generation.
        let mut next_cfg = cfg_routed_to("anthropic", "claude-sonnet-4-6");
        next_cfg.providers.insert(
            "anthropic".into(),
            LlmProviderConfig {
                api_key: Some(SecretString::from("sk-new")),
                base_url: Some("https://anthropic.example/v1".into()),
                ..Default::default()
            },
        );
        registry.reload(catalog_sample(), &next_cfg).unwrap();
        assert_eq!(registry.generation(), 2);
        let entry = registry.provider(ProviderId::Anthropic).unwrap();
        assert!(entry.is_authenticated());
        assert_eq!(entry.key_source, KeySource::Config);
        assert_eq!(
            entry.base_url.as_deref(),
            Some("https://anthropic.example/v1")
        );
        let routed = registry.resolve_route(TaskType::Chat).unwrap();
        assert_eq!(routed.model.info.id, "claude-sonnet-4-6");

        if let Some(v) = prev {
            std::env::set_var("ANTHROPIC_API_KEY", v);
        }
    }
}
