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
    load_or_create_capability, ControlStatus, SetupProviderOption, SetupRequest, SetupResponse,
    DAEMON_API_VERSION,
};
use crate::llm::types::ProviderId;
use crate::memory::paths::RuntimePaths;

// Both the setup-only server and the live daemon use this writer.
static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn setup_providers() -> &'static [ProviderId] {
    DefaultBundle::compiled_providers()
}

pub(crate) fn setup_provider_options() -> Vec<SetupProviderOption> {
    setup_providers()
        .iter()
        .map(|&pid| {
            let meta = pid.meta();
            SetupProviderOption {
                id: pid.as_route_name().to_string(),
                label: meta.label.to_string(),
                uses_subscription: pid.uses_subscription(),
                default_base_url: meta.default_base_url.to_string(),
                default_model: crate::transport::setup::default_model_for(pid).to_string(),
            }
        })
        .collect()
}

pub(crate) fn read_configured_appearance(paths: &RuntimePaths) -> String {
    plugin_config::read_configured_appearance(paths).unwrap_or_else(|| "system".to_string())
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

#[cfg(test)]
pub(crate) fn persist_choices(paths: &RuntimePaths, request: &SetupRequest) -> anyhow::Result<()> {
    persist_choices_impl(paths, request, false)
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
        anyhow::ensure!(!request.model.trim().is_empty(), "model must not be empty");
        {
            let llm = ensure_obj(root, "llm", "llm configuration")?;
            {
                let providers = ensure_obj(llm, "providers", "providers")?;
                let provider =
                    ensure_obj(providers, request.provider.as_route_name(), "provider")?;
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
            for task in ["chat", "memory_dream", "memory_lawyer", "general"] {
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
    let capability = load_or_create_capability(&paths.memory_operator_capability())?;
    let auth_token = config.effective_auth_token();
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
                general_token: auth_token,
                memory_operator_capability: capability,
                data_root: paths.root.clone(),
            },
            super::server::auth_middleware,
        ))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, config.port))
        .await?
        .into_std()?;
    let retained = tokio::net::TcpListener::from_std(listener.try_clone()?)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let configured = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let completed_flag = configured.clone();
    let mut shutdown = shutdown.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = receiver.recv() => { completed_flag.store(true, std::sync::atomic::Ordering::SeqCst); }
                _ = shutdown.changed() => {}
            }
        })
        .await?;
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
            provider: ProviderId::OpenAi,
            api_key: "isolated-test-key".into(),
            base_url: "http://127.0.0.1:1".into(),
            model: "gpt-4o".into(),
            add_cua_mcp: false,
            cua_path: None,
        }
    }

    fn persist_unvalidated(paths: &RuntimePaths, request: &SetupRequest) -> anyhow::Result<()> {
        persist_choices_impl(paths, request, false)
    }

    async fn poll_ok(port: u16) -> bool {
        let http = reqwest::Client::new();
        for _ in 0..100 {
            if http
                .get(format!("http://127.0.0.1:{port}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        false
    }

    async fn free_port() -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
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
            std::fs::metadata(&paths.config).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 2. Noncanonical feature instance is rejected without touching config.
        let mut profile = DefaultBundle::default_profile();
        let inst = profile
            .features
            .iter_mut()
            .find(|i| i.feature.as_str() == crate::features::WORKSPACE_READ)
            .unwrap();
        inst.id = crate::features::FeatureInstanceId::new("setup-custom-read").unwrap();
        let mut cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        cfg["agents"] = serde_json::to_value(
            crate::runtime::config::AgentProfilesConfig::from_profile(profile),
        )
        .unwrap();
        let noncanonical = cfg.to_string();
        std::fs::write(&paths.config, &noncanonical).unwrap();
        assert!(!runtime_configuration_ready(&paths));
        let err = persist_valid_choices(&paths, &choices()).unwrap_err().to_string();
        assert!(err.contains("setup-custom-read") && err.contains(crate::features::WORKSPACE_READ));
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), noncanonical);

        // 3. Invalid catalog rejects readiness and submission without replacing catalog or opening stores.
        let cat_dir = tempfile::tempdir().unwrap();
        let cat_paths = RuntimePaths::resolve(cat_dir.path().to_str().unwrap());
        persist_unvalidated(&cat_paths, &choices()).unwrap();
        assert!(runtime_configuration_ready(&cat_paths));
        std::fs::create_dir(&cat_paths.catalog_dir).unwrap();
        let mut catalog: Value = serde_json::from_str(crate::llm::catalog::BUNDLED_SEED).unwrap();
        catalog[0]["limit"]["context"] = json!(0);
        for bad_catalog in ["invalid JSON".to_string(), catalog.to_string()] {
            std::fs::write(&cat_paths.catalog, &bad_catalog).unwrap();
            assert!(!runtime_configuration_ready(&cat_paths));
            assert!(persist_valid_choices(&cat_paths, &choices()).is_err());
        }
        assert!(!std::path::Path::new(&cat_paths.state_dir).exists());
    }

    #[cfg(feature = "bundle-standard")]
    #[test]
    fn bundle_standard_validates_models_overrides_and_blacklists() {
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        let mut req = choices();
        req.provider = ProviderId::OpenAi;
        req.model = "openai/gpt-4o".into();
        persist_unvalidated(&paths, &req).unwrap();
        assert!(!runtime_configuration_ready(&paths));
        assert!(persist_valid_choices(&paths, &req).is_err());

        req.model = "gpt-4o".into();
        persist_valid_choices(&paths, &req).unwrap();
        assert!(runtime_configuration_ready(&paths));

        std::fs::create_dir(&paths.catalog_dir).unwrap();
        std::fs::write(&paths.catalog, "[]").unwrap();
        assert!(!runtime_configuration_ready(&paths));
        let mut cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        cfg["llm"]["providers"]["openai"]["models"] =
            json!({ "gpt-4o": { "limit": { "context": 128000, "output": 16384 } } });
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        assert!(runtime_configuration_ready(&paths));
        cfg["llm"]["providers"]["openai"]["blacklist"] = json!(["gpt-4o"]);
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        assert!(!runtime_configuration_ready(&paths));
        assert!(persist_valid_choices(&paths, &req).is_err());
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
        let mut unsupported = choices();
        unsupported.provider = ProviderId::Codex;
        unsupported.model = "gpt-5.4".into();
        assert!(persist_valid_choices(&paths, &unsupported)
            .unwrap_err()
            .to_string()
            .contains("not compiled"));
        assert!(!std::path::Path::new(&paths.config).exists());
    }

    #[test]
    fn skip_setup_writes_unconfigured_config_and_preserves_validation() {
        let fresh = tempfile::tempdir().unwrap();
        let fresh_paths = RuntimePaths::resolve(fresh.path().to_str().unwrap());
        assert!(!runtime_configuration_ready(&fresh_paths));
        persist_skip_setup(&fresh_paths).unwrap();
        assert!(runtime_configuration_ready(&fresh_paths));
        assert_eq!(
            std::fs::metadata(&fresh_paths.config).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let bad = tempfile::tempdir().unwrap();
        let bad_paths = RuntimePaths::resolve(bad.path().to_str().unwrap());
        let mut profile = DefaultBundle::default_profile();
        profile
            .features
            .iter_mut()
            .find(|i| i.feature.as_str() == crate::features::WORKSPACE_READ)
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
    async fn setup_listener_authenticates_and_hands_off_both_apply_and_skip() {
        for is_skip in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
            paths.bootstrap_directories().unwrap();
            let port = free_port().await;
            std::fs::write(&paths.config, json!({"daemon":{"port":port}}).to_string()).unwrap();

            let (_tx, mut rx) = watch::channel(false);
            let sp = paths.clone();
            let server = tokio::spawn(async move { serve_until_configured(&sp, &mut rx).await });
            assert!(poll_ok(port).await);

            let capability =
                super::super::protocol::read_capability(&paths.memory_operator_capability())
                    .unwrap();
            if !is_skip {
                let unauth = reqwest::Client::new()
                    .post(format!("http://127.0.0.1:{port}/v1/setup"))
                    .header(
                        crate::daemon::protocol::DAEMON_API_VERSION_HEADER,
                        DAEMON_API_VERSION,
                    )
                    .json(&choices())
                    .send()
                    .await
                    .unwrap();
                assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
            }
            let client =
                crate::daemon::client::DaemonClient::connected_for_test(port, capability.clone());
            let status: ControlStatus = client.get_json("/v1/setup/status", &[]).await.unwrap();
            assert!(status.needs_setup && status.data_root == paths.root);

            let res: SetupResponse = if is_skip {
                client.post_json("/v1/setup/skip", &json!({})).await.unwrap()
            } else {
                client.post_json("/v1/setup", &choices()).await.unwrap()
            };
            assert!(res.saved && !res.restart_required);

            let retained = tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .expect("configured setup must retain its listening socket");
            assert!(!std::path::Path::new(&paths.memory_store_dir).exists());

            let runtime = Arc::new(
                crate::runtime::chat_runtime::Runtime::start::<DefaultBundle>(&paths)
                    .await
                    .unwrap(),
            );
            let (prod_tx, prod_rx) = watch::channel(false);
            let production = super::super::server::ChatServer::start_with_listener(
                runtime.clone(),
                retained,
                None,
                capability,
                prod_rx,
            )
            .await
            .unwrap();
            assert_eq!(production.port, port);
            let bootstrap = client.bootstrap().await.unwrap();
            assert_eq!(bootstrap.chat_route.is_none(), is_skip);
            let after: ControlStatus = client.get_json("/v1/setup/status", &[]).await.unwrap();
            assert!(!after.needs_setup);
            prod_tx.send(true).unwrap();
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
}
