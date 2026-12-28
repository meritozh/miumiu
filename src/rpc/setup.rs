use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::Context;
use serde_json::{json, Value};

use crate::llm::types::ProviderId;
use crate::memory::paths::RuntimePaths;
use miumiu_client::{ControlStatus, SetupProviderOption, SetupRequest, API_VERSION};

// Both the setup-only server and the live daemon use this writer.
static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn setup_provider_options() -> Vec<SetupProviderOption> {
    ProviderId::ALL
        .iter()
        .map(|&pid| {
            let meta = pid.meta();
            SetupProviderOption {
                id: pid.as_route_name().to_string(),
                label: meta.label.to_string(),
                uses_subscription: pid.uses_subscription(),
                default_base_url: meta.default_base_url.to_string(),
                default_model: meta.default_model.to_string(),
            }
        })
        .collect()
}

pub(crate) fn read_configured_appearance(paths: &RuntimePaths) -> String {
    plugin_config::read_configured_appearance(paths).unwrap_or_else(|| "system".to_string())
}

pub(crate) fn build_control_status(paths: &RuntimePaths, needs_setup: bool) -> ControlStatus {
    ControlStatus {
        api_version: API_VERSION,
        data_root: paths.root.clone(),
        needs_setup,
        appearance: read_configured_appearance(paths),
        language: plugin_config::read_configured_language(paths).unwrap_or_default(),
        setup_providers: setup_provider_options(),
    }
}

/// Why the daemon cannot start its runtime from the current files yet, if it can't.
pub(crate) fn validate_runtime_configuration(paths: &RuntimePaths) -> anyhow::Result<()> {
    if !std::path::Path::new(&paths.config).exists() {
        anyhow::bail!("configuration requires setup");
    }
    let config = match plugin_config::load_config(paths)? {
        plugin_config::LoadConfigResult::Ok(config) => config,
        plugin_config::LoadConfigResult::StubWritten { .. } => {
            anyhow::bail!("configuration requires setup")
        }
    };

    let catalog_json = match std::fs::read_to_string(&paths.catalog) {
        Ok(json) => json,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::llm::catalog::BUNDLED_SEED.to_string()
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to read catalog at {}", paths.catalog));
        }
    };
    let mut catalog = crate::llm::catalog::parse_and_validate(&catalog_json)?;
    if let Ok(models) = crate::llm::codex::load_cached_models() {
        catalog.extend(models);
    }
    crate::llm::registry::Registry::build(catalog, &config.llm)?;
    Ok(())
}

pub(crate) fn ensure_obj<'a>(
    map: &'a mut serde_json::Map<String, Value>,
    key: &str,
    label: &str,
) -> anyhow::Result<&'a mut serde_json::Map<String, Value>> {
    map.entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .with_context(|| format!("{label} must be an object"))
}

pub(crate) fn persist_valid_choices(
    paths: &RuntimePaths,
    request: &SetupRequest,
) -> anyhow::Result<()> {
    persist_choices_impl(paths, request, true)
}

/// Persist a minimal validated configuration with empty `llm.routing` so the
/// user can skip initial onboarding and configure providers later in Settings.
pub(crate) fn persist_skip_setup(paths: &RuntimePaths) -> anyhow::Result<()> {
    update_config_json(paths, true, |root, _| {
        let llm = ensure_obj(root, "llm", "llm configuration")?;
        let providers = llm.entry("providers").or_insert_with(|| json!({}));
        anyhow::ensure!(providers.is_object(), "llm.providers must be an object");
        llm.insert("routing".into(), json!({}));
        Ok(())
    })
}

pub(crate) fn update_config_json<F>(
    paths: &RuntimePaths,
    validate: bool,
    mutate: F,
) -> anyhow::Result<()>
where
    F: FnOnce(&mut serde_json::Map<String, Value>, bool) -> anyhow::Result<()>,
{
    let _guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let (mut config, existing): (Value, bool) = match std::fs::read_to_string(&paths.config) {
        Ok(raw) => (
            serde_json::from_str(&raw).context("invalid existing configuration")?,
            true,
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (json!({}), false),
        Err(error) => return Err(error.into()),
    };
    let root = config
        .as_object_mut()
        .context("configuration must be an object")?;
    if !root.contains_key("agents") {
        let agents = plugin_config::AgentProfilesConfig::default();
        root.insert("agents".into(), serde_json::to_value(agents)?);
    }
    mutate(root, existing)?;
    let target = std::path::Path::new(&paths.config);
    let parent = target
        .parent()
        .context("configuration has no parent directory")?;
    std::fs::create_dir_all(parent)?;
    let staging = parent.join(format!(".config-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> anyhow::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)?;
        writeln!(file, "{}", serde_json::to_string_pretty(&config)?)?;
        file.sync_all()?;
        if validate {
            let mut candidate_paths = paths.clone();
            candidate_paths.config = staging.to_string_lossy().into_owned();
            validate_runtime_configuration(&candidate_paths)?;
        }
        std::fs::rename(&staging, target)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

fn persist_choices_impl(
    paths: &RuntimePaths,
    request: &SetupRequest,
    validate: bool,
) -> anyhow::Result<()> {
    update_config_json(paths, validate, |root, _| {
        anyhow::ensure!(!request.model.trim().is_empty(), "model must not be empty");
        {
            let llm = ensure_obj(root, "llm", "llm configuration")?;
            {
                let providers = ensure_obj(llm, "providers", "providers")?;
                let provider = ensure_obj(providers, request.provider.as_route_name(), "provider")?;
                if !request.provider.uses_subscription() {
                    if !request.api_key.is_empty() {
                        provider.insert("apiKey".into(), json!(request.api_key));
                    }
                    if !request.base_url.is_empty() {
                        provider.insert("baseUrl".into(), json!(request.base_url));
                    }
                }
            }
            let routing = ensure_obj(llm, "routing", "routing")?;
            for task in ["chat", "general"] {
                let route = ensure_obj(routing, task, "route")?;
                route.insert("provider".into(), json!(request.provider.as_route_name()));
                route.insert("model".into(), json!(request.model));
            }
        }
        if request.add_cua_mcp {
            if let Some(path) = &request.cua_path {
                let mcp = ensure_obj(root, "mcp", "mcp")?;
                let servers = ensure_obj(mcp, "servers", "MCP servers")?;
                servers.insert("cua-driver".into(), json!({
                    "command": path.to_string_lossy(), "args": ["mcp"],
                    "env": {
                        "HOME": std::env::var("HOME").unwrap_or_default(),
                        "PATH": std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".into())
                    }
                }));
            }
        }
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn choices() -> SetupRequest {
    SetupRequest {
        provider: ProviderId::OpenAi,
        api_key: "isolated-test-key".into(),
        base_url: "http://127.0.0.1:1".into(),
        model: "gpt-4o".into(),
        add_cua_mcp: false,
        cua_path: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn persist_unvalidated(paths: &RuntimePaths, request: &SetupRequest) -> anyhow::Result<()> {
        persist_choices_impl(paths, request, false)
    }

    /// The standard profile as an older config wrote it, with `workspace/read`
    /// granted under an instance id other than its feature.
    fn agents_with_read_instance(id: &str) -> Value {
        let profile = crate::features::standard_profile();
        let mut agents = serde_json::to_value(plugin_config::AgentProfilesConfig::from_profile(
            profile.clone(),
        ))
        .unwrap();
        agents["profiles"][profile.id.as_str()]["features"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["feature"] == crate::features::WORKSPACE_READ)
            .unwrap()["id"] = json!(id);
        agents
    }

    #[test]
    fn setup_uses_standard_grants_unless_profiles_are_explicit() {
        let fresh = tempfile::tempdir().unwrap();
        let old = tempfile::tempdir().unwrap();
        let fresh_paths = RuntimePaths::resolve(fresh.path().to_str().unwrap());
        let old_paths = RuntimePaths::resolve(old.path().to_str().unwrap());
        std::fs::write(&old_paths.config, r#"{"customSetting":"keep"}"#).unwrap();
        persist_valid_choices(&fresh_paths, &choices()).unwrap();
        persist_valid_choices(&old_paths, &choices()).unwrap();
        let read = |paths: &RuntimePaths| -> Value {
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap()
        };
        let new_config = read(&fresh_paths);
        let old_config = read(&old_paths);
        // A config without profiles gets the standard profile, whether new or existing.
        for config in [&new_config, &old_config] {
            let agents: plugin_config::AgentProfilesConfig =
                serde_json::from_value(config["agents"].clone()).unwrap();
            assert_eq!(
                agents.default_snapshot().unwrap(),
                crate::features::standard_profile().snapshot().unwrap()
            );
        }
        assert_eq!(old_config["customSetting"], "keep");

        let mut explicit = old_config;
        let mut profile = crate::features::standard_profile();
        profile.id = "personal".into();
        profile.revision = 41;
        profile
            .features
            .retain(|entry| entry.feature.as_str() == crate::features::WORKSPACE_READ);
        explicit["agents"] = json!({"defaultProfile":"personal","profiles":{"personal":profile},"runBudget":{"maxModelIterations":7}});
        std::fs::write(&old_paths.config, explicit.to_string()).unwrap();
        persist_valid_choices(&old_paths, &choices()).unwrap();
        assert_eq!(read(&old_paths)["agents"], explicit["agents"]);
    }

    #[test]
    fn validated_setup_rejects_invalid_cases_without_modifying_config_or_opening_stores() {
        // 1. Atomic write keeps 0600 permissions & preserves original on validation failure.
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let original = r#"{"customSetting": "preserve", "daemon":{"port":3141}}"#;
        std::fs::write(&paths.config, original).unwrap();
        let mut invalid = choices();
        invalid.model.clear();
        assert!(persist_valid_choices(&paths, &invalid).is_err());
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);
        persist_valid_choices(&paths, &choices()).unwrap();
        assert_eq!(
            std::fs::metadata(&paths.config)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // 2. A feature instance id is rejected without touching config.
        let mut cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        cfg["agents"] = agents_with_read_instance("setup-custom-read");
        let noncanonical = cfg.to_string();
        std::fs::write(&paths.config, &noncanonical).unwrap();
        assert!(validate_runtime_configuration(&paths).is_err());
        let err = persist_valid_choices(&paths, &choices())
            .unwrap_err()
            .to_string();
        assert!(err.contains("setup-custom-read") && err.contains(crate::features::WORKSPACE_READ));
        assert_eq!(
            std::fs::read_to_string(&paths.config).unwrap(),
            noncanonical
        );

        // 3. Invalid catalog rejects readiness and submission without replacing catalog or opening stores.
        let cat_dir = tempfile::tempdir().unwrap();
        let cat_paths = RuntimePaths::resolve(cat_dir.path().to_str().unwrap());
        persist_unvalidated(&cat_paths, &choices()).unwrap();
        assert!(validate_runtime_configuration(&cat_paths).is_ok());
        std::fs::create_dir(&cat_paths.catalog_dir).unwrap();
        let mut catalog: Value = serde_json::from_str(crate::llm::catalog::BUNDLED_SEED).unwrap();
        catalog[0]["limit"]["context"] = json!(0);
        for bad_catalog in ["invalid JSON".to_string(), catalog.to_string()] {
            std::fs::write(&cat_paths.catalog, &bad_catalog).unwrap();
            assert!(validate_runtime_configuration(&cat_paths).is_err());
            assert!(persist_valid_choices(&cat_paths, &choices()).is_err());
        }
        assert!(!std::path::Path::new(&cat_paths.state_dir).exists());
    }

    #[test]
    fn setup_validates_models_overrides_and_blacklists() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        let mut req = choices();
        req.provider = ProviderId::OpenAi;
        req.model = "openai/gpt-4o".into();
        persist_unvalidated(&paths, &req).unwrap();
        assert!(validate_runtime_configuration(&paths).is_err());
        assert!(persist_valid_choices(&paths, &req).is_err());

        req.model = "gpt-4o".into();
        persist_valid_choices(&paths, &req).unwrap();
        assert!(validate_runtime_configuration(&paths).is_ok());

        std::fs::create_dir(&paths.catalog_dir).unwrap();
        std::fs::write(&paths.catalog, "[]").unwrap();
        assert!(validate_runtime_configuration(&paths).is_err());
        let mut cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        cfg["llm"]["providers"]["openai"]["models"] =
            json!({ "gpt-4o": { "limit": { "context": 128000, "output": 16384 } } });
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        assert!(validate_runtime_configuration(&paths).is_ok());
        cfg["llm"]["providers"]["openai"]["blacklist"] = json!(["gpt-4o"]);
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        assert!(validate_runtime_configuration(&paths).is_err());
        assert!(persist_valid_choices(&paths, &req).is_err());
        assert!(!std::path::Path::new(&paths.state_dir).exists());
    }

    #[test]
    fn skip_setup_writes_unconfigured_config_and_preserves_validation() {
        let fresh = tempfile::tempdir().unwrap();
        let fresh_paths = RuntimePaths::resolve(fresh.path().to_str().unwrap());
        assert!(validate_runtime_configuration(&fresh_paths).is_err());
        persist_skip_setup(&fresh_paths).unwrap();
        assert!(validate_runtime_configuration(&fresh_paths).is_ok());
        assert_eq!(
            std::fs::metadata(&fresh_paths.config)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let bad = tempfile::tempdir().unwrap();
        let bad_paths = RuntimePaths::resolve(bad.path().to_str().unwrap());
        let bad_raw =
            json!({ "agents": agents_with_read_instance("skip-custom-read") }).to_string();
        std::fs::write(&bad_paths.config, &bad_raw).unwrap();
        assert!(persist_skip_setup(&bad_paths).is_err());
        assert_eq!(std::fs::read_to_string(&bad_paths.config).unwrap(), bad_raw);
    }
}
