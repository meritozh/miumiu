//! Magpie owns the upstream inventory. Discovery never sends a chat request.
use super::{
    providers::{self, ConnectModel},
    registry::RoutedModel,
};
use miumiu_core::{
    llm::{ModelInfo, ModelLimit, ReasoningEffort, SecretString, Wire},
    model::ModelClient,
};
use plugin_config::{GatewaySource, GatewayUrl, LocateError, Located, MagpieConfig, MagpieLocator};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

#[derive(Clone)]
pub struct Gateway {
    pub url: GatewayUrl,
    pub key: Option<SecretString>,
}

pub enum Endpoint {
    Models,
    Messages,
    Responses,
}
impl Endpoint {
    fn path(&self) -> &'static str {
        match self {
            Self::Models => "/v1/models",
            Self::Messages => "/v1/messages",
            Self::Responses => "/v1/responses",
        }
    }
}

impl Gateway {
    pub fn endpoint(&self, endpoint: Endpoint) -> String {
        format!("{}{}", self.url, endpoint.path())
    }
    pub fn bearer(&self) -> Option<SecretString> {
        self.key.clone().filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayError {
    Unreachable(String),
    Rejected(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Detecting,
    Online,
    Error(GatewayError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayReport {
    pub url: Option<GatewayUrl>,
    pub source: Option<GatewaySource>,
    pub connection: Connection,
    pub models: Vec<ModelInfo>,
}

impl GatewayReport {
    pub fn chat_route(
        &self,
        model: &str,
        effort: Option<ReasoningEffort>,
    ) -> anyhow::Result<miumiu_core::llm::RouteConfig> {
        let info = self
            .models
            .iter()
            .find(|m| m.id == model)
            .ok_or_else(|| anyhow::anyhow!("model unavailable from Magpie"))?;
        Ok(miumiu_core::llm::RouteConfig {
            model: info.id.clone(),
            reasoning_effort: info.effort_for(effort),
        })
    }

    pub fn detecting() -> Self {
        Self {
            url: None,
            source: None,
            connection: Connection::Detecting,
            models: vec![],
        }
    }
    fn invalid(error: LocateError) -> Self {
        Self {
            url: None,
            source: Some(error.source),
            connection: Connection::Error(GatewayError::Failed(error.reason)),
            models: vec![],
        }
    }
    fn discovered(located: Located, result: Result<Vec<ModelInfo>, GatewayError>) -> Self {
        let (connection, models) = match result {
            Ok(models) => (Connection::Online, models),
            Err(error) => (Connection::Error(error), vec![]),
        };
        Self {
            url: Some(located.url),
            source: Some(located.source),
            connection,
            models,
        }
    }
}

async fn discover(gateway: &Gateway) -> Result<Vec<ModelInfo>, GatewayError> {
    use GatewayError::*;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| Failed(e.to_string()))?;
    let mut request = client.get(gateway.endpoint(Endpoint::Models));
    if let Some(key) = gateway.bearer() {
        request = request.bearer_auth(key.expose());
    }
    let response = request
        .send()
        .await
        .map_err(|e| Unreachable(e.to_string()))?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Err(Rejected(status.to_string()));
    }
    if !status.is_success() {
        return Err(Failed(status.to_string()));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| Unreachable(e.to_string()))?;
    let page: Value = serde_json::from_slice(&bytes).map_err(|e| Failed(e.to_string()))?;
    if page["has_more"] == true {
        tracing::warn!("Magpie returned has_more: true, using the first page");
    }
    parse_models(&page).map_err(Failed)
}

fn parse_models(page: &Value) -> Result<Vec<ModelInfo>, String> {
    let data = page["data"]
        .as_array()
        .ok_or("missing Magpie model data array")?;
    let mut models = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (index, entry) in data.iter().enumerate() {
        match parse_model(entry) {
            Some(model) if seen.insert(model.id.clone()) => models.push(model),
            _ => tracing::debug!(index, "ignoring unusable or duplicate Magpie model"),
        }
    }
    Ok(models)
}

fn parse_model(entry: &Value) -> Option<ModelInfo> {
    let text = |field: &str| {
        entry[field]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let id = text("id")?;
    if let Some(inputs) = entry["modalities"].get("input") {
        if !inputs.as_array()?.iter().any(|v| v == "text") {
            return None;
        }
    }
    if entry["tool_call"] == false {
        return None;
    }
    let limit = |field: &str| u32::try_from(entry[field].as_u64()?).ok();
    let context = limit("context_length").or_else(|| limit("context_window"))?;
    if context < 2048 {
        return None;
    }
    let endpoints = entry["native_endpoints"].as_array()?;
    let offers = |endpoint: Endpoint| endpoints.iter().any(|v| v == endpoint.path());
    let wire = if offers(Endpoint::Messages) {
        Wire::Messages
    } else if offers(Endpoint::Responses) {
        Wire::Responses
    } else {
        return None;
    };
    let mut reasoning: Vec<ReasoningEffort> = vec![];
    if entry["reasoning"] == true {
        reasoning.extend(
            entry["reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| serde_json::from_value::<ReasoningEffort>(v.clone()).ok()),
        );
        reasoning.sort_unstable();
        reasoning.dedup();
    }
    Some(ModelInfo {
        id: id.to_owned(),
        name: text("display_name")
            .or_else(|| text("name"))
            .unwrap_or(id)
            .to_owned(),
        owner: text("owned_by").unwrap_or(id).to_owned(),
        wire,
        limit: ModelLimit {
            context,
            output: limit("max_output_tokens").unwrap_or(0),
            input: limit("max_input_tokens"),
        },
        reasoning,
    })
}

#[derive(Clone)]
pub struct Upstream {
    locator: MagpieLocator,
    connect: ConnectModel,
    #[cfg(test)]
    fixed: Option<Vec<ModelInfo>>,
}

impl Upstream {
    pub fn magpie() -> Self {
        Self {
            locator: MagpieLocator::from_environment(),
            connect: Arc::new(providers::connect),
            #[cfg(test)]
            fixed: None,
        }
    }

    #[cfg(test)]
    pub fn fixed(models: Vec<ModelInfo>, connect: ConnectModel) -> Self {
        Self {
            locator: MagpieLocator::new(Some("127.0.0.1:1".into()), None),
            connect,
            fixed: Some(models),
        }
    }

    #[cfg(test)]
    pub fn seed(&self, registry: &super::registry::Registry) {
        if let Some(models) = &self.fixed {
            let (epoch, config) = registry.begin_refresh();
            let located = self.locator.locate(config.base_url.as_ref()).unwrap();
            registry.publish(
                epoch,
                GatewayReport::discovered(located, Ok(models.clone())),
            );
        }
    }

    pub async fn probe(&self, config: &MagpieConfig) -> GatewayReport {
        let located = match self.locator.locate(config.base_url.as_ref()) {
            Ok(located) => located,
            Err(error) => return GatewayReport::invalid(error),
        };
        #[cfg(test)]
        if let Some(models) = &self.fixed {
            return GatewayReport::discovered(located, Ok(models.clone()));
        }
        let gateway = Gateway {
            url: located.url.clone(),
            key: config.api_key.clone(),
        };
        GatewayReport::discovered(located, discover(&gateway).await)
    }

    pub fn connect(&self, routed: &RoutedModel) -> anyhow::Result<Arc<dyn ModelClient>> {
        (self.connect)(routed)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn fixtures() -> Vec<ModelInfo> {
    parse_models(&serde_json::from_str(include_str!("magpie/models.json")).unwrap()).unwrap()
}

#[cfg(test)]
pub(crate) fn fixture_model(id: &str, owner: &str) -> ModelInfo {
    ModelInfo {
        id: id.into(),
        name: id.into(),
        owner: owner.into(),
        wire: Wire::Responses,
        limit: ModelLimit {
            context: 128000,
            output: 4096,
            input: None,
        },
        reasoning: vec![ReasoningEffort::High],
    }
}
