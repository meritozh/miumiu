//! Routes, inventory and memory trust are read together under one lock.
use super::magpie::{Connection, Gateway, GatewayError, GatewayReport};
use anyhow::{Context, Result};
use miumiu_core::llm::{LlmConfig, ModelInfo, ReasoningEffort, RouteConfig, TaskType};
use plugin_config::MagpieConfig;
use std::{collections::HashMap, sync::RwLock};

pub struct RoutedModel {
    pub gateway: Gateway,
    pub model: ModelInfo,
    pub route: RouteConfig,
}

pub struct Registry {
    state: RwLock<State>,
}

struct State {
    epoch: u64,
    configured: MagpieConfig,
    report: GatewayReport,
    routing: HashMap<TaskType, RouteConfig>,
    trusted_owners: Vec<String>,
}

impl State {
    fn model(&self, id: &str) -> Option<&ModelInfo> {
        self.report.models.iter().find(|m| m.id == id)
    }

    fn trusted(&self, model: &ModelInfo) -> bool {
        self.routing
            .get(&TaskType::Chat)
            .and_then(|r| self.model(&r.model))
            .is_some_and(|chat| chat.owner == model.owner)
            || self.trusted_owners.contains(&model.owner)
    }

    fn resolve(&self, route: RouteConfig) -> Result<(RoutedModel, bool)> {
        let model = self
            .model(&route.model)
            .with_context(|| format!("model '{}' unavailable from Magpie", route.model))?;
        let gateway = Gateway {
            url: self
                .report
                .url
                .clone()
                .context("Magpie address unavailable")?,
            key: self.configured.api_key.clone(),
        };
        Ok((
            RoutedModel {
                gateway,
                model: model.clone(),
                route,
            },
            self.trusted(model),
        ))
    }
}

impl Registry {
    pub fn new(llm: &LlmConfig, configured: &MagpieConfig) -> Self {
        Self {
            state: RwLock::new(State {
                epoch: 0,
                configured: configured.clone(),
                report: GatewayReport::detecting(),
                routing: llm.routing.clone(),
                trusted_owners: llm.memory_inference.trusted_owners.clone(),
            }),
        }
    }

    pub fn reload(&self, llm: &LlmConfig, configured: &MagpieConfig, preserve_live_route: bool) {
        let mut state = self.state.write().expect("registry lock poisoned");
        state.epoch = state.epoch.wrapping_add(1);
        if state.configured != *configured {
            state.configured = configured.clone();
            state.report = GatewayReport::detecting();
        }
        let mut routing = llm.routing.clone();
        if preserve_live_route {
            if let Some(chat) = state.routing.get(&TaskType::Chat) {
                routing.insert(TaskType::Chat, chat.clone());
            }
            if let Some(general) = state.routing.get(&TaskType::General) {
                routing
                    .entry(TaskType::General)
                    .or_insert_with(|| general.clone());
            }
        }
        state.routing = routing;
        state.trusted_owners = llm.memory_inference.trusted_owners.clone();
    }

    pub fn configured(&self) -> MagpieConfig {
        self.state
            .read()
            .expect("registry lock poisoned")
            .configured
            .clone()
    }

    /// A newer request or a configuration reload supersedes pending discovery.
    pub(super) fn begin_refresh(&self) -> (u64, MagpieConfig) {
        let mut state = self.state.write().expect("registry lock poisoned");
        state.epoch = state.epoch.wrapping_add(1);
        (state.epoch, state.configured.clone())
    }

    pub(super) fn publish(&self, epoch: u64, mut report: GatewayReport) -> bool {
        let mut state = self.state.write().expect("registry lock poisoned");
        if state.epoch != epoch {
            return false;
        }
        if matches!(
            report.connection,
            Connection::Error(GatewayError::Unreachable(_) | GatewayError::Failed(_))
        ) && report.url.is_some()
            && report.url == state.report.url
        {
            report.models.clone_from(&state.report.models);
        }
        if state.report == report {
            return false;
        }
        state.report = report;
        true
    }

    pub fn status(&self) -> GatewayReport {
        self.state
            .read()
            .expect("registry lock poisoned")
            .report
            .clone()
    }

    pub fn resolve(&self, task: TaskType) -> Result<(RoutedModel, bool)> {
        let state = self.state.read().expect("registry lock poisoned");
        let route = state.routing.get(&task).with_context(|| {
            format!("no route configured for {task:?}, choose a model in Settings")
        })?;
        state.resolve(route.clone())
    }

    pub fn resolve_pinned(&self, route: &RouteConfig) -> Result<(RoutedModel, bool)> {
        let state = self.state.read().expect("registry lock poisoned");
        let normalized = state
            .report
            .chat_route(&route.model, route.reasoning_effort)?;
        state.resolve(normalized)
    }

    pub fn chat_route(&self, model: &str, effort: Option<ReasoningEffort>) -> Result<RouteConfig> {
        self.state
            .read()
            .expect("registry lock poisoned")
            .report
            .chat_route(model, effort)
    }

    pub fn set_chat_route(
        &self,
        model: &str,
        effort: Option<ReasoningEffort>,
    ) -> Result<RouteConfig> {
        let mut state = self.state.write().expect("registry lock poisoned");
        let route = state.report.chat_route(model, effort)?;
        state
            .routing
            .entry(TaskType::General)
            .or_insert_with(|| RouteConfig {
                model: route.model.clone(),
                reasoning_effort: None,
            });
        state.routing.insert(TaskType::Chat, route.clone());
        Ok(route)
    }

    pub fn route_for(&self, task: TaskType) -> Option<RouteConfig> {
        self.state
            .read()
            .expect("registry lock poisoned")
            .routing
            .get(&task)
            .cloned()
    }

    pub fn route_trusted(&self, task: TaskType) -> bool {
        let state = self.state.read().expect("registry lock poisoned");
        state
            .routing
            .get(&task)
            .and_then(|route| state.model(&route.model))
            .is_some_and(|model| state.trusted(model))
    }
}

#[cfg(test)]
mod tests {
    use super::super::magpie::GatewayError;
    use super::*;
    use plugin_config::{GatewaySource, GatewayUrl};

    fn online(addr: &str) -> GatewayReport {
        GatewayReport {
            url: Some(GatewayUrl::parse(addr).unwrap()),
            source: Some(GatewaySource::Environment),
            connection: Connection::Online,
            models: super::super::magpie::fixtures(),
        }
    }
    #[test]
    fn refresh_never_carries_inventory_between_destinations_or_credentials() {
        let reg = Registry::new(&LlmConfig::default(), &MagpieConfig::default());
        let update = |report| reg.publish(reg.begin_refresh().0, report);
        let first = online("localhost:2");
        let stale = reg.begin_refresh().0;
        assert!(update(first.clone()));
        assert!(!update(first.clone()));
        assert!(!reg.publish(stale, online("localhost:3")));
        let mut offline = first.clone();
        offline.connection = Connection::Error(GatewayError::Unreachable("offline".into()));
        offline.models.clear();
        assert!(update(offline.clone()));
        assert_eq!(reg.status().models, first.models);
        let mut rejected = first.clone();
        rejected.connection = Connection::Error(GatewayError::Rejected("HTTP 401".into()));
        rejected.models.clear();
        assert!(update(rejected));
        assert!(reg.status().models.is_empty());
        assert!(update(first.clone()));
        offline.url = online("localhost:3").url;
        assert!(update(offline));
        assert!(reg.status().models.is_empty());
        assert!(update(first.clone()));
        let stale = reg.begin_refresh().0;
        reg.reload(
            &LlmConfig::default(),
            &MagpieConfig {
                api_key: Some("new".into()),
                base_url: None,
            },
            false,
        );
        assert!(!reg.publish(stale, first));
        assert_eq!(reg.status(), GatewayReport::detecting());
    }

    #[test]
    fn selection_is_validated_and_seeds_only_missing_routes() {
        let reg = Registry::new(&LlmConfig::default(), &MagpieConfig::default());
        assert!(reg.set_chat_route("unknown", None).is_err());
        reg.publish(reg.begin_refresh().0, online("localhost:2"));
        let first = reg
            .set_chat_route("codex/gpt-6.3-astra", Some(ReasoningEffort::Max))
            .unwrap();
        assert_eq!(first.reasoning_effort, Some(ReasoningEffort::XHigh));
        assert_eq!(
            reg.set_chat_route("claude/sonnet", Some(ReasoningEffort::High))
                .unwrap()
                .reasoning_effort,
            None
        );
        assert_eq!(reg.route_for(TaskType::General).unwrap().model, first.model);
        assert!(!reg.route_trusted(TaskType::General));
    }
}
