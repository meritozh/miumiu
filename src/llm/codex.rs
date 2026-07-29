//! Local integration points for the official Codex CLI.
//!
//! MiuMiu never reads Codex credential files. Authentication is detected and
//! initiated through `codex login`, while model metadata comes from Codex's
//! non-secret local model cache.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use crate::llm::types::{
    Capabilities, Modalities, Modality, ModelInfo, ModelLimit, ModelStatus, ProviderId,
};

const MIN_APP_SERVER_VERSION: (u32, u32, u32) = (0, 145, 0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexStatus {
    pub binary: Option<PathBuf>,
    pub chatgpt_logged_in: bool,
    pub detail: String,
}

pub fn binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("CODEX_BIN").map(PathBuf::from) {
        if path.is_file() {
            return Some(path);
        }
    }

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join("codex");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    for candidate in ["/opt/homebrew/bin/codex", "/usr/local/bin/codex"] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

pub fn status() -> CodexStatus {
    let Some(binary) = binary() else {
        return CodexStatus {
            binary: None,
            chatgpt_logged_in: false,
            detail: "Codex CLI not found".to_string(),
        };
    };

    match Command::new(&binary).args(["login", "status"]).output() {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let text = if stdout.is_empty() { stderr } else { stdout };
            let chatgpt_logged_in =
                output.status.success() && text.to_ascii_lowercase().contains("chatgpt");
            CodexStatus {
                binary: Some(binary),
                chatgpt_logged_in,
                detail: if text.is_empty() {
                    "Codex login status unavailable".to_string()
                } else {
                    text
                },
            }
        }
        Err(error) => CodexStatus {
            binary: Some(binary),
            chatgpt_logged_in: false,
            detail: format!("failed to run Codex: {error}"),
        },
    }
}

/// Run the official interactive login flow with the caller's terminal.
pub fn login() -> Result<CodexStatus> {
    let binary =
        binary().context("Codex CLI not found; install Codex and ensure `codex` is on PATH")?;
    let exit = Command::new(binary)
        .arg("login")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to start `codex login`")?;
    if !exit.success() {
        bail!("`codex login` exited with {exit}");
    }
    let status = status();
    if !status.chatgpt_logged_in {
        bail!(
            "Codex is not logged in with ChatGPT after login: {}",
            status.detail
        );
    }
    Ok(status)
}

pub fn models_cache_path() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME").map(PathBuf::from) {
        return Some(home.join("models_cache.json"));
    }
    dirs::home_dir().map(|home| home.join(".codex/models_cache.json"))
}

pub fn load_cached_models() -> Result<Vec<ModelInfo>> {
    let path = models_cache_path().context("cannot resolve Codex home directory")?;
    let json = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read Codex model cache at {}", path.display()))?;
    parse_cached_models(&json)
}

pub fn parse_cached_models(json: &str) -> Result<Vec<ModelInfo>> {
    let value: serde_json::Value =
        serde_json::from_str(json).context("Codex model cache JSON parse failed")?;
    let entries = value
        .get("models")
        .and_then(serde_json::Value::as_array)
        .context("Codex model cache has no models array")?;

    let mut models = Vec::new();
    for entry in entries {
        if entry.get("visibility").and_then(|v| v.as_str()) != Some("list") {
            continue;
        }
        let Some(id) = entry.get("slug").and_then(|v| v.as_str()) else {
            continue;
        };
        let context = entry
            .get("max_context_window")
            .or_else(|| entry.get("context_window"))
            .and_then(|v| v.as_u64())
            .unwrap_or(128_000)
            .min(u32::MAX as u64) as u32;
        let input_modalities = entry
            .get("input_modalities")
            .and_then(|v| v.as_array())
            .map(|values| {
                values
                    .iter()
                    .filter_map(|value| match value.as_str() {
                        Some("text") => Some(Modality::Text),
                        Some("image") => Some(Modality::Image),
                        Some("audio") => Some(Modality::Audio),
                        Some("video") => Some(Modality::Video),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|values| !values.is_empty())
            .unwrap_or_else(|| vec![Modality::Text]);
        let attachment = input_modalities.iter().any(|m| *m != Modality::Text);

        models.push(ModelInfo {
            id: id.to_string(),
            provider: ProviderId::Codex,
            name: entry
                .get("display_name")
                .and_then(|v| v.as_str())
                .unwrap_or(id)
                .to_string(),
            family: Some("gpt".to_string()),
            limit: ModelLimit {
                context,
                output: context.min(128_000),
                input: None,
            },
            capabilities: Capabilities {
                tools: true,
                reasoning: true,
                attachment,
                modalities: Modalities {
                    input: input_modalities,
                    output: vec![Modality::Text],
                },
            },
            cost: None,
            status: ModelStatus::Active,
        });
    }
    models.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(models)
}

pub fn ensure_app_server(binary: &Path) -> Result<()> {
    let output = Command::new(binary)
        .arg("--version")
        .output()
        .context("failed to inspect Codex CLI version")?;
    if !output.status.success() {
        bail!("Codex CLI version check failed");
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = parse_version(&text)
        .with_context(|| format!("cannot parse Codex CLI version from {text:?}"))?;
    if version < MIN_APP_SERVER_VERSION {
        bail!(
            "Codex {}.{}.{} is too old; MiuMiu requires {}.{}.{} or newer",
            version.0,
            version.1,
            version.2,
            MIN_APP_SERVER_VERSION.0,
            MIN_APP_SERVER_VERSION.1,
            MIN_APP_SERVER_VERSION.2
        );
    }
    Ok(())
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    text.split_whitespace().find_map(|token| {
        let token = token.trim_start_matches('v');
        let mut parts = token.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch = parts
            .next()?
            .split(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()?;
        Some((major, minor, patch))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_visible_codex_models_without_credentials() {
        let models = parse_cached_models(
            r#"{
                "models": [
                    {
                        "slug": "gpt-test",
                        "display_name": "GPT Test",
                        "visibility": "list",
                        "max_context_window": 272000,
                        "input_modalities": ["text", "image"]
                    },
                    {
                        "slug": "hidden",
                        "display_name": "Hidden",
                        "visibility": "hide"
                    }
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-test");
        assert_eq!(models[0].provider, ProviderId::Codex);
        assert_eq!(models[0].limit.context, 272_000);
        assert!(models[0].capabilities.attachment);
    }

    #[test]
    fn parses_codex_cli_versions() {
        assert_eq!(parse_version("codex-cli 0.145.0"), Some((0, 145, 0)));
        assert_eq!(parse_version("codex 1.2.3-beta"), Some((1, 2, 3)));
        assert_eq!(parse_version("not a version"), None);
    }
}
