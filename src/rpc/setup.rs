use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::Context;
use serde_json::{json, Value};

use crate::memory::paths::RuntimePaths;
use miumiu_client::{ControlStatus, MagpieOverride, SetupRequest};
use plugin_config::MagpieConfig;

// Setup and Ready share this writer.
static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn read_configured_appearance(paths: &RuntimePaths) -> String {
    plugin_config::read_configured_appearance(paths).unwrap_or_else(|| "system".to_string())
}

pub(crate) fn build_control_status(paths: &RuntimePaths, needs_setup: bool) -> ControlStatus {
    ControlStatus {
        data_root: paths.root.clone(),
        needs_setup,
        appearance: read_configured_appearance(paths),
        language: plugin_config::read_configured_language(paths).unwrap_or_default(),
    }
}

/// Why the helper cannot start its runtime from the current files yet, if it can't.
pub(crate) fn validate_runtime_configuration(paths: &RuntimePaths) -> anyhow::Result<()> {
    if !std::path::Path::new(&paths.config).exists() {
        anyhow::bail!("configuration requires setup");
    }
    match plugin_config::load_config(paths)? {
        plugin_config::LoadConfigResult::Ok(_) => Ok(()),
        plugin_config::LoadConfigResult::StubWritten { .. } => {
            anyhow::bail!("configuration requires setup")
        }
    }
}

fn read_existing(paths: &RuntimePaths) -> anyhow::Result<Value> {
    match std::fs::read_to_string(&paths.config) {
        Ok(raw) => serde_json::from_str(&raw).context("invalid existing configuration"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(error) => Err(error.into()),
    }
}

/// Setup can repair an invalid URL or unknown fields, while probing without
/// an override preserves any valid saved destination.
fn setup_magpie(saved: Option<&Value>, patch: &MagpieOverride) -> anyhow::Result<MagpieConfig> {
    let mut saved = saved.cloned().unwrap_or_else(|| json!({}));
    if let Some(fields) = saved.as_object_mut() {
        if patch.base_url.is_some() {
            fields.remove("baseUrl");
        }
    }
    let base = match serde_json::from_value(saved) {
        Ok(cfg) => cfg,
        Err(_) if patch.base_url.is_some() => MagpieConfig::default(),
        Err(error) => return Err(error.into()),
    };
    super::settings::override_config(base, patch)
}

pub(super) fn probe_config(
    paths: &RuntimePaths,
    patch: &MagpieOverride,
) -> anyhow::Result<MagpieConfig> {
    setup_magpie(read_existing(paths)?.get("magpie"), patch)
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
    update_config_json(paths, |root| {
        anyhow::ensure!(!request.model.trim().is_empty(), "model must not be empty");
        let route = json!({"model":request.model.trim()});
        root.insert(
            "llm".into(),
            json!({"routing":{"chat":route,"general":route}}),
        );
        let magpie = setup_magpie(root.get("magpie"), &request.magpie)?;
        super::settings::apply_magpie(root, &magpie)?;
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

/// Persist a minimal validated configuration with empty `llm.routing` so the
/// user can skip initial onboarding and configure Magpie later in Settings.
pub(crate) fn persist_skip_setup(paths: &RuntimePaths) -> anyhow::Result<()> {
    update_config_json(paths, |root| {
        root.insert("llm".into(), json!({"routing":{}}));
        if root
            .get("magpie")
            .is_some_and(|value| serde_json::from_value::<MagpieConfig>(value.clone()).is_err())
        {
            root.remove("magpie");
        }
        Ok(())
    })
}

pub(crate) fn update_config_json<F>(paths: &RuntimePaths, mutate: F) -> anyhow::Result<()>
where
    F: FnOnce(&mut serde_json::Map<String, Value>) -> anyhow::Result<()>,
{
    let _guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let mut config = read_existing(paths)?;
    let root = config
        .as_object_mut()
        .context("configuration must be an object")?;
    if !root.contains_key("agents") {
        let agents = plugin_config::AgentProfilesConfig::default();
        root.insert("agents".into(), serde_json::to_value(agents)?);
    }
    mutate(root)?;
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
        let mut candidate_paths = paths.clone();
        candidate_paths.config = staging.to_string_lossy().into_owned();
        validate_runtime_configuration(&candidate_paths)?;
        std::fs::rename(&staging, target)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

#[cfg(test)]
pub(crate) fn choices() -> SetupRequest {
    SetupRequest {
        magpie: miumiu_client::MagpieOverride {
            base_url: Some("http://127.0.0.1:1".into()),
            api_key: Some("isolated-test-key".into()),
            clear_api_key: false,
        },
        model: "gpt-4o".into(),
        add_cua_mcp: false,
        cua_path: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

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
        let original = r#"{"customSetting": "preserve", "desktop":{"appearance":"system"}}"#;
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

        assert!(!std::path::Path::new(&paths.store_dir).exists());
    }

    #[test]
    fn setup_repairs_a_bad_address_without_losing_the_saved_key() {
        let bad = json!({"baseUrl":"bad:port","apiKey":"saved"});
        assert!(setup_magpie(Some(&bad), &Default::default()).is_err());
        let patch = MagpieOverride {
            base_url: Some("127.0.0.1:7".into()),
            ..Default::default()
        };
        let repaired = setup_magpie(Some(&bad), &patch).unwrap();
        assert_eq!(repaired.api_key.unwrap().expose(), "saved");
        assert_eq!(repaired.base_url.unwrap().to_string(), "http://127.0.0.1:7");

        let unknown = json!({"unknownField": true});
        let reset = setup_magpie(
            Some(&unknown),
            &MagpieOverride {
                base_url: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(reset.base_url.is_none());
    }

    #[test]
    fn skip_setup_drops_an_invalid_magpie_section() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        std::fs::write(
            &paths.config,
            json!({"llm":{"routing":{}},"magpie":{"baseUrl":"bad:port"}}).to_string(),
        )
        .unwrap();
        assert!(validate_runtime_configuration(&paths).is_err());
        persist_skip_setup(&paths).unwrap();
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        assert!(saved.get("magpie").is_none());
        validate_runtime_configuration(&paths).unwrap();
    }

    #[test]
    fn setup_replaces_legacy_routes_without_requiring_a_live_model() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_str().unwrap());
        let legacy =
            json!({"llm":{"providers":{"old":{}}},"custom":1,"magpie":{"baseUrl":"localhost:7"}});
        std::fs::write(&paths.config, legacy.to_string()).unwrap();
        assert!(validate_runtime_configuration(&paths).is_err());
        persist_skip_setup(&paths).unwrap();
        let read = || {
            serde_json::from_str::<Value>(&std::fs::read_to_string(&paths.config).unwrap()).unwrap()
        };
        assert_eq!(read()["llm"], json!({"routing":{}}));
        assert_eq!(read()["magpie"], legacy["magpie"]);
        let mut request = choices();
        request.magpie.base_url = Some(String::new());
        request.magpie.clear_api_key = true;
        persist_valid_choices(&paths, &request).unwrap();
        assert!(read().get("magpie").is_none());
        assert_eq!(read()["custom"], 1);
        assert_eq!(read()["llm"]["routing"]["general"]["model"], request.model);
        validate_runtime_configuration(&paths).unwrap();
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
