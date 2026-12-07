//! `miumiu catalog refresh` — fetch `models.dev`, transform, diff, atomic-write.
//!
//! Implementation lands alongside the CLI subcommand wiring.

use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use crate::llm::types::{
    Capabilities, Cost, Modalities, Modality, ModelInfo, ModelLimit, ProviderId,
};
use crate::memory::paths::RuntimePaths;

const MODELS_DEV_URL: &str = "https://models.dev/api.json";
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Curated subset of openai/openrouter model ids to bundle. models.dev ships
/// many more, but most are image/audio/legacy SKUs that don't apply to a
/// chat-focused router. Users add more via `providers.<id>.models` overrides.
const OPENAI_KEEP: &[&str] = &[
    "gpt-5.2",
    "gpt-5-mini",
    "gpt-5-pro",
    "gpt-5-codex",
    "gpt-5-chat-latest",
    "gpt-5",
    "gpt-4o",
    "gpt-4o-mini",
    "gpt-4.1",
    "gpt-4.1-mini",
    "o1",
    "o1-mini",
    "o3",
    "o3-mini",
    "o4-mini",
];

const OPENROUTER_KEEP: &[&str] = &[
    "anthropic/claude-sonnet-4",
    "anthropic/claude-opus-4.7",
    "anthropic/claude-opus-4.6",
    "anthropic/claude-3.5-haiku",
    "openai/gpt-5-chat",
    "openai/o3-mini-high",
    "openai/o4-mini-high",
    "deepseek/deepseek-chat-v3.1",
    "deepseek/deepseek-r1",
    "deepseek/deepseek-v3.2",
    "z-ai/glm-4.6",
    "z-ai/glm-4.7",
    "z-ai/glm-4.5-air:free",
    "qwen/qwen3.5-plus-02-15",
    "meta-llama/llama-3.3-70b-instruct",
];

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshSummary {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    pub total: usize,
}

/// Fetch `models.dev`, transform, write to the user catalog file. Returns a
/// diff summary against the previous contents (empty added/updated/removed
/// when the file didn't exist).
pub async fn refresh(paths: &RuntimePaths) -> Result<RefreshSummary> {
    let raw = fetch_models_dev().await?;
    let entries = transform(&raw)?;
    let diff = diff_against_existing(&paths.catalog, &entries)?;
    atomic_write(&paths.catalog, &entries)?;
    Ok(diff)
}

pub async fn diff(paths: &RuntimePaths) -> Result<RefreshSummary> {
    let raw = fetch_models_dev().await?;
    let entries = transform(&raw)?;
    diff_against_existing(&paths.catalog, &entries)
}

async fn fetch_models_dev() -> Result<serde_json::Value> {
    let client = reqwest::Client::builder()
        .timeout(FETCH_TIMEOUT)
        .build()
        .context("failed to build HTTP client")?;
    let response = client
        .get(MODELS_DEV_URL)
        .send()
        .await
        .with_context(|| format!("GET {MODELS_DEV_URL} failed"))?;
    if !response.status().is_success() {
        bail!(
            "models.dev returned {} — refresh aborted",
            response.status()
        );
    }
    let raw: serde_json::Value = response
        .json()
        .await
        .context("models.dev JSON parse failed")?;
    Ok(raw)
}

/// Transform models.dev's JSON into miumiu's `Vec<ModelInfo>`. Public for
/// testing against fixtures.
pub fn transform(raw: &serde_json::Value) -> Result<Vec<ModelInfo>> {
    let root = raw
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("models.dev root is not an object"))?;

    let mut entries: Vec<ModelInfo> = Vec::new();

    for (key, target) in [
        ("anthropic", ProviderId::Anthropic),
        ("openai", ProviderId::OpenAi),
        ("deepseek", ProviderId::DeepSeek),
        ("zai", ProviderId::ZAi),
        ("openrouter", ProviderId::OpenRouter),
    ] {
        let Some(provider) = root.get(key) else {
            continue;
        };
        let Some(models) = provider.get("models").and_then(|v| v.as_object()) else {
            continue;
        };
        let filter: Option<BTreeSet<&str>> = match target {
            ProviderId::OpenAi => Some(OPENAI_KEEP.iter().copied().collect()),
            ProviderId::OpenRouter => Some(OPENROUTER_KEEP.iter().copied().collect()),
            _ => None,
        };
        for (mid, raw_model) in models {
            if let Some(allow) = filter.as_ref() {
                if !allow.contains(mid.as_str()) {
                    continue;
                }
            }
            match transform_model(target, raw_model) {
                Ok(model) => entries.push(model),
                Err(error) => tracing::warn!("skipping models.dev entry {key}/{mid}: {error}"),
            }
        }
    }

    // z.ai entries also surface under the Anthropic-compatible transport.
    let zai_clones: Vec<ModelInfo> = entries
        .iter()
        .filter(|e| e.provider == ProviderId::ZAi)
        .map(|e| {
            let mut clone = e.clone();
            clone.provider = ProviderId::ZAiAnthropic;
            clone
        })
        .collect();
    entries.extend(zai_clones);

    entries.sort_by(|a, b| {
        a.provider
            .as_route_name()
            .cmp(b.provider.as_route_name())
            .then_with(|| a.id.cmp(&b.id))
    });

    Ok(entries)
}

#[derive(serde::Deserialize)]
struct RawModelsDevModel {
    id: String,
    name: Option<String>,
    family: Option<String>,
    limit: RawLimit,
    #[serde(default)]
    modalities: RawModalities,
    #[serde(default)]
    tool_call: bool,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    attachment: bool,
    cost: Option<RawCost>,
}

#[derive(serde::Deserialize)]
struct RawLimit {
    context: u32,
    output: u32,
    input: Option<u32>,
}

#[derive(Default, serde::Deserialize)]
struct RawModalities {
    #[serde(default)]
    input: Option<Vec<String>>,
    #[serde(default)]
    output: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
#[serde(default)]
struct RawCost {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

impl Default for RawCost {
    fn default() -> Self {
        Self { input: 0.0, output: 0.0, cache_read: 0.0, cache_write: 0.0 }
    }
}

fn parse_modalities(values: Option<Vec<String>>) -> Vec<Modality> {
    values
        .map(|items| {
            items
                .into_iter()
                .filter_map(|s| serde_json::from_value(serde_json::Value::String(s)).ok())
                .collect()
        })
        .unwrap_or_else(|| vec![Modality::Text])
}

fn transform_model(provider: ProviderId, raw: &serde_json::Value) -> Result<ModelInfo> {
    let raw: RawModelsDevModel = serde_json::from_value(raw.clone())?;
    Ok(ModelInfo {
        name: raw.name.unwrap_or_else(|| raw.id.clone()),
        id: raw.id,
        provider,
        family: raw.family,
        limit: ModelLimit {
            context: raw.limit.context,
            output: raw.limit.output,
            input: raw.limit.input,
        },
        capabilities: Capabilities {
            tools: raw.tool_call,
            reasoning: raw.reasoning,
            attachment: raw.attachment,
            modalities: Modalities {
                input: parse_modalities(raw.modalities.input),
                output: parse_modalities(raw.modalities.output),
            },
        },
        cost: raw.cost.map(|c| Cost {
            input: c.input,
            output: c.output,
            cache_read: c.cache_read,
            cache_write: c.cache_write,
        }),
    })
}

/// Diff a new catalog against the contents of `path` (if any).
fn diff_against_existing(path: &str, next: &[ModelInfo]) -> Result<RefreshSummary> {
    let mut summary = RefreshSummary {
        total: next.len(),
        ..Default::default()
    };
    if !Path::new(path).exists() {
        summary.added = next
            .iter()
            .map(|m| format!("{}/{}", m.provider, m.id))
            .collect();
        return Ok(summary);
    }
    let prev_json = std::fs::read_to_string(path)?;
    let prev: Vec<ModelInfo> = serde_json::from_str(&prev_json).unwrap_or_default();

    let prev_map: BTreeMap<String, &ModelInfo> = prev
        .iter()
        .map(|m| (format!("{}/{}", m.provider, m.id), m))
        .collect();
    let next_map: BTreeMap<String, &ModelInfo> = next
        .iter()
        .map(|m| (format!("{}/{}", m.provider, m.id), m))
        .collect();

    for (key, model) in &next_map {
        match prev_map.get(key) {
            None => summary.added.push(key.clone()),
            Some(existing) => {
                // Use the JSON serialization as a coarse equality check;
                // any meaningful change in metadata flips it.
                let a = serde_json::to_string(existing).unwrap_or_default();
                let b = serde_json::to_string(model).unwrap_or_default();
                if a != b {
                    summary.updated.push(key.clone());
                }
            }
        }
    }
    for key in prev_map.keys() {
        if !next_map.contains_key(key) {
            summary.removed.push(key.clone());
        }
    }

    Ok(summary)
}

fn atomic_write_bytes(path: &str, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let tmp_path = format!("{path}.tmp");
    std::fs::write(&tmp_path, bytes).with_context(|| format!("failed to write {tmp_path}"))?;
    std::fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to rename {tmp_path} to {path}"))?;
    Ok(())
}

fn atomic_write(path: &str, entries: &[ModelInfo]) -> Result<()> {
    let json = serde_json::to_string_pretty(entries).context("catalog serialize failed")?;
    atomic_write_bytes(path, json.as_bytes())
}

/// Rewrite the user catalog file from the bundled seed.
pub fn reset(paths: &RuntimePaths) -> Result<()> {
    atomic_write_bytes(&paths.catalog, super::BUNDLED_SEED.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_handles_minimal_model_and_clones_zai() {
        let raw = serde_json::json!({
            "anthropic": { "models": { "claude-test": {
                "id": "claude-test", "name": "Claude Test",
                "limit": { "context": 100000, "output": 4096 },
                "modalities": { "input": ["text", "image"], "output": ["text"] },
                "tool_call": true, "reasoning": false, "attachment": true,
                "cost": { "input": 1.0, "output": 5.0 }
            }}},
            "zai": { "models": { "glm-4.6": {
                "id": "glm-4.6", "name": "GLM 4.6",
                "limit": { "context": 128000, "output": 8192 },
                "modalities": { "input": ["text"], "output": ["text"] }, "tool_call": true
            }}}
        });
        let entries = transform(&raw).unwrap();
        assert_eq!(entries.len(), 3);
        let a = entries.iter().find(|e| e.provider == ProviderId::Anthropic).unwrap();
        assert_eq!((a.id.as_str(), a.limit.context, a.capabilities.tools, a.capabilities.modalities.input.len()), ("claude-test", 100000, true, 2));
        assert_eq!(a.cost.as_ref().unwrap().input, 1.0);
        assert!(entries.iter().any(|e| e.provider == ProviderId::ZAi));
        assert!(entries.iter().any(|e| e.provider == ProviderId::ZAiAnthropic));
    }

    #[test]
    fn diff_handles_missing_and_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let tiny = |id: &str| ModelInfo {
            id: id.to_string(), provider: ProviderId::Anthropic, name: id.to_string(), family: None,
            limit: ModelLimit { context: 1000, output: 100, input: None },
            capabilities: Capabilities { tools: false, reasoning: false, attachment: false,
                modalities: Modalities { input: vec![Modality::Text], output: vec![Modality::Text] } },
            cost: None,
        };
        let missing = tmp.path().join("nope.json");
        let summary = diff_against_existing(missing.to_str().unwrap(), &[tiny("a"), tiny("b")]).unwrap();
        assert_eq!((summary.added.len(), summary.removed.is_empty()), (2, true));

        let path = tmp.path().join("c.json");
        std::fs::write(&path, serde_json::to_string(&[tiny("keep"), tiny("remove"), tiny("update")]).unwrap()).unwrap();
        let mut updated = tiny("update");
        updated.limit.context = 999999;
        let summary = diff_against_existing(path.to_str().unwrap(), &[tiny("keep"), updated, tiny("added")]).unwrap();
        assert_eq!((&summary.added[..], &summary.removed[..], &summary.updated[..]), (&["anthropic/added".into()][..], &["anthropic/remove".into()][..], &["anthropic/update".into()][..]));
    }
}
