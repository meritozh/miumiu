use super::setup::ensure_obj;
use super::{error::sanitize_error, RpcError};
use crate::llm::{
    registry::Registry,
    types::{RouteConfig, TaskType},
};
use miumiu_client::{MagpieOverride, MagpieSettingsView, SettingsSnapshot, UpdateSettingsRequest};
use plugin_config::{GatewayUrl, MagpieConfig, RuntimePaths};
use serde_json::{json, Map, Value};
use std::path::Path;

fn mask_api_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.chars().count() >= 10 {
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

    let configured = registry.configured();
    SettingsSnapshot {
        appearance,
        language,
        keymap: raw_disk.and_then(|mut disk| {
            serde_json::from_value(disk.get_mut("desktop")?.get_mut("keymap")?.take()).ok()
        }),
        workspace_root,
        chat_route,
        magpie: MagpieSettingsView {
            base_url: configured.base_url.map(|u| u.to_string()),
            api_key_masked: configured
                .api_key
                .as_ref()
                .filter(|k| !k.is_empty())
                .map(|k| mask_api_key(k.expose())),
        },
        data_root: paths.root.clone(),
    }
}

pub(super) fn override_config(
    mut saved: MagpieConfig,
    patch: &MagpieOverride,
) -> anyhow::Result<MagpieConfig> {
    if let Some(base) = &patch.base_url {
        saved.base_url = match base.trim() {
            "" => None,
            raw => Some(GatewayUrl::parse(raw).map_err(anyhow::Error::msg)?),
        };
    }
    if patch.clear_api_key {
        saved.api_key = None;
    } else if let Some(key) = patch
        .api_key
        .as_ref()
        .map(|k| k.expose().trim())
        .filter(|s| !s.is_empty())
    {
        saved.api_key = Some(key.into());
    }
    Ok(saved)
}

pub(super) fn apply_magpie(
    root: &mut Map<String, Value>,
    config: &MagpieConfig,
) -> anyhow::Result<()> {
    if config.is_empty() {
        root.remove("magpie");
    } else {
        root.insert("magpie".into(), serde_json::to_value(config)?);
    }
    Ok(())
}

fn apply_chat_route_update(
    llm: &mut Map<String, Value>,
    route: &RouteConfig,
) -> anyhow::Result<()> {
    let routing = ensure_obj(llm, "routing", "llm.routing")?;
    routing.insert("chat".into(), serde_json::to_value(route)?);
    routing
        .entry("general")
        .or_insert_with(|| json!({"model":route.model}));
    Ok(())
}

pub(super) fn persist_settings(
    paths: &RuntimePaths,
    workspace: &Path,
    request: &UpdateSettingsRequest,
    magpie: Option<&MagpieConfig>,
    route: Option<&RouteConfig>,
) -> Result<bool, RpcError> {
    if let Some(ref appearance) = request.appearance {
        if !matches!(appearance.as_str(), "system" | "light" | "dark") {
            return Err(RpcError::InvalidInput(format!(
                "appearance must be 'system', 'light', or 'dark', got '{appearance}'"
            )));
        }
    }
    let validated_workspace = match &request.workspace_root {
        Some(Some(root)) => Some(Some(
            plugin_config::validate_workspace_root(root)
                .map_err(|e| RpcError::InvalidInput(e.to_string()))?,
        )),
        Some(None) => Some(None),
        None => None,
    };
    let mut workspace_changed = false;
    super::setup::update_config_json(paths, |root| {
        apply_desktop(root, request)?;
        if let Some(target) = &validated_workspace {
            workspace_changed = set_workspace(root, workspace, target.as_deref());
        }
        if let Some(config) = magpie {
            apply_magpie(root, config)?;
        }
        if let Some(route) = route {
            let llm = ensure_obj(root, "llm", "llm configuration")?;
            apply_chat_route_update(llm, route)?;
        }
        Ok(())
    })
    .map_err(|error| RpcError::InvalidInput(sanitize_error(&error)))?;
    Ok(workspace_changed)
}

fn apply_desktop(
    root: &mut Map<String, Value>,
    request: &UpdateSettingsRequest,
) -> anyhow::Result<()> {
    if request.keymap.is_none() && request.appearance.is_none() && request.language.is_none() {
        return Ok(());
    }
    let desktop = ensure_obj(root, "desktop", "desktop configuration")?;
    if let Some(keymap) = &request.keymap {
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
    if let Some(appearance) = &request.appearance {
        desktop.insert("appearance".into(), json!(appearance));
    }
    if let Some(language) = request.language {
        desktop.insert("language".into(), json!(language));
    }
    Ok(())
}

fn set_workspace(root: &mut Map<String, Value>, live: &Path, target: Option<&Path>) -> bool {
    if let Some(path) = target {
        root.insert("workspaceRoot".into(), json!(path.to_string_lossy()));
        return path != live;
    }
    root.remove("workspaceRoot")
        .is_some_and(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_chat_preserves_an_independent_general_route() {
        let mut llm = json!({"routing":{"general":{"model":"independent"}}});
        let route = RouteConfig {
            model: "a/b".into(),
            reasoning_effort: None,
        };
        apply_chat_route_update(llm.as_object_mut().unwrap(), &route).unwrap();
        assert_eq!(llm["routing"]["chat"], json!({"model":"a/b"}));
        assert_eq!(llm["routing"]["general"]["model"], "independent");
    }

    #[test]
    fn testing_another_address_reuses_the_key_unless_explicitly_cleared() {
        let saved = MagpieConfig {
            api_key: Some("saved".into()),
            base_url: None,
        };
        let mut patch = MagpieOverride {
            base_url: Some("localhost:7".into()),
            ..Default::default()
        };
        let config = override_config(saved.clone(), &patch).unwrap();
        assert_eq!(config.api_key, saved.api_key);
        patch.clear_api_key = true;
        assert_eq!(override_config(saved, &patch).unwrap().api_key, None);
    }
}
