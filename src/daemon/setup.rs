use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;

use anyhow::Context;
use axum::extract::{DefaultBodyLimit, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use crate::composition::{Bundle, DefaultBundle};
use crate::daemon::protocol::{
    ControlStatus, SetupProviderOption, SetupRequest, SetupResponse, DAEMON_API_VERSION,
};
use crate::llm::types::ProviderId;
use crate::memory::paths::RuntimePaths;

// Both the setup-only server and the live daemon use this writer.
static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn setup_providers() -> &'static [ProviderId] {
    DefaultBundle::compiled_providers()
}

pub(crate) fn provider_display_name(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Codex => "Codex (ChatGPT)",
        ProviderId::Anthropic => "Anthropic",
        ProviderId::OpenAi => "OpenAI",
        ProviderId::OpenRouter => "OpenRouter",
        ProviderId::DeepSeek => "DeepSeek",
        ProviderId::ZAi => "Z.AI",
        ProviderId::ZAiAnthropic => "Z.AI Anthropic",
        ProviderId::Custom => "Custom Responses",
    }
}

pub(crate) fn default_base_url(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::OpenAi => "https://api.openai.com/v1",
        ProviderId::Anthropic => "https://api.anthropic.com",
        ProviderId::OpenRouter => "https://openrouter.ai/api/v1",
        ProviderId::DeepSeek => "https://api.deepseek.com",
        ProviderId::ZAi => "https://api.z.ai/api/paas/v4",
        ProviderId::ZAiAnthropic => "https://api.z.ai/api/anthropic",
        ProviderId::Codex | ProviderId::Custom => "",
    }
}

pub(crate) fn setup_provider_options() -> Vec<SetupProviderOption> {
    setup_providers()
        .iter()
        .map(|&pid| SetupProviderOption {
            id: pid.as_route_name().to_string(),
            label: provider_display_name(pid).to_string(),
            uses_subscription: pid.uses_subscription(),
            default_base_url: default_base_url(pid).to_string(),
            default_model: crate::transport::setup::default_model_for(pid).to_string(),
        })
        .collect()
}

pub(crate) fn read_configured_appearance(paths: &RuntimePaths) -> String {
    std::fs::read_to_string(&paths.config)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|val| {
            val.get("desktop")
                .and_then(|d| d.get("appearance"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|s| matches!(s.as_str(), "system" | "light" | "dark"))
        .unwrap_or_else(|| "system".to_string())
}

pub(crate) fn build_control_status(paths: &RuntimePaths, needs_setup: bool) -> ControlStatus {
    ControlStatus {
        api_version: DAEMON_API_VERSION,
        data_root: paths.root.clone(),
        needs_setup,
        appearance: read_configured_appearance(paths),
        setup_providers: setup_provider_options(),
    }
}

pub(crate) fn runtime_configuration_ready(paths: &RuntimePaths) -> bool {
    validate_runtime_configuration(paths).is_ok()
}

fn validate_runtime_configuration(paths: &RuntimePaths) -> anyhow::Result<()> {
    if !std::path::Path::new(&paths.config).exists() {
        anyhow::bail!("configuration requires setup");
    }
    let config = match crate::runtime::config::load_config_for_profile(
        paths,
        &DefaultBundle::default_profile(),
    )? {
        crate::runtime::config::LoadConfigResult::Ok(config) => config,
        crate::runtime::config::LoadConfigResult::StubWritten { .. } => {
            anyhow::bail!("configuration requires setup")
        }
    };
    crate::composition::bundle::validate_bundle_config::<DefaultBundle>(&config)?;
    config
        .llm
        .validate_memory_route_trust()
        .map_err(anyhow::Error::msg)?;

    // Match the runtime catalog and Registry::build rules without seeding a
    // catalog file, opening stores, or starting providers. Both readiness and
    // staged setup choices pass through this same validation path.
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
    // Runtime also appends the read-only Codex cache on a best-effort basis.
    if let Ok(models) = crate::llm::codex::load_cached_models() {
        catalog.extend(models);
    }
    crate::llm::registry::Registry::build(catalog, &config.llm)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn persist_choices(paths: &RuntimePaths, request: &SetupRequest) -> anyhow::Result<()> {
    persist_choices_impl(paths, request, false)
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
        let llm = root.entry("llm").or_insert_with(|| json!({}));
        let llm = llm
            .as_object_mut()
            .context("llm configuration must be an object")?;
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
        let template = DefaultBundle::default_profile();
        let agents = if existing {
            crate::runtime::config::AgentProfilesConfig::for_legacy_config(&template)?
        } else {
            crate::runtime::config::AgentProfilesConfig::from_profile(template)
        };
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
            if target.exists() {
                let backup_path = parent.join(format!(
                    "config.{}-{}.bak",
                    chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ"),
                    uuid::Uuid::new_v4(),
                ));
                let mut backup = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(backup_path)?;
                backup.write_all(&std::fs::read(target)?)?;
                backup.sync_all()?;
            }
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
    if validate {
        anyhow::ensure!(
            setup_providers().contains(&request.provider),
            "LLM provider `{}` is not compiled into bundle `{}`",
            request.provider,
            DefaultBundle::name()
        );
    }
    update_config_json(paths, validate, |root, _| {
        let llm = root.entry("llm").or_insert_with(|| json!({}));
        let llm = llm
            .as_object_mut()
            .context("llm configuration must be an object")?;
        let providers = llm.entry("providers").or_insert_with(|| json!({}));
        let providers = providers
            .as_object_mut()
            .context("providers must be an object")?;
        let provider = providers
            .entry(request.provider.as_route_name())
            .or_insert_with(|| json!({}));
        let provider = provider
            .as_object_mut()
            .context("provider must be an object")?;
        if !request.provider.uses_subscription() {
            if !request.api_key.is_empty() {
                provider.insert("apiKey".into(), json!(request.api_key));
            }
            if !request.base_url.is_empty() {
                provider.insert("baseUrl".into(), json!(request.base_url));
            }
        }
        anyhow::ensure!(!request.model.trim().is_empty(), "model must not be empty");
        let routing = llm.entry("routing").or_insert_with(|| json!({}));
        let routing = routing
            .as_object_mut()
            .context("routing must be an object")?;
        for task in ["chat", "memory_dream", "memory_lawyer", "general"] {
            let route = routing.entry(task).or_insert_with(|| json!({}));
            let route = route.as_object_mut().context("route must be an object")?;
            route.insert("provider".into(), json!(request.provider.as_route_name()));
            route.insert("model".into(), json!(request.model));
        }
        if request.add_cua_mcp {
            if let Some(path) = &request.cua_path {
                let mcp = root.entry("mcp").or_insert_with(|| json!({}));
                let mcp = mcp.as_object_mut().context("mcp must be an object")?;
                let servers = mcp.entry("servers").or_insert_with(|| json!({}));
                let servers = servers
                    .as_object_mut()
                    .context("MCP servers must be an object")?;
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

#[derive(Clone)]
struct SetupState {
    paths: RuntimePaths,
    completed: mpsc::Sender<()>,
}

async fn apply(
    State(state): State<Arc<SetupState>>,
    Json(request): Json<SetupRequest>,
) -> Response {
    if let Err(error) = persist_valid_choices(&state.paths, &request) {
        return super::server::setup_error(&error);
    }
    // A valid configuration lets this same daemon proceed to constructing Runtime.
    if !runtime_configuration_ready(&state.paths) {
        return super::server::setup_error(&anyhow::anyhow!(
            "saved configuration is not ready for the compiled bundle"
        ));
    }
    let _ = state.completed.try_send(());
    Json(SetupResponse {
        saved: true,
        restart_required: false,
    })
    .into_response()
}

async fn skip(State(state): State<Arc<SetupState>>) -> Response {
    if let Err(error) = persist_skip_setup(&state.paths) {
        return super::server::setup_error(&error);
    }
    if !runtime_configuration_ready(&state.paths) {
        return super::server::setup_error(&anyhow::anyhow!(
            "saved configuration is not ready for the compiled bundle"
        ));
    }
    let _ = state.completed.try_send(());
    Json(SetupResponse {
        saved: true,
        restart_required: false,
    })
    .into_response()
}

/// Own the control socket while configuration is incomplete. On success keep
/// that same socket reserved while Runtime initializes, then give it to the
/// production server. No runtime or memory database is opened by setup.
pub(crate) async fn serve_until_configured(
    paths: &RuntimePaths,
    shutdown: &mut watch::Receiver<bool>,
) -> anyhow::Result<Option<tokio::net::TcpListener>> {
    let config = crate::runtime::config::load_daemon_config(paths)?;
    let capability =
        super::memory_wire::load_or_create_capability(&paths.memory_operator_capability())?;
    let (completed, mut receiver) = mpsc::channel(1);
    let state = Arc::new(SetupState {
        paths: paths.clone(),
        completed,
    });
    let app = Router::new()
        .route(
            "/health",
            get(|| async {
                Json(json!({
                    "status":"setup", "version":env!("CARGO_PKG_VERSION"), "pid":std::process::id()
                }))
            }),
        )
        .route(
            "/v1/setup/status",
            get(|State(state): State<Arc<SetupState>>| async move {
                Json(build_control_status(&state.paths, true))
            }),
        )
        .route("/v1/setup", post(apply))
        .route("/v1/setup/skip", post(skip))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            super::server::AuthState {
                general_token: config.auth_token.or_else(|| {
                    std::env::var("MIUMIU_DAEMON_TOKEN")
                        .ok()
                        .filter(|token| !token.is_empty())
                }),
                memory_operator_capability: capability,
                data_root: paths.root.clone(),
            },
            super::server::auth_middleware,
        ))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, config.port))
        .await?
        .into_std()?;
    // Axum drops its listener when setup drains. The duplicate descriptor keeps
    // the port owned continuously, including all of Runtime initialization.
    let retained = tokio::net::TcpListener::from_std(listener.try_clone()?)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let configured = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let completed_flag = configured.clone();
    let mut shutdown = shutdown.clone();
    axum::serve(listener, app).with_graceful_shutdown(async move {
        tokio::select! {
            _ = receiver.recv() => { completed_flag.store(true, std::sync::atomic::Ordering::SeqCst); }
            _ = shutdown.changed() => {}
        }
    }).await?;
    Ok(configured
        .load(std::sync::atomic::Ordering::SeqCst)
        .then_some(retained))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn choices() -> SetupRequest {
        SetupRequest {
            provider: crate::llm::types::ProviderId::OpenRouter,
            api_key: "isolated-test-key".into(),
            base_url: "http://127.0.0.1:1".into(),
            model: "openai/gpt-5-chat".into(),
            add_cua_mcp: false,
            cua_path: None,
        }
    }

    #[test]
    fn setup_distinguishes_new_configs_legacy_grants_and_explicit_profiles() {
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
        let new_agents: crate::runtime::config::AgentProfilesConfig =
            serde_json::from_value(new_config["agents"].clone()).unwrap();
        let old_agents: crate::runtime::config::AgentProfilesConfig =
            serde_json::from_value(old_config["agents"].clone()).unwrap();
        assert_eq!(
            new_agents.default_snapshot().unwrap(),
            DefaultBundle::default_profile().snapshot().unwrap()
        );
        assert!(!old_agents
            .default_snapshot()
            .unwrap()
            .contains_feature_id(crate::features::ORCHESTRATION_WORK));
        assert_eq!(old_agents.profiles[&old_agents.default_profile].revision, 1);
        assert_eq!(old_config["customSetting"], "keep");
        // A later model setup must not replace an explicitly saved profile,
        // including its custom identity, revision, subset, and run budget.
        let mut explicit = old_config;
        let mut profile = crate::features::minimal_profile();
        profile.id = "personal".into();
        profile.revision = 41;
        profile.features.truncate(1);
        explicit["agents"] = json!({"defaultProfile":"personal","profiles":{"personal":profile},"runBudget":{"maxModelIterations":7}});
        std::fs::write(&old_paths.config, explicit.to_string()).unwrap();
        persist_valid_choices(&old_paths, &choices()).unwrap();
        assert_eq!(read(&old_paths)["agents"], explicit["agents"]);
    }

    #[test]
    fn validated_setup_preserves_invalid_target_and_backs_up_successful_change() {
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
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        assert_eq!(saved["customSetting"], "preserve");
        assert_eq!(
            std::fs::metadata(&paths.config)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let backups = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "bak")
            })
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read_to_string(backups[0].path()).unwrap(),
            original
        );
        assert_eq!(
            backups[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn noncanonical_profile_instance_is_rejected_without_rewriting_grants() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        persist_choices(&paths, &choices()).unwrap();
        assert!(runtime_configuration_ready(&paths));

        let mut profile = DefaultBundle::default_profile();
        let instance = profile
            .features
            .iter_mut()
            .find(|instance| instance.feature.as_str() == crate::features::WORKSPACE_READ)
            .unwrap();
        let custom_id = "setup-custom-read";
        instance.id = crate::features::FeatureInstanceId::new(custom_id).unwrap();
        profile
            .snapshot()
            .expect("generic profiles still support custom instances");
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        config["agents"] = serde_json::to_value(
            crate::runtime::config::AgentProfilesConfig::from_profile(profile),
        )
        .unwrap();
        let original = config.to_string();
        std::fs::write(&paths.config, &original).unwrap();

        assert!(!runtime_configuration_ready(&paths));
        for error in [
            validate_runtime_configuration(&paths).unwrap_err(),
            persist_valid_choices(&paths, &choices()).unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(message.contains(custom_id), "{message}");
            assert!(
                message.contains(crate::features::WORKSPACE_READ),
                "{message}"
            );
        }
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);
        assert_eq!(
            std::fs::read_dir(temp.path()).unwrap().count(),
            1,
            "rejection must not rewrite grants or create staging files, backups, catalog or stores"
        );
    }

    #[cfg(feature = "bundle-standard")]
    #[test]
    fn invalid_existing_model_requires_setup_and_can_be_repaired_without_opening_stores() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        let mut request = choices();
        request.provider = crate::llm::types::ProviderId::OpenAi;
        request.model = "openai/gpt-4o".into();
        persist_choices(&paths, &request).unwrap();
        let original = std::fs::read_to_string(&paths.config).unwrap();
        let crate::runtime::config::LoadConfigResult::Ok(config) =
            crate::runtime::config::load_config_for_profile(
                &paths,
                &DefaultBundle::default_profile(),
            )
            .unwrap()
        else {
            panic!("existing config must pass profile validation");
        };
        crate::composition::bundle::validate_bundle_config::<DefaultBundle>(&config).unwrap();
        let error = validate_runtime_configuration(&paths).unwrap_err();
        assert!(error
            .to_string()
            .contains("not in the catalog or any override"));
        assert!(!runtime_configuration_ready(&paths));
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);

        request.model = "gpt-4o".into();
        persist_valid_choices(&paths, &request).unwrap();
        assert!(runtime_configuration_ready(&paths));
        let backup = std::fs::read_dir(temp.path())
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| entry.path().extension().is_some_and(|ext| ext == "bak"))
            .unwrap();
        assert_eq!(std::fs::read_to_string(backup.path()).unwrap(), original);
        assert!(!std::path::Path::new(&paths.catalog_dir).exists());
        assert!(!std::path::Path::new(&paths.state_dir).exists());
    }

    #[cfg(feature = "bundle-standard")]
    #[test]
    fn invalid_model_submission_preserves_existing_or_missing_configuration() {
        for existing in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
            let mut request = choices();
            request.provider = crate::llm::types::ProviderId::OpenAi;
            request.model = "gpt-4o".into();
            if existing {
                persist_choices(&paths, &request).unwrap();
                assert!(runtime_configuration_ready(&paths));
            }
            let original = std::fs::read(&paths.config).ok();
            request.api_key = "rejected-test-key".into();
            request.model = "openai/gpt-4o".into();
            let error = persist_valid_choices(&paths, &request).unwrap_err();
            assert!(error
                .to_string()
                .contains("not in the catalog or any override"));
            assert_eq!(std::fs::read(&paths.config).ok(), original);
            assert_eq!(
                std::fs::read_dir(temp.path()).unwrap().count(),
                usize::from(existing),
                "invalid choices must leave no staging file, backup, catalog or stores"
            );
        }
    }

    #[test]
    fn invalid_catalog_rejects_readiness_and_submission_without_replacing_files() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        persist_choices(&paths, &choices()).unwrap();
        let original = std::fs::read_to_string(&paths.config).unwrap();
        assert!(runtime_configuration_ready(&paths));
        assert!(!std::path::Path::new(&paths.catalog_dir).exists());
        std::fs::create_dir(&paths.catalog_dir).unwrap();
        let mut catalog: Value = serde_json::from_str(crate::llm::catalog::BUNDLED_SEED).unwrap();
        catalog[0]["limit"]["context"] = json!(0);
        for invalid in ["invalid JSON".to_string(), catalog.to_string()] {
            std::fs::write(&paths.catalog, &invalid).unwrap();
            assert!(!runtime_configuration_ready(&paths));
            assert!(persist_valid_choices(&paths, &choices()).is_err());
            assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&paths.catalog).unwrap(), invalid);
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
        }
        assert!(!std::path::Path::new(&paths.state_dir).exists());
    }

    #[cfg(feature = "bundle-standard")]
    #[test]
    fn setup_uses_user_catalog_and_registry_overrides_and_filters() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        let mut request = choices();
        request.provider = crate::llm::types::ProviderId::OpenAi;
        request.model = "gpt-4o".into();
        persist_choices(&paths, &request).unwrap();
        std::fs::create_dir(&paths.catalog_dir).unwrap();
        std::fs::write(&paths.catalog, "[]").unwrap();
        assert!(
            !runtime_configuration_ready(&paths),
            "user catalog replaces the seed"
        );
        assert!(persist_valid_choices(&paths, &request).is_err());

        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        config["llm"]["providers"]["openai"]["models"] = json!({
            "gpt-4o": {"limit":{"context":128000,"output":16384}}
        });
        std::fs::write(&paths.config, config.to_string()).unwrap();
        assert!(
            runtime_configuration_ready(&paths),
            "complete overrides remain valid"
        );
        persist_valid_choices(&paths, &request).unwrap();

        config["llm"]["providers"]["openai"]["blacklist"] = json!(["gpt-4o"]);
        let original = config.to_string();
        std::fs::write(&paths.config, &original).unwrap();
        assert!(
            !runtime_configuration_ready(&paths),
            "model filters still apply"
        );
        assert!(persist_valid_choices(&paths, &request).is_err());
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&paths.catalog).unwrap(), "[]");
        assert!(!std::path::Path::new(&paths.state_dir).exists());
    }

    #[cfg(all(
        not(feature = "bundle-standard"),
        any(feature = "bundle-minimal", feature = "bundle-research")
    ))]
    #[test]
    fn unsupported_provider_is_rejected_before_writing_and_is_not_runtime_ready() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        let original = r#"{"customSetting":"preserve"}"#;
        std::fs::write(&paths.config, original).unwrap();
        let mut unsupported = choices();
        unsupported.provider = crate::llm::types::ProviderId::OpenAi;
        let error = persist_valid_choices(&paths, &unsupported).unwrap_err();
        assert!(error.to_string().contains("not compiled"));
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), original);
        assert_eq!(
            std::fs::read_dir(temp.path()).unwrap().count(),
            1,
            "rejected setup must not create staging files or backups"
        );

        persist_valid_choices(&paths, &choices()).unwrap();
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        config["llm"]["providers"]["openai"] = json!({"apiKey":"isolated-test-key"});
        for route in config["llm"]["routing"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            route["provider"] = json!("openai");
        }
        let saved = config.to_string();
        std::fs::write(&paths.config, &saved).unwrap();
        assert!(
            !runtime_configuration_ready(&paths),
            "readiness must reject providers absent from the compiled bundle"
        );
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), saved);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_agents_enters_setup_until_explicit_choices_repair_configuration() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        let route = json!({"provider":"openrouter","model":"openai/gpt-5-chat"});
        let original = json!({
            "customSetting":"preserve",
            "daemon":{"port":port},
            "llm":{
                "providers":{"openrouter":{"apiKey":"isolated-test-key","baseUrl":"http://127.0.0.1:1"}},
                "routing":{"chat":route,"memory_dream":route,"memory_lawyer":route,"general":route}
            }
        }).to_string();
        std::fs::write(&paths.config, &original).unwrap();
        let old_data = temp.path().join("old-data.marker");
        std::fs::write(&old_data, b"preserve original data").unwrap();
        assert!(matches!(
            crate::runtime::config::load_config(&paths),
            Ok(crate::runtime::config::LoadConfigResult::Ok(_))
        ));
        assert!(
            !runtime_configuration_ready(&paths),
            "daemon readiness must use the same agents requirement as Runtime"
        );

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let daemon_paths = paths.clone();
        let daemon = tokio::spawn(async move {
            crate::daemon::r#loop::run_daemon_loop(daemon_paths, shutdown_rx).await
        });
        assert!(
            crate::daemon::client::poll_health(port, 5000).await,
            "legacy config must expose setup instead of failing Runtime startup"
        );
        let health: Value = reqwest::get(format!("http://127.0.0.1:{port}/health"))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(health["status"], "setup");
        assert_eq!(
            std::fs::read_to_string(&paths.config).unwrap(),
            original,
            "entering setup must not migrate existing configuration"
        );
        assert!(!std::path::Path::new(&paths.memory_store_dir).exists());
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), daemon)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let (completed, mut completion) = mpsc::channel(1);
        let response = apply(
            State(Arc::new(SetupState {
                paths: paths.clone(),
                completed,
            })),
            Json(choices()),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert!(completion.try_recv().is_ok());
        assert!(runtime_configuration_ready(&paths));
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        assert!(saved.get("agents").is_some());
        assert_eq!(saved["customSetting"], "preserve");
        assert_eq!(std::fs::read(&old_data).unwrap(), b"preserve original data");
        assert!(!std::path::Path::new(&paths.memory_store_dir).exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_listener_authenticates_and_hands_off_without_opening_memory() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        std::fs::write(&paths.config, json!({"daemon":{"port":port}}).to_string()).unwrap();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let server_paths = paths.clone();
        let server =
            tokio::spawn(
                async move { serve_until_configured(&server_paths, &mut shutdown_rx).await },
            );
        assert!(crate::daemon::client::poll_health(port, 5000).await);
        let unauthenticated = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/v1/setup"))
            .header(
                crate::daemon::protocol::DAEMON_API_VERSION_HEADER,
                DAEMON_API_VERSION,
            )
            .json(&choices())
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);
        let capability =
            super::super::memory_wire::read_capability(&paths.memory_operator_capability())
                .unwrap();
        let plain_health = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/health"))
            .send()
            .await
            .unwrap();
        assert!(plain_health
            .headers()
            .get(miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER)
            .is_none());
        let nonce = "setup-nonce-0123456789";
        let setup_health = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/health"))
            .header(miumiu_contracts::daemon::DAEMON_HEALTH_NONCE_HEADER, nonce)
            .send()
            .await
            .unwrap();
        let setup_proof = setup_health
            .headers()
            .get(miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(miumiu_contracts::daemon::verify_daemon_identity_proof(
            &capability,
            DAEMON_API_VERSION,
            &paths.root,
            nonce,
            setup_proof,
        ));
        let client =
            crate::daemon::client::DaemonClient::connected_for_test(port, capability.clone());
        let status: ControlStatus = client.get_json("/v1/setup/status", &[]).await.unwrap();
        assert_eq!(status.data_root, paths.root);
        assert!(status.needs_setup);
        assert_eq!(status.appearance, "system");
        assert!(!status.setup_providers.is_empty());
        let result: SetupResponse = client.post_json("/v1/setup", &choices()).await.unwrap();
        assert!(result.saved);
        assert!(!result.restart_required);
        let retained = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .expect("configured setup must retain its listening socket");
        assert!(!std::path::Path::new(&paths.memory_store_dir).exists());
        assert_eq!(retained.local_addr().unwrap().port(), port);
        let duplicate_bind = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap_err();
        assert_eq!(
            duplicate_bind.kind(),
            std::io::ErrorKind::AddrInUse,
            "the setup socket must stay reserved before Runtime is initialized"
        );

        let runtime = Arc::new(
            crate::runtime::chat_runtime::Runtime::start::<DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let duplicate_bind = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap_err();
        assert_eq!(
            duplicate_bind.kind(),
            std::io::ErrorKind::AddrInUse,
            "Runtime initialization must not release the retained setup socket"
        );
        let (production_shutdown, production_rx) = watch::channel(false);
        let production = super::super::server::ChatServer::start_with_listener(
            runtime.clone(),
            retained,
            None,
            capability.clone(),
            production_rx,
        )
        .await
        .unwrap();
        assert_eq!(production.port, port);
        let prod_nonce = "prod-nonce-0123456789";
        let prod_health = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/health"))
            .header(
                miumiu_contracts::daemon::DAEMON_HEALTH_NONCE_HEADER,
                prod_nonce,
            )
            .send()
            .await
            .unwrap();
        let prod_proof = prod_health
            .headers()
            .get(miumiu_contracts::daemon::DAEMON_IDENTITY_PROOF_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap();
        assert!(miumiu_contracts::daemon::verify_daemon_identity_proof(
            &capability,
            DAEMON_API_VERSION,
            &paths.root,
            prod_nonce,
            prod_proof,
        ));
        let bootstrap = client.bootstrap().await.unwrap();
        assert_eq!(bootstrap.data_root, paths.root);
        assert_eq!(bootstrap.api_version, DAEMON_API_VERSION);
        production_shutdown.send(true).unwrap();
        production
            .wait_for_shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        runtime
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
    }

    #[test]
    fn skip_setup_writes_unconfigured_config_and_preserves_validation() {
        use std::os::unix::fs::PermissionsExt;

        // Fresh install: missing config starts not-ready without writing a stub,
        // and persist_skip_setup writes a valid 0600 unconfigured config.
        let fresh = tempfile::tempdir().unwrap();
        let fresh_paths = RuntimePaths::resolve(fresh.path().to_str().unwrap());
        assert!(!runtime_configuration_ready(&fresh_paths));
        assert!(!std::path::Path::new(&fresh_paths.config).exists());
        persist_skip_setup(&fresh_paths).unwrap();
        assert!(runtime_configuration_ready(&fresh_paths));
        assert_eq!(
            std::fs::metadata(&fresh_paths.config)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&fresh_paths.config).unwrap()).unwrap();
        assert_eq!(saved["llm"]["routing"], json!({}));

        // Legacy/custom config preserves existing non-routing fields while clearing broken routes.
        let legacy = tempfile::tempdir().unwrap();
        let legacy_paths = RuntimePaths::resolve(legacy.path().to_str().unwrap());
        std::fs::write(
            &legacy_paths.config,
            json!({
                "customSetting": "keep",
                "llm": {
                    "providers": { "openrouter": { "apiKey": "" } },
                    "routing": { "chat": { "provider": "openrouter", "model": "m" } }
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(!runtime_configuration_ready(&legacy_paths));
        persist_skip_setup(&legacy_paths).unwrap();
        assert!(runtime_configuration_ready(&legacy_paths));
        let legacy_saved: Value =
            serde_json::from_str(&std::fs::read_to_string(&legacy_paths.config).unwrap()).unwrap();
        assert_eq!(legacy_saved["customSetting"], "keep");
        assert_eq!(legacy_saved["llm"]["routing"], json!({}));

        // Noncanonical feature instance is still rejected without touching config.
        let bad = tempfile::tempdir().unwrap();
        let bad_paths = RuntimePaths::resolve(bad.path().to_str().unwrap());
        let mut profile = DefaultBundle::default_profile();
        profile
            .features
            .iter_mut()
            .find(|instance| instance.feature.as_str() == crate::features::WORKSPACE_READ)
            .unwrap()
            .id = crate::features::FeatureInstanceId::new("skip-custom-read").unwrap();
        let bad_raw = json!({
            "agents": crate::runtime::config::AgentProfilesConfig::from_profile(profile)
        })
        .to_string();
        std::fs::write(&bad_paths.config, &bad_raw).unwrap();
        assert!(persist_skip_setup(&bad_paths).is_err());
        assert_eq!(std::fs::read_to_string(&bad_paths.config).unwrap(), bad_raw);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn setup_skip_hands_off_listener_to_runtime_without_provider_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        std::fs::write(&paths.config, json!({"daemon":{"port":port}}).to_string()).unwrap();

        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let server_paths = paths.clone();
        let server =
            tokio::spawn(
                async move { serve_until_configured(&server_paths, &mut shutdown_rx).await },
            );
        assert!(crate::daemon::client::poll_health(port, 5000).await);

        let capability =
            super::super::memory_wire::read_capability(&paths.memory_operator_capability())
                .unwrap();
        let client =
            crate::daemon::client::DaemonClient::connected_for_test(port, capability.clone());
        let result: SetupResponse = client.post_json("/v1/setup/skip", &json!({})).await.unwrap();
        assert!(result.saved);
        assert!(!result.restart_required);

        let retained = tokio::time::timeout(std::time::Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .expect("skipping setup must hand off listening socket to Runtime");

        let runtime = Arc::new(
            crate::runtime::chat_runtime::Runtime::start::<DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let (production_shutdown, production_rx) = watch::channel(false);
        let production = super::super::server::ChatServer::start_with_listener(
            runtime.clone(),
            retained,
            None,
            capability,
            production_rx,
        )
        .await
        .unwrap();

        let bootstrap = client.bootstrap().await.unwrap();
        assert!(bootstrap.chat_route.is_none());
        let status: ControlStatus = client.get_json("/v1/setup/status", &[]).await.unwrap();
        assert!(!status.needs_setup);

        production_shutdown.send(true).unwrap();
        production
            .wait_for_shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        runtime
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
    }
}
