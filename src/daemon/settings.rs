use super::error::{sanitize_error, ApiError};
use crate::llm::{
    registry::Registry,
    types::{ProviderId, TaskType},
};
use miumiu_client::{
    ModelRouteRequest, ProviderSettingsPatch, ProviderSettingsView, SettingsSnapshot,
    UpdateSettingsRequest,
};
use plugin_config::RuntimePaths;
use serde_json::{json, Value};
use std::path::Path;

fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.len() >= 10 {
        let suffix: String = trimmed
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("••••{suffix}")
    } else {
        "••••".to_string()
    }
}

pub(super) fn build_settings_snapshot(
    paths: &RuntimePaths,
    workspace: &Path,
    registry: &Registry,
) -> SettingsSnapshot {
    let raw_disk = std::fs::read_to_string(&paths.config)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let appearance = super::setup::read_configured_appearance(paths);
    let language = plugin_config::read_configured_language(paths).unwrap_or_default();
    let workspace_root = raw_disk
        .as_ref()
        .and_then(|v| v.get("workspaceRoot").and_then(Value::as_str))
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| workspace.to_string_lossy().into_owned());
    let llm_cfg = raw_disk
        .as_ref()
        .and_then(|v| plugin_config::load_llm_config(v).ok());
    let chat_route = llm_cfg
        .as_ref()
        .and_then(|cfg| cfg.routing.get(&TaskType::Chat).cloned())
        .or_else(|| registry.route_for(TaskType::Chat));

    let providers = ProviderId::ALL
        .iter()
        .map(|pid| {
            let id_str = pid.as_route_name();
            let meta = pid.meta();
            let disk_provider = llm_cfg.as_ref().and_then(|cfg| cfg.providers.get(id_str));
            let live = registry.provider(*pid);
            let base_url = disk_provider
                .and_then(|p| p.base_url.clone())
                .or_else(|| live.as_ref().and_then(|l| l.base_url.clone()));
            let config_key = disk_provider
                .and_then(|p| p.api_key.as_ref().map(|s| s.expose().to_string()))
                .filter(|s| !s.trim().is_empty());
            let enabled = llm_cfg.as_ref().map_or_else(
                || live.as_ref().is_some_and(|l| l.enabled),
                |cfg| {
                    cfg.enabled_providers
                        .as_ref()
                        .is_none_or(|a| a.contains(pid))
                        && !cfg.disabled_providers.contains(pid)
                },
            );
            let has_api_key =
                config_key.is_some() || live.as_ref().is_some_and(|l| l.is_authenticated());
            let key_source = if config_key.is_some() {
                crate::llm::registry::KeySource::Config
            } else {
                live.map_or(crate::llm::registry::KeySource::None, |l| l.key_source)
            };
            ProviderSettingsView {
                id: id_str.to_string(),
                label: meta.label.to_string(),
                uses_subscription: pid.uses_subscription(),
                default_base_url: meta.default_base_url.to_string(),
                default_model: meta.default_model.to_string(),
                base_url,
                has_api_key,
                api_key_masked: config_key.as_deref().map(mask_api_key),
                enabled,
                authenticated: has_api_key,
                key_source,
            }
        })
        .collect();

    SettingsSnapshot {
        appearance,
        language,
        keymap: raw_disk.and_then(|mut disk| {
            serde_json::from_value(disk.get_mut("desktop")?.get_mut("keymap")?.take()).ok()
        }),
        workspace_root,
        chat_route,
        providers,
        data_root: paths.root.clone(),
    }
}

fn first_authenticated_patched_provider(
    llm: &serde_json::Map<String, Value>,
    normalized_providers: &[(ProviderId, ProviderSettingsPatch)],
) -> Option<ProviderId> {
    let cfg =
        serde_json::from_value::<crate::llm::types::LlmConfig>(Value::Object(llm.clone())).ok();
    for (pid, _) in normalized_providers {
        let key = pid.as_route_name();
        if cfg.as_ref().is_some_and(|c| {
            c.disabled_providers.contains(pid)
                || c.enabled_providers
                    .as_ref()
                    .is_some_and(|a| !a.contains(pid))
        }) {
            continue;
        }
        let provider_entry = llm
            .get("providers")
            .and_then(Value::as_object)
            .and_then(|map| map.get(key));
        if pid.uses_subscription() {
            if crate::llm::codex::status().chatgpt_logged_in {
                return Some(*pid);
            }
            continue;
        }
        let has_config_key = provider_entry
            .and_then(|v| v.get("apiKey").and_then(Value::as_str))
            .is_some_and(|s| !s.trim().is_empty());
        let has_env_key = pid
            .api_key_env_var()
            .is_some_and(|name| std::env::var(name).is_ok_and(|v| !v.is_empty()));
        if has_config_key || has_env_key {
            return Some(*pid);
        }
    }
    None
}

pub(super) fn apply_chat_route_update(
    llm: &mut serde_json::Map<String, Value>,
    route: &ModelRouteRequest,
) -> anyhow::Result<()> {
    let canonical_provider = ProviderId::from_route_name(&route.provider)
        .map(|p| p.as_route_name().to_string())
        .unwrap_or_else(|| route.provider.clone());
    let model_id = route.model.trim().to_string();

    let routing = super::setup::ensure_obj(llm, "routing", "llm.routing")?;
    {
        let chat = super::setup::ensure_obj(routing, "chat", "llm.routing.chat")?;
        chat.insert("provider".into(), json!(canonical_provider));
        chat.insert("model".into(), json!(model_id));
        match route.reasoning_effort {
            Some(effort) => {
                chat.insert("reasoningEffort".into(), json!(effort));
            }
            None => {
                chat.remove("reasoningEffort");
            }
        }
    }
    if !routing.contains_key("general") {
        routing.insert(
            "general".into(),
            json!({ "provider": canonical_provider, "model": model_id }),
        );
    }
    Ok(())
}

pub(super) fn resolve_provider(raw_id: &str) -> Result<ProviderId, ApiError> {
    ProviderId::from_route_name(raw_id)
        .ok_or_else(|| ApiError::bad_request(format!("unknown provider `{raw_id}`")))
}

pub(super) fn persist_settings(
    paths: &RuntimePaths,
    workspace: &Path,
    request: &UpdateSettingsRequest,
) -> Result<bool, ApiError> {
    if let Some(ref appearance) = request.appearance {
        if !matches!(appearance.as_str(), "system" | "light" | "dark") {
            return Err(ApiError::bad_request(format!(
                "appearance must be 'system', 'light', or 'dark', got '{appearance}'"
            )));
        }
    }
    let validated_workspace = match &request.workspace_root {
        Some(Some(root)) => Some(Some(
            plugin_config::validate_workspace_root(root)
                .map_err(|e| ApiError::bad_request(e.to_string()))?,
        )),
        Some(None) => Some(None),
        None => None,
    };
    let mut normalized_providers = Vec::with_capacity(request.providers.len());
    for (raw_id, patch) in &request.providers {
        normalized_providers.push((resolve_provider(raw_id)?, patch.clone()));
    }
    normalized_providers.sort_by_key(|(pid, patch)| {
        let supplied_key = patch
            .api_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        (!supplied_key, pid.as_route_name())
    });
    if let Some(ref route) = request.chat_route {
        resolve_provider(&route.provider)?;
        if route.model.trim().is_empty() {
            return Err(ApiError::bad_request("chatRoute.model must not be empty"));
        }
    }

    let providers_changed = !normalized_providers.is_empty();
    let mut workspace_changed = false;
    let runtime_root = workspace.to_path_buf();
    super::setup::update_config_json(paths, true, |root, _| {
        if let Some(keymap) = &request.keymap {
            let desktop = super::setup::ensure_obj(root, "desktop", "desktop configuration")?;
            let value = serde_json::to_value(keymap)?;
            if value
                .as_array()
                .is_some_and(|sections| !sections.is_empty())
            {
                desktop.insert("keymap".into(), value);
            } else {
                desktop.remove("keymap");
            }
        }
        if let Some(ref appearance) = request.appearance {
            super::setup::ensure_obj(root, "desktop", "desktop configuration")?
                .insert("appearance".into(), json!(appearance));
        }
        if let Some(language) = request.language {
            super::setup::ensure_obj(root, "desktop", "desktop configuration")?
                .insert("language".into(), json!(language));
        }
        if let Some(ref target) = validated_workspace {
            match target {
                Some(canonical) => {
                    workspace_changed = canonical.as_path() != runtime_root.as_path();
                    root.insert(
                        "workspaceRoot".into(),
                        json!(canonical.to_string_lossy().into_owned()),
                    );
                }
                None => {
                    workspace_changed = root
                        .remove("workspaceRoot")
                        .and_then(|v| v.as_str().map(|s| !s.trim().is_empty()))
                        .unwrap_or(false);
                }
            }
        }
        if providers_changed || request.chat_route.is_some() {
            let llm = super::setup::ensure_obj(root, "llm", "llm configuration")?;
            if providers_changed {
                let providers = super::setup::ensure_obj(llm, "providers", "llm.providers")?;
                for (pid, patch) in &normalized_providers {
                    let entry =
                        super::setup::ensure_obj(providers, pid.as_route_name(), "provider entry")?;
                    if !pid.uses_subscription() {
                        if patch.clear_api_key {
                            entry.remove("apiKey");
                        } else if let Some(trimmed) = patch
                            .api_key
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            entry.insert("apiKey".into(), json!(trimmed));
                        }
                        if let Some(ref base_url) = patch.base_url {
                            match base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                Some(url) => {
                                    entry.insert("baseUrl".into(), json!(url));
                                }
                                None => {
                                    entry.remove("baseUrl");
                                }
                            }
                        }
                    }
                }
                for (pid, patch) in &normalized_providers {
                    let key = pid.as_route_name();
                    if let Some(enabled) = patch.enabled {
                        if let Some(Value::Array(disabled)) = llm.get_mut("disabled_providers") {
                            disabled.retain(|v| v.as_str() != Some(key));
                            if !enabled {
                                disabled.push(json!(key));
                            }
                        } else if !enabled {
                            llm.insert("disabled_providers".into(), json!([key]));
                        }
                        if let Some(Value::Array(allow)) = llm.get_mut("enabled_providers") {
                            allow.retain(|v| v.as_str() != Some(key));
                            if enabled {
                                allow.push(json!(key));
                            }
                        }
                    }
                }
            }
            let has_existing_routes = llm
                .get("routing")
                .and_then(Value::as_object)
                .is_some_and(|r| !r.is_empty());
            if let Some(ref route) = request.chat_route {
                apply_chat_route_update(llm, route)?;
            } else if providers_changed && !has_existing_routes {
                if let Some(pid) = first_authenticated_patched_provider(llm, &normalized_providers)
                {
                    let model_id = pid.meta().default_model;
                    let routing = super::setup::ensure_obj(llm, "routing", "llm.routing")?;
                    for task in ["chat", "general"] {
                        routing.insert(
                            task.into(),
                            json!({ "provider": pid.as_route_name(), "model": model_id }),
                        );
                    }
                }
            }
        }
        Ok(())
    })
    .map_err(|error| ApiError::bad_request(sanitize_error(&error)))?;

    Ok(workspace_changed)
}
