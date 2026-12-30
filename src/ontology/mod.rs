//! Optional curated knowledge. Only sessions opened after discovery freeze
//! these definitions. The registry never holds the endpoint or its credential.
mod http;
mod tools;
mod transport;

use crate::tools::registry::ToolRegistry;
use miumiu_core::{
    capabilities::{OntologyFault, OntologyStatus},
    FeatureScopeId,
};
use plugin_config::OntologyConfig;
use rmcp::{service::RunningService, RoleClient, ServiceExt};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

type Service = RunningService<RoleClient, ()>;

async fn discover(config: &OntologyConfig) -> Option<(Service, Vec<rmcp::model::Tool>)> {
    let transport = transport::Authenticated::new(config).await?;
    let service = ().serve(transport).await.ok()?;
    let listed = service.peer().list_all_tools_with_max_pages(8).await.ok()?;
    Some((service, listed.items))
}

pub(crate) async fn run(
    config: OntologyConfig,
    registry: Arc<ToolRegistry>,
    status: watch::Sender<OntologyStatus>,
    stop: CancellationToken,
) {
    tokio::select! {
        biased;
        _ = stop.cancelled() => {}
        _ = maintain(config, registry, status) => {}
    }
}

async fn maintain(
    config: OntologyConfig,
    registry: Arc<ToolRegistry>,
    status: watch::Sender<OntologyStatus>,
) {
    const MAX_RETRY_SECS: u64 = 60;
    let mut delay = 1;
    loop {
        if let Ok(Some((service, listed))) =
            timeout(Duration::from_secs(10), discover(&config)).await
        {
            let disconnected = CancellationToken::new();
            let Some(tools) = tools::review(service.peer(), listed, config.drafts, &disconnected)
            else {
                tracing::warn!(
                    "ontology disabled: server schemas differ from reviewed definitions"
                );
                status.send_replace(OntologyStatus::Disabled(OntologyFault::SchemaMismatch));
                return;
            };
            let names = tools.keys().cloned().collect();
            let Ok(_registrations) =
                registry.replace_scoped_set(FeatureScopeId::GLOBAL, &Default::default(), tools)
            else {
                tracing::warn!("ontology disabled: conflicting tool registration");
                status.send_replace(OntologyStatus::Disabled(OntologyFault::Conflict));
                return;
            };
            status.send_replace(OntologyStatus::Ready(names));
            let connected = tokio::time::Instant::now();
            tokio::select! {
                _ = disconnected.cancelled() => {}
                _ = service.waiting() => {}
            }
            // Discovery alone does not establish that a flapping peer recovered.
            if connected.elapsed() >= Duration::from_secs(MAX_RETRY_SECS) {
                delay = 1;
            }
        }
        status.send_replace(OntologyStatus::Retrying);
        tracing::warn!(delay, "ontology unavailable; retrying in background");
        sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(MAX_RETRY_SECS);
    }
}

#[cfg(test)]
pub(crate) mod tests;
