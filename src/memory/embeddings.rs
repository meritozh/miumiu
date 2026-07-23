//! Embedding generation and vector similarity search for memory records.
//!
//! Wraps rig's `EmbeddingModel` to generate embeddings and stores them in
//! SQLite's `memory_embeddings` table. At search time, computes cosine
//! similarity between the query embedding and all stored memory embeddings.
//!
//! When no embedding model is configured (provider/model empty), the service
//! is disabled and all operations are no-ops.

use crate::memory::db::Database;
use crate::memory::types::MemoryRecord;
use crate::runtime::config::EmbeddingsConfig;
use rig_core::client::EmbeddingsClient;
use rig_core::embeddings::{Embedding, EmbeddingError, EmbeddingModel};
use rig_core::providers::openai;
use std::sync::Arc;

/// Result of a vector similarity search: a memory record and its similarity score.
#[derive(Debug, Clone)]
pub struct VectorMatch {
    pub memory_id: String,
    pub score: f64,
}

/// Service for generating embeddings and doing vector similarity search.
pub struct EmbeddingService {
    model: Option<BoxedEmbeddingModel>,
    config: EmbeddingsConfig,
    db: Arc<Database>,
}

/// Type-erased embedding model so we don't have to parameterize everything.
type BoxedEmbeddingModel = Box<dyn DynEmbeddingModel>;

trait DynEmbeddingModel: Send + Sync {
    fn embed_text<'a>(
        &'a self,
        text: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Embedding, EmbeddingError>> + Send + 'a>,
    >;
    fn ndims(&self) -> usize;
    fn model_id(&self) -> &str;
}

struct OpenAiCompatEmbedding {
    inner: openai::GenericEmbeddingModel<openai::OpenAICompletionsExt>,
    model_id: String,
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

    fn model_id(&self) -> &str {
        &self.model_id
    }
}

impl EmbeddingService {
    /// Create a new embedding service. If the config has no provider/model,
    /// the service is disabled and all operations are no-ops.
    pub async fn new(config: EmbeddingsConfig, db: Arc<Database>) -> anyhow::Result<Self> {
        let model = if config.provider.is_empty() || config.model.is_empty() {
            tracing::info!("embeddings disabled: no provider/model configured");
            None
        } else {
            match build_model(&config).await {
                Ok(m) => {
                    tracing::info!(
                        "embeddings enabled: {}/{} ({}d)",
                        config.provider,
                        config.model,
                        m.ndims()
                    );
                    Some(m)
                }
                Err(e) => {
                    tracing::warn!("failed to init embedding model: {e}");
                    None
                }
            }
        };

        Ok(Self { model, config, db })
    }

    /// Whether embeddings are enabled (a model was successfully loaded).
    pub fn is_enabled(&self) -> bool {
        self.model.is_some()
    }

    /// Generate and store an embedding for a memory record. No-op if disabled.
    pub async fn upsert_embedding(&self, record: &MemoryRecord) -> anyhow::Result<()> {
        let Some(model) = &self.model else {
            return Ok(());
        };

        let text = embedding_text(record);
        let embedding = match model.embed_text(&text).await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("embedding generation failed for {}: {e}", record.memory_id);
                return Ok(());
            }
        };

        let vec_data = serialize_embedding(&embedding);
        let conn = self.db.connection();
        conn.execute(
            "INSERT OR REPLACE INTO memory_embeddings (memory_id, vector_blob, dimensions, model_id, created_at_ts)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (
                record.memory_id.as_str(),
                vec_data.as_slice(),
                embedding.vec.len() as i64,
                model.model_id(),
                chrono::Utc::now().timestamp_millis(),
            ),
        )
        .await?;

        Ok(())
    }

    /// Remove the embedding for a memory record.
    pub async fn remove_embedding(&self, memory_id: &str) -> anyhow::Result<()> {
        let conn = self.db.connection();
        conn.execute(
            "DELETE FROM memory_embeddings WHERE memory_id = ?1",
            (memory_id,),
        )
        .await?;
        Ok(())
    }

    /// Search for memories similar to the query text using cosine similarity.
    /// Returns up to `top_k` matches with scores in [0, 1] (higher = more similar).
    pub async fn search(&self, query: &str, top_k: usize) -> anyhow::Result<Vec<VectorMatch>> {
        let Some(model) = &self.model else {
            return Ok(vec![]);
        };

        let query_embedding = match model.embed_text(query).await {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!("query embedding failed: {e}");
                return Ok(vec![]);
            }
        };

        // Load stored embeddings and compute similarity. We cap the number of
        // rows loaded to avoid OOM on very large memory stores — similarity
        // computation happens in-process, so we bound the working set.
        const VECTOR_SEARCH_SCAN_LIMIT: i64 = 50_000;
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                "SELECT memory_id, vector_blob FROM memory_embeddings LIMIT ?1",
                (VECTOR_SEARCH_SCAN_LIMIT,),
            )
            .await?;

        let mut matches: Vec<VectorMatch> = Vec::new();
        while let Some(row) = rows.next().await? {
            let memory_id: String = row.get(0)?;
            let blob: Vec<u8> = row.get(1)?;
            if let Some(stored) = deserialize_embedding(&blob) {
                let score = cosine_similarity(&query_embedding.vec, &stored);
                if score > 0.0 {
                    matches.push(VectorMatch { memory_id, score });
                }
            }
        }

        // Sort by score descending, take top_k.
        matches.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        matches.truncate(top_k);

        Ok(matches)
    }

    /// Search using the configured top_k.
    pub async fn search_default(&self, query: &str) -> anyhow::Result<Vec<VectorMatch>> {
        self.search(query, self.config.top_k).await
    }
}

/// Build the text to embed from a memory record.
fn embedding_text(record: &MemoryRecord) -> String {
    match record.summary.as_deref() {
        Some(summary) if !summary.is_empty() => {
            format!("{}: {}", record.kind, summary)
        }
        _ => format!("{}: {}", record.kind, record.content),
    }
}

/// Serialize an embedding vector as little-endian f32 bytes.
fn serialize_embedding(embedding: &Embedding) -> Vec<u8> {
    let mut buf = Vec::with_capacity(embedding.vec.len() * 4);
    for &val in &embedding.vec {
        buf.extend_from_slice(&(val as f32).to_le_bytes());
    }
    buf
}

/// Deserialize an embedding vector from little-endian f32 bytes.
fn deserialize_embedding(blob: &[u8]) -> Option<Vec<f64>> {
    if blob.len() % 4 != 0 {
        return None;
    }
    let dims = blob.len() / 4;
    let mut vec = Vec::with_capacity(dims);
    for i in 0..dims {
        let bytes: [u8; 4] = blob[i * 4..(i + 1) * 4].try_into().ok()?;
        vec.push(f32::from_le_bytes(bytes) as f64);
    }
    Some(vec)
}

/// Cosine similarity between two vectors. Returns 0.0 if either is zero-length.
fn cosine_similarity(a: &[f64], b: &[f64]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f64 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f64 = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let norm_b: f64 = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

async fn build_model(config: &EmbeddingsConfig) -> anyhow::Result<BoxedEmbeddingModel> {
    match config.provider.as_str() {
        "openrouter" | "openai" => {
            let env_key = match config.provider.as_str() {
                "openrouter" => "OPENROUTER_API_KEY",
                _ => "OPENAI_API_KEY",
            };
            let api_key = std::env::var(env_key)
                .or_else(|_| std::env::var("OPENAI_API_KEY"))
                .map_err(|_| anyhow::anyhow!("{env_key} not set"))?;

            let base_url = match config.provider.as_str() {
                "openrouter" => "https://openrouter.ai/api/v1",
                _ => "https://api.openai.com/v1",
            };

            let client = openai::CompletionsClient::builder()
                .api_key(api_key)
                .base_url(base_url)
                .build()
                .map_err(|e| anyhow::anyhow!("embeddings client: {e}"))?;

            let inner = client.embedding_model(&config.model);
            Ok(Box::new(OpenAiCompatEmbedding {
                inner,
                model_id: config.model.clone(),
            }))
        }
        other => Err(anyhow::anyhow!("unsupported embeddings provider: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_similarity_identical_vectors() {
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![1.0, 0.0, 0.0];
        let sim = cosine_similarity(&a, &b);
        assert!((sim - 1.0).abs() < 1e-9);
    }

    #[test]
    fn cosine_similarity_orthogonal() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        let sim = cosine_similarity(&a, &b);
        assert!(sim.abs() < 1e-9);
    }

    #[test]
    fn cosine_similarity_opposite() {
        let a = vec![1.0, 0.0];
        let b = vec![-1.0, 0.0];
        let sim = cosine_similarity(&a, &b);
        assert!((sim + 1.0).abs() < 1e-9);
    }

    #[test]
    fn serialize_deserialize_roundtrip() {
        let embedding = Embedding {
            vec: vec![0.1, 0.2, 0.3, 0.4],
            document: String::new(),
        };
        let bytes = serialize_embedding(&embedding);
        let restored = deserialize_embedding(&bytes).unwrap();
        assert_eq!(restored.len(), 4);
        for (orig, rest) in embedding.vec.iter().zip(restored.iter()) {
            assert!((orig - rest).abs() < 0.001);
        }
    }

    #[test]
    fn deserialize_bad_length_returns_none() {
        assert!(deserialize_embedding(&[1, 2, 3]).is_none());
    }
}
