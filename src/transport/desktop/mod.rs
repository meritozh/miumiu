//! Native Shell TSX host for macOS desktop.

#[cfg(not(target_os = "macos"))]
pub fn run() {
    eprintln!("error: MiuMiu Desktop currently supports macOS only.");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::Arc;

    use anyhow::Context;
    use miumiu_native::{DaemonConnection, DaemonHost, SetupProviderOption};
    use nsh_bundler::BundleOptions;
    use nsh_core::element::description::SetDescription;
    use nsh_core::element::Registry;
    use nsh_platform_macos::{
        run_app, set_ui_sets, AppOptions, AppSource, Appearance, AssetBase, Bundle, Limits,
    };
    use serde_json::{json, Value};

    use crate::daemon::client::DaemonClient;
    use crate::daemon::protocol::SetupRequest;
    use crate::llm::types::ProviderId;
    use crate::memory::paths::RuntimePaths;

    const APP_ID: &str = "com.miumiu.desktop";

    struct RealDaemonHost {
        paths: RuntimePaths,
    }

    impl RealDaemonHost {
        fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("failed to build host runtime")
        }
    }

    fn provider_display_name(provider: ProviderId) -> &'static str {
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

    fn default_base_url(provider: ProviderId) -> &'static str {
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

    impl DaemonHost for RealDaemonHost {
        fn data_root(&self) -> String {
            self.paths.root.clone()
        }

        fn config_needs_setup(&self) -> bool {
            crate::transport::setup::config_needs_setup(&self.paths)
        }

        fn setup_providers(&self) -> Vec<SetupProviderOption> {
            crate::daemon::setup::setup_providers()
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

        fn ensure_daemon(&self) -> anyhow::Result<DaemonConnection> {
            let paths = self.paths.clone();
            let rt = Self::runtime()?;
            let client = rt.block_on(DaemonClient::connect_or_start(&paths))?;
            Ok(DaemonConnection {
                base_url: client.base_url().to_string(),
                auth_token: client.auth_token().map(str::to_string),
                memory_operator_capability: client.memory_operator_capability().to_string(),
                data_root: paths.root,
            })
        }

        fn submit_setup(&self, payload: Value) -> anyhow::Result<Value> {
            let provider_str = payload
                .get("provider")
                .and_then(Value::as_str)
                .context("missing provider")?;
            let provider = ProviderId::from_route_name(provider_str)
                .with_context(|| format!("unknown provider `{provider_str}`"))?;
            let api_key = payload
                .get("apiKey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let base_url = payload
                .get("baseUrl")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let model = payload
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|| crate::transport::setup::default_model_for(provider).to_string());
            let add_cua_mcp = payload
                .get("addCuaMcp")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cua_path = payload
                .get("cuaPath")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .or_else(|| add_cua_mcp.then(crate::transport::setup::detect_cua_driver).flatten());

            let request = SetupRequest {
                provider,
                api_key,
                base_url,
                model,
                add_cua_mcp,
                cua_path,
            };
            if crate::daemon::service::service_status(&self.paths).running {
                let paths = self.paths.clone();
                let rt = Self::runtime()?;
                if let Ok(client) = rt.block_on(DaemonClient::connect_for_setup(&paths)) {
                    let resp = rt.block_on(client.apply_setup(&request))?;
                    return Ok(serde_json::to_value(resp)?);
                }
            }
            crate::daemon::setup::persist_valid_choices(&self.paths, &request)?;
            Ok(json!({ "saved": true, "restartRequired": false }))
        }

        fn initial_appearance(&self) -> String {
            read_configured_appearance(&self.paths)
        }
    }

    fn read_configured_appearance(paths: &RuntimePaths) -> String {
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

    fn map_appearance(name: &str) -> Appearance {
        match name {
            "light" => Appearance::Light,
            "dark" => Appearance::Dark,
            _ => Appearance::System,
        }
    }

    fn resolve_desktop_entry() -> anyhow::Result<PathBuf> {
        if let Some(explicit) = std::env::var_os("MIUMIU_DESKTOP_ENTRY") {
            let candidate = PathBuf::from(explicit);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        let manifest_entry = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("desktop/App.tsx");
        if manifest_entry.is_file() {
            return Ok(manifest_entry);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                let beside = exe_dir.join("desktop/App.tsx");
                if beside.is_file() {
                    return Ok(beside);
                }
                if let Some(contents) = exe_dir.parent() {
                    let resources = contents.join("Resources/desktop/App.tsx");
                    if resources.is_file() {
                        return Ok(resources);
                    }
                }
            }
        }
        anyhow::bail!("could not locate desktop/App.tsx")
    }

    fn init_logging(paths: &RuntimePaths) {
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(Path::new(&paths.root).join("miumiu.log"))
        {
            let filter = tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_target(false)
                .with_ansi(false)
                .with_writer(Arc::new(file))
                .try_init();
        }
    }

    fn build_desktop_bundle(
        entry: PathBuf,
        ui_sets: &[Registry],
    ) -> anyhow::Result<(Bundle, PathBuf)> {
        let sets: Vec<SetDescription> = ui_sets
            .iter()
            .flat_map(Registry::sets)
            .map(SetDescription::from)
            .collect();
        let bundled = nsh_bundler::bundle(&BundleOptions {
            entry,
            minify: !cfg!(debug_assertions),
            split: false,
            ui_sets: sets,
            development: cfg!(debug_assertions),
            ..Default::default()
        })
        .map_err(|err| anyhow::anyhow!("desktop TSX bundle failed:\n{err}"))?;
        let capabilities = bundled.capabilities.map(|cap| cap.to_json().to_string());
        let bundle = Bundle::source(bundled.code)
            .with_app_id(Some(APP_ID))
            .with_capabilities_json(capabilities.as_deref())
            .map_err(|err| anyhow::anyhow!("desktop bundle capabilities invalid: {err}"))?
            .with_links(bundled.links)
            .with_main_window(bundled.main_window.as_deref())
            .with_application(bundled.application.as_deref());
        Ok((bundle, bundled.asset_root))
    }

    pub fn run() {
        let root = std::env::var("MIUMIU_DESKTOP_DATA_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("MIUMIU_DAEMON_DATA_ROOT")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })
            .unwrap_or_else(RuntimePaths::default_root);
        let paths = RuntimePaths::resolve(&root);
        if let Err(error) = paths.bootstrap_directories() {
            eprintln!("error: failed to create runtime directories: {error}");
            std::process::exit(1);
        }
        init_logging(&paths);

        let appearance = map_appearance(&read_configured_appearance(&paths));
        miumiu_native::install_host(Arc::new(RealDaemonHost {
            paths: paths.clone(),
        }));

        let entry = match resolve_desktop_entry() {
            Ok(path) => path,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };

        let ui_sets = vec![nsh_base::registry(), miumiu_native::registry()];
        let (bundle, asset_root) = match build_desktop_bundle(entry, &ui_sets) {
            Ok(built) => built,
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        };

        set_ui_sets(ui_sets);
        let options = AppOptions {
            app_id: APP_ID.into(),
            title: "MiuMiu".into(),
            size: (1280, 800),
            appearance,
            asset_base: Some(AssetBase::Directory(asset_root)),
            data_dir: Some(Path::new(&paths.root).join("desktop")),
            keep_alive_on_close: true,
            limits: Limits::standalone(),
            ..Default::default()
        };
        let code = run_app(AppSource::Bundle(bundle), options);
        if code != ExitCode::SUCCESS {
            std::process::exit(1);
        }
    }
}

#[cfg(target_os = "macos")]
pub fn run() {
    macos::run();
}
