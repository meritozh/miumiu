use crate::runtime::config::EmbeddingsConfig;
use mmdb::core::Error;
use mmdb::{
    ClientFuture, EmbeddingClient, EmbeddingDistance, EmbeddingInput, EmbeddingOutput,
    EmbeddingProfile, SupportedContent,
};
use rig_core::client::EmbeddingsClient;
use rig_core::embeddings::{Embedding, EmbeddingError, EmbeddingModel};
use rig_core::providers::openai;
use std::sync::Arc;

pub const CLIENT_ID: &str = "miumiu_embeddings";

pub struct EmbeddingService {
    model: Option<Arc<dyn DynEmbeddingModel>>,
    config: EmbeddingsConfig,
}

trait DynEmbeddingModel: Send + Sync {
    fn embed_text<'a>(
        &'a self,
        text: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Embedding, EmbeddingError>> + Send + 'a>,
    >;
    fn ndims(&self) -> usize;
}

struct OpenAiCompatEmbedding {
    inner: openai::GenericEmbeddingModel<openai::OpenAICompletionsExt>,
}

impl DynEmbeddingModel for OpenAiCompatEmbedding {
    fn embed_text<'a>(
        &'a self,
        text: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Embedding, EmbeddingError>> + Send + 'a>,
    > {
        Box::pin(async move { self.inner.embed_text(text).await })
    }

    fn ndims(&self) -> usize {
        self.inner.ndims()
    }
}

impl EmbeddingService {
    pub async fn new(config: EmbeddingsConfig) -> anyhow::Result<Self> {
        let model = if config.provider.is_empty() || config.model.is_empty() {
            tracing::info!("embeddings disabled: no provider/model configured");
            None
        } else {
            match build_model(&config).await {
                Ok(model) => {
                    tracing::info!(
                        "embeddings enabled: {}/{} ({}d)",
                        config.provider,
                        config.model,
                        model.ndims()
                    );
                    Some(model)
                }
                Err(error) => {
                    tracing::warn!("failed to initialize embedding model: {error}");
                    None
                }
            }
        };
        Ok(Self { model, config })
    }

    pub fn is_enabled(&self) -> bool {
        self.model.is_some()
    }

    pub fn profile(&self) -> Option<EmbeddingProfile> {
        let model = self.model.as_ref()?;
        Some(EmbeddingProfile {
            id: format!("{}:{}", self.config.provider, self.config.model),
            client_id: CLIENT_ID.to_string(),
            model: self.config.model.clone(),
            model_revision: self.config.model.clone(),
            dimension: model.ndims() as u32,
            distance: EmbeddingDistance::Cosine,
            supported_content: vec![SupportedContent::Text],
            supported_mime_types: Vec::new(),
            weight: 1.0,
        })
    }
}

impl EmbeddingClient for EmbeddingService {
    fn embed<'a>(
        &'a self,
        input: EmbeddingInput,
        _profile: &'a EmbeddingProfile,
    ) -> ClientFuture<'a, EmbeddingOutput> {
        Box::pin(async move {
            let model = self
                .model
                .as_ref()
                .ok_or_else(|| Error::InvalidArgument("embedding client is disabled".into()))?;
            let text = match input {
                EmbeddingInput::Text(text) => text,
                _ => {
                    return Err(Error::InvalidArgument(
                        "miumiu embedding client only supports text".into(),
                    ))
                }
            };
            let embedding = model
                .embed_text(&text)
                .await
                .map_err(|error| Error::Storage(format!("embedding request failed: {error}")))?;
            Ok(EmbeddingOutput {
                vector: embedding
                    .vec
                    .into_iter()
                    .map(|value| value as f32)
                    .collect(),
                searchable_text: Some(text),
            })
        })
    }
}

async fn build_model(config: &EmbeddingsConfig) -> anyhow::Result<Arc<dyn DynEmbeddingModel>> {
    match config.provider.as_str() {
        "openrouter" | "openai" => {
            let env_key = if config.provider == "openrouter" {
                "OPENROUTER_API_KEY"
            } else {
                "OPENAI_API_KEY"
            };
            let api_key = std::env::var(env_key)
                .or_else(|_| std::env::var("OPENAI_API_KEY"))
                .map_err(|_| anyhow::anyhow!("{env_key} not set"))?;
            let base_url = if config.provider == "openrouter" {
                "https://openrouter.ai/api/v1"
            } else {
                "https://api.openai.com/v1"
            };
            let client = openai::CompletionsClient::builder()
                .api_key(api_key)
                .base_url(base_url)
                .build()
                .map_err(|error| anyhow::anyhow!("embeddings client: {error}"))?;
            Ok(Arc::new(OpenAiCompatEmbedding {
                inner: client.embedding_model(&config.model),
            }))
        }
        other => anyhow::bail!("unsupported embeddings provider: {other}"),
    }
}
