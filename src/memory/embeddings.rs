use crate::runtime::config::EmbeddingsConfig;
use mmdb::core::Error;
use mmdb::{
    ClientFuture, EmbeddingClient, EmbeddingDistance, EmbeddingInput, EmbeddingOutput,
    EmbeddingProfile, MemoryProfile, SupportedContent,
};
use rig_core::client::EmbeddingsClient;
use rig_core::embeddings::{Embedding, EmbeddingError, EmbeddingModel};
use rig_core::providers::openai;
use std::sync::Arc;

pub const CLIENT_ID: &str = "miumiu_embeddings";

fn profile_storage_key(provider: &str, model: &str, dimension: u32) -> String {
    format!("{CLIENT_ID}:{provider}:{model}:{dimension}")
}

#[derive(Debug, Clone)]
pub enum EmbeddingProfileState {
    ExplicitlyDisabled,
    Ready(EmbeddingProfile),
    ConfiguredButUnavailable { reason: String },
}

pub struct EmbeddingService {
    model: Option<Arc<dyn DynEmbeddingModel>>,
    profile_state: EmbeddingProfileState,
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
        let (model, profile_state) = if config.provider.is_empty() && config.model.is_empty() {
            tracing::info!("embeddings disabled: no provider/model configured");
            (None, EmbeddingProfileState::ExplicitlyDisabled)
        } else if config.provider.is_empty() || config.model.is_empty() {
            let reason = "embedding provider and model must both be configured".to_string();
            tracing::warn!("failed to initialize embedding model: {reason}");
            (
                None,
                EmbeddingProfileState::ConfiguredButUnavailable { reason },
            )
        } else {
            match build_model(&config).await {
                Ok(model) => {
                    let dimension = model.ndims() as u32;
                    tracing::info!(
                        "embeddings enabled: {}/{} ({}d)",
                        config.provider,
                        config.model,
                        dimension
                    );
                    // mmdb uses `model` as the vector index namespace. Keep
                    // that storage identity tied to every shape-defining input
                    // while the client independently calls the real model.
                    let storage_key =
                        profile_storage_key(&config.provider, &config.model, dimension);
                    let profile = EmbeddingProfile {
                        id: storage_key.clone(),
                        client_id: CLIENT_ID.to_string(),
                        model: storage_key,
                        model_revision: config.model.clone(),
                        dimension,
                        distance: EmbeddingDistance::Cosine,
                        supported_content: vec![SupportedContent::Text],
                        supported_mime_types: Vec::new(),
                        weight: 1.0,
                    };
                    (Some(model), EmbeddingProfileState::Ready(profile))
                }
                Err(error) => {
                    let reason = error.to_string();
                    tracing::warn!("failed to initialize embedding model: {reason}");
                    (
                        None,
                        EmbeddingProfileState::ConfiguredButUnavailable { reason },
                    )
                }
            }
        };
        Ok(Self {
            model,
            profile_state,
        })
    }

    pub fn is_enabled(&self) -> bool {
        self.model.is_some()
    }

    pub fn profile(&self) -> Option<EmbeddingProfile> {
        match &self.profile_state {
            EmbeddingProfileState::Ready(profile) => Some(profile.clone()),
            EmbeddingProfileState::ExplicitlyDisabled
            | EmbeddingProfileState::ConfiguredButUnavailable { .. } => None,
        }
    }

    pub fn profile_state(&self) -> &EmbeddingProfileState {
        &self.profile_state
    }
}

/// Reconcile only the embedding profiles owned by MiuMiu.
///
/// A configured client that failed to initialize is deliberately a no-op: its
/// persisted profile remains available for a later process that can register
/// the client. Only an explicit empty configuration removes MiuMiu's profiles.
pub fn reconcile_owned_profiles(
    memory_profile: &mut MemoryProfile,
    state: &EmbeddingProfileState,
) -> bool {
    match state {
        EmbeddingProfileState::ConfiguredButUnavailable { .. } => false,
        EmbeddingProfileState::ExplicitlyDisabled => {
            let previous_len = memory_profile.embedding_profiles.len();
            memory_profile
                .embedding_profiles
                .retain(|profile| profile.client_id != CLIENT_ID);
            memory_profile.embedding_profiles.len() != previous_len
        }
        EmbeddingProfileState::Ready(configured) => {
            let owned = memory_profile
                .embedding_profiles
                .iter()
                .filter(|profile| profile.client_id == CLIENT_ID)
                .collect::<Vec<_>>();
            if owned.len() == 1 && owned[0].fingerprint() == configured.fingerprint() {
                return false;
            }

            memory_profile
                .embedding_profiles
                .retain(|profile| profile.client_id != CLIENT_ID);
            memory_profile.embedding_profiles.push(configured.clone());
            true
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(id: &str, client_id: &str, model: &str, dimension: u32) -> EmbeddingProfile {
        EmbeddingProfile {
            id: id.to_string(),
            client_id: client_id.to_string(),
            model: model.to_string(),
            model_revision: model.to_string(),
            dimension,
            distance: EmbeddingDistance::Cosine,
            supported_content: vec![SupportedContent::Text],
            supported_mime_types: Vec::new(),
            weight: 1.0,
        }
    }

    #[test]
    fn storage_key_changes_with_provider_model_and_dimension() {
        let baseline = profile_storage_key("openai", "text-embedding", 1536);
        assert_ne!(
            baseline,
            profile_storage_key("openrouter", "text-embedding", 1536)
        );
        assert_ne!(
            baseline,
            profile_storage_key("openai", "text-embedding-v2", 1536)
        );
        assert_ne!(
            baseline,
            profile_storage_key("openai", "text-embedding", 3072)
        );
    }

    #[test]
    fn ready_reconciliation_replaces_only_miumiu_owned_profiles() {
        let external = profile("external", "external_client", "external-model", 8);
        let configured = profile("new-miumiu", CLIENT_ID, "new-storage-key", 16);
        let mut memory_profile = MemoryProfile::default();
        memory_profile.embedding_profiles.push(external.clone());
        memory_profile.embedding_profiles.push(profile(
            "old-miumiu",
            CLIENT_ID,
            "old-storage-key",
            4,
        ));

        assert!(reconcile_owned_profiles(
            &mut memory_profile,
            &EmbeddingProfileState::Ready(configured.clone())
        ));
        assert_eq!(memory_profile.embedding_profiles.len(), 2);
        assert!(memory_profile
            .embedding_profiles
            .iter()
            .any(|candidate| candidate.fingerprint() == external.fingerprint()));
        assert!(memory_profile
            .embedding_profiles
            .iter()
            .any(|candidate| candidate.fingerprint() == configured.fingerprint()));
        assert!(!reconcile_owned_profiles(
            &mut memory_profile,
            &EmbeddingProfileState::Ready(configured)
        ));
    }
}
