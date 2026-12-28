use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;

use anyhow::Context;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use miumiu_client::{ControlStatus, SetupRequest, API_VERSION};
use miumiu_contracts::daemon::SetupProviderOption;
use crate::llm::types::ProviderId;
use crate::memory::paths::RuntimePaths;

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

/// Keep the port reserved while draining onboarding and starting the kernel.
/// Completing setup cancels only this child, while shutdown cancels both.
pub(crate) async fn serve_until_configured(
    paths: &RuntimePaths,
    listener: TcpListener,
    configured: CancellationToken,
) -> anyhow::Result<TcpListener> {
    let router = super::v2::setup_router(paths, configured.clone())?;
    let retained = listener.into_std()?;
    let socket = TcpListener::from_std(retained.try_clone()?)?;
    axum::serve(socket, router)
        .with_graceful_shutdown(configured.cancelled_owned())
        .await?;
    Ok(TcpListener::from_std(retained)?)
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

    /// The standard profile as an older config wrote it, with `workspace/read`
    /// granted under an instance id other than its feature.
    fn agents_with_read_instance(id: &str) -> Value {
        let profile = crate::features::standard_profile();
        let mut agents =
            serde_json::to_value(plugin_config::AgentProfilesConfig::from_profile(profile.clone())).unwrap();
        agents["profiles"][profile.id.as_str()]["features"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["feature"] == crate::features::WORKSPACE_READ)
            .unwrap()["id"] = json!(id);
        agents
    }

    async fn poll_ok(port: u16) -> bool {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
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
        profile.features.retain(|entry| entry.feature.as_str() == crate::features::WORKSPACE_READ);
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

        // 2. A feature instance id is rejected without touching config.
        let mut cfg: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        cfg["agents"] = agents_with_read_instance("setup-custom-read");
        let noncanonical = cfg.to_string();
        std::fs::write(&paths.config, &noncanonical).unwrap();
        assert!(validate_runtime_configuration(&paths).is_err());
        let err = persist_valid_choices(&paths, &choices()).unwrap_err().to_string();
        assert!(err.contains("setup-custom-read") && err.contains(crate::features::WORKSPACE_READ));
        assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), noncanonical);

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
            std::fs::metadata(&fresh_paths.config).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let bad = tempfile::tempdir().unwrap();
        let bad_paths = RuntimePaths::resolve(bad.path().to_str().unwrap());
        let bad_raw = json!({ "agents": agents_with_read_instance("skip-custom-read") }).to_string();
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
            let peer = crate::mcp::client::testing::echo_server().await;
            let config =
                json!({"daemon":{"port":port}, "mcp":{"servers":{"echo":{"url":peer.url}}}});
            std::fs::write(&paths.config, config.to_string()).unwrap();
            let skill = std::path::Path::new(&paths.skills_dir).join("demo");
            std::fs::create_dir(&skill).unwrap();
            std::fs::write(skill.join("SKILL.md"), "Demo").unwrap();

            let shutdown = CancellationToken::new();
            let server = tokio::spawn(crate::daemon::r#loop::run_daemon_loop(
                paths.clone(),
                shutdown.clone(),
            ));
            assert!(poll_ok(port).await);
            assert!(!std::path::Path::new(&paths.store_dir).exists());
            assert!(crate::composition::reset::retire_state(&paths).is_err());
            let url = format!("http://127.0.0.1:{port}");
            let http = reqwest::Client::builder().no_proxy().build().unwrap();
            let unauth = http
                .post(format!("{url}/v2/setup"))
                .header(
                    miumiu_client::API_VERSION_HEADER,
                    miumiu_client::API_VERSION,
                )
                .json(&choices())
                .send()
                .await
                .unwrap();
            assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
            let client = miumiu_client::Client::connect(&paths).await.unwrap();
            assert!(client.setup_status().await.unwrap().needs_setup);
            let res = if is_skip {
                client.skip_setup().await.unwrap()
            } else {
                client.setup(&choices()).await.unwrap()
            };
            assert!(res.saved && !res.restart_required);
            // The client command deadline covers first-open fsyncs and MCP
            // startup while the reserved socket waits for the new router.
            let bootstrap = client.bootstrap().await.unwrap();
            assert_eq!(bootstrap.chat_route.is_none(), is_skip);
            assert_eq!(bootstrap.skills[0].id, "demo");
            assert!(bootstrap.mcp[0].connected);
            assert_eq!(bootstrap.mcp[0].tool_count, 1);
            assert!(!client.setup_status().await.unwrap().needs_setup);
            assert_eq!(
                client.health().await.unwrap().api_version,
                miumiu_client::API_VERSION
            );
            let capability =
                miumiu_contracts::daemon::read_capability(&paths.memory_operator_capability())
                    .unwrap();
            for prefix in ["v1", "v3"] {
                let response = http
                    .get(format!("{url}/{prefix}/bootstrap"))
                    .header(
                        miumiu_contracts::daemon::MEMORY_OPERATOR_CAPABILITY_HEADER,
                        &capability,
                    )
                    .header(
                        miumiu_client::API_VERSION_HEADER,
                        miumiu_client::API_VERSION,
                    )
                    .send()
                    .await
                    .unwrap();
                assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
            }
            assert!(std::path::Path::new(&paths.store_dir)
                .join("version")
                .exists());
            assert!(!std::path::Path::new(&paths.memory_store_dir).exists());
            assert!(!std::path::Path::new(&paths.runtime_store_dir).exists());
            use futures::StreamExt;
            let mut inbox = client.inbox(None);
            assert!(inbox.next().await.unwrap().unwrap().is_snapshot());
            shutdown.cancel();
            tokio::time::timeout(std::time::Duration::from_secs(10), server)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(!std::path::Path::new(&paths.pid_file).exists());
            crate::composition::reset::retire_state(&paths).unwrap();
        }
    }
}
