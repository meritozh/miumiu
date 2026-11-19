//! ChatGPT-subscription provider using Rig's direct Responses transport.

use anyhow::Result;
use rig_core::client::CompletionClient;
use rig_core::providers::chatgpt;

fn build_client(routed: &RoutedModel<'_>) -> Result<chatgpt::Client> {
    let credentials = codex::credentials()?;
    let access_token = credentials.access_token().to_string();
    let account_id = credentials.account_id().map(str::to_owned);
    let mut builder = chatgpt::Client::builder()
        .api_key(chatgpt::ChatGPTAuth::AccessToken {
            access_token,
            account_id,
        })
        .default_instructions("")
        .originator("miumiu")
        .user_agent(format!("miumiu/{}", env!("CARGO_PKG_VERSION")));
    if let Some(base) = routed.provider.base_url.as_deref() {
        builder = builder.base_url(base);
    }
    builder
        .build()
        .map_err(|error| anyhow::anyhow!("failed to build Codex Responses client: {error}"))
}

use miumiu_contracts::llm::ProviderId;
use miumiu_contracts::model::{ProviderModel, RoutedModel};
use plugin_config::codex;

pub struct CodexAdapter;
impl ProviderModel for CodexAdapter {
    type Model = <chatgpt::Client as CompletionClient>::CompletionModel;
    const ID: ProviderId = ProviderId::Codex;
    fn model(&self, route: &RoutedModel<'_>, _key: &str) -> Result<Self::Model> {
        Ok(build_client(route)?.completion_model(&route.route.model))
    }
}
