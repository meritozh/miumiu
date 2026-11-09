//! Read-only integration with Codex's local ChatGPT subscription state.
//!
//! Inference uses Rig's direct ChatGPT Responses provider. MiuMiu reads only
//! the access token and account id from Codex's auth file; it never writes or
//! refreshes Codex credentials. The CLI is optional and used only to launch
//! the user's explicit `codex login` setup flow.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::Deserialize;

use miumiu_contracts::llm::SecretString;
use miumiu_contracts::llm::{
    Capabilities, Modalities, Modality, ModelInfo, ModelLimit, ModelStatus, ProviderId,
};

const TOKEN_EXPIRY_SKEW_SECONDS: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexStatus {
    pub binary: Option<PathBuf>,
    pub chatgpt_logged_in: bool,
    pub detail: String,
}

pub struct CodexCredentials {
    access_token: SecretString,
    account_id: Option<String>,
}

impl CodexCredentials {
    pub fn access_token(&self) -> &str {
        self.access_token.expose()
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }
}

#[derive(Deserialize)]
struct CodexAuthFile {
    auth_mode: Option<String>,
    tokens: Option<CodexAuthTokens>,
}

#[derive(Deserialize)]
struct CodexAuthTokens {
    access_token: Option<SecretString>,
    account_id: Option<String>,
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
    let binary = binary();
    let Some(path) = auth_file_path() else {
        return CodexStatus {
            binary,
            chatgpt_logged_in: false,
            detail: "Cannot resolve the Codex auth file".to_string(),
        };
    };

    match credentials_from_path(&path) {
        Ok(_) => CodexStatus {
            binary,
            chatgpt_logged_in: true,
            detail: format!("Using ChatGPT credentials from {}", path.display()),
        },
        Err(error) => CodexStatus {
            binary,
            chatgpt_logged_in: false,
            detail: error.to_string(),
        },
    }
}

pub fn auth_file_path() -> Option<PathBuf> {
    codex_home().map(|home| home.join("auth.json"))
}

pub fn credentials() -> Result<CodexCredentials> {
    let path = auth_file_path().context("cannot resolve the Codex auth file")?;
    credentials_from_path(&path)
}

fn credentials_from_path(path: &Path) -> Result<CodexCredentials> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read Codex authentication at {}", path.display()))?;
    let auth: CodexAuthFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid Codex authentication at {}", path.display()))?;
    if auth.auth_mode.as_deref() != Some("chatgpt") {
        bail!("Codex is not signed in with ChatGPT; run `codex login`");
    }
    let tokens = auth
        .tokens
        .context("Codex ChatGPT authentication has no tokens; run `codex login`")?;
    let access_token = tokens
        .access_token
        .filter(|token| !token.is_empty())
        .context("Codex ChatGPT authentication has no access token; run `codex login`")?;
    if token_expired(access_token.expose()) {
        bail!("Codex ChatGPT access token expired; run `codex login`");
    }
    let account_id = tokens
        .account_id
        .filter(|value| !value.trim().is_empty())
        .or_else(|| jwt_string_claim(access_token.expose(), "chatgpt_account_id"));
    Ok(CodexCredentials {
        access_token,
        account_id,
    })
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
    codex_home().map(|home| home.join("models_cache.json"))
}

fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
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

fn token_expired(token: &str) -> bool {
    let Some(expiry) = jwt_i64_claim(token, "exp") else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    now >= expiry - TOKEN_EXPIRY_SKEW_SECONDS
}

fn jwt_i64_claim(token: &str, claim: &str) -> Option<i64> {
    let claims = jwt_claims(token)?;
    let value = claims.get(claim)?;
    value
        .as_i64()
        .or_else(|| value.as_u64().map(|value| value as i64))
}

fn jwt_string_claim(token: &str, claim: &str) -> Option<String> {
    let claims = jwt_claims(token)?;
    claims
        .get("https://api.openai.com/auth")
        .and_then(serde_json::Value::as_object)
        .and_then(|auth| auth.get(claim))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&decoded).ok()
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
    fn reads_only_required_codex_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("auth.json");
        let expiry = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({
                "exp": expiry,
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": "account-from-jwt"
                }
            }))
            .unwrap(),
        );
        std::fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": format!("header.{payload}.signature"),
                    "refresh_token": "must-not-be-used"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let credentials = credentials_from_path(&path).unwrap();
        assert!(credentials.access_token().starts_with("header."));
        assert_eq!(credentials.account_id(), Some("account-from-jwt"));
    }

    #[test]
    fn rejects_expired_codex_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("auth.json");
        let payload = URL_SAFE_NO_PAD.encode(br#"{"exp":1}"#);
        std::fs::write(
            &path,
            format!(
                r#"{{"auth_mode":"chatgpt","tokens":{{"access_token":"header.{payload}.sig"}}}}"#
            ),
        )
        .unwrap();

        let error = credentials_from_path(&path).err().unwrap();
        assert!(error.to_string().contains("expired"));
    }
}
