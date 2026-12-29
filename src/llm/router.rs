//! The kernel advances a turn. A failed request is never replayed here.
mod session;
use super::{
    magpie::{GatewayReport, Upstream},
    registry::Registry,
    types::{AssistantMessage, ChatRequest},
};
use miumiu_core::model::ModelRequest;
pub use session::{binding, Binding};
use std::sync::Arc;

pub struct LlmRouter {
    registry: Arc<Registry>,
    upstream: Upstream,
    // Keep a periodic tick from superseding an explicit refresh mid-flight.
    refresh: tokio::sync::Mutex<()>,
}

impl LlmRouter {
    pub fn new(registry: Arc<Registry>, upstream: Upstream) -> Self {
        #[cfg(test)]
        upstream.seed(&registry);
        Self {
            registry,
            upstream,
            refresh: tokio::sync::Mutex::new(()),
        }
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    pub async fn probe(&self, config: &plugin_config::MagpieConfig) -> GatewayReport {
        self.upstream.probe(config).await
    }

    pub async fn refresh_models(&self) -> (GatewayReport, bool) {
        let _refresh = self.refresh.lock().await;
        let (epoch, config) = self.registry.begin_refresh();
        let report = self.probe(&config).await;
        let changed = self.registry.publish(epoch, report);
        (self.registry.status(), changed)
    }

    pub(crate) async fn trusted_completion(
        &self,
        request: ChatRequest,
    ) -> anyhow::Result<Option<AssistantMessage>> {
        let (route, trusted) = self.registry.resolve(request.task_type)?;
        if !trusted {
            return Ok(None);
        }
        let client = self.upstream.connect(&route)?;
        let request = ModelRequest::from_chat_request(&request, &route.model, &route.route)?;
        Ok(Some(
            client.complete(request).await?.into_assistant_message(),
        ))
    }
}
