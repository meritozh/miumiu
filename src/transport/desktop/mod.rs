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

    use nsh_bundler::BundleOptions;
    use nsh_core::element::description::SetDescription;
    use nsh_core::element::Registry;
    use nsh_platform_macos::{
        run_app, set_ui_sets, AppOptions, AppSource, Appearance, AssetBase, Bundle, Limits,
    };

    use crate::memory::paths::RuntimePaths;

    const APP_ID: &str = "com.miumiu.desktop";

    fn map_appearance(name: &str) -> Appearance {
        match name {
            "light" => Appearance::Light,
            "dark" => Appearance::Dark,
            _ => Appearance::System,
        }
    }

    fn resolve_desktop_entry() -> anyhow::Result<PathBuf> {
        let exe = std::env::current_exe().ok();
        let exe_dir = exe.as_deref().and_then(Path::parent);
        let candidates = [
            std::env::var_os("MIUMIU_DESKTOP_ENTRY").map(PathBuf::from),
            Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("desktop/App.tsx")),
            exe_dir.map(|d| d.join("desktop/App.tsx")),
            exe_dir.and_then(Path::parent).map(|d| d.join("Resources/desktop/App.tsx")),
        ];
        candidates
            .into_iter()
            .flatten()
            .find(|p| p.is_file())
            .ok_or_else(|| anyhow::anyhow!("could not locate desktop/App.tsx"))
    }

    fn resolve_desktop_icon() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok();
        let exe_dir = exe.as_deref().and_then(Path::parent);
        let candidates = [
            Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/icon.png")),
            exe_dir.map(|d| d.join("assets/icon.png")),
            exe_dir.and_then(Path::parent).map(|d| d.join("Resources/assets/icon.png")),
        ];
        candidates.into_iter().flatten().find(|p| p.is_file())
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

    fn try_run() -> anyhow::Result<ExitCode> {
        let root = std::env::var("MIUMIU_DESKTOP_DATA_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| std::env::var("MIUMIU_DAEMON_DATA_ROOT").ok().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(RuntimePaths::default_root);
        let paths = RuntimePaths::resolve(&root);
        paths.bootstrap_directories()?;
        init_logging(&paths);

        let appearance = map_appearance(&crate::daemon::setup::read_configured_appearance(&paths));
        let entry = resolve_desktop_entry()?;
        let ui_sets = vec![nsh_base::registry(), miumiu_native::registry()];
        let (bundle, asset_root) = build_desktop_bundle(entry, &ui_sets)?;

        set_ui_sets(ui_sets);
        let options = AppOptions {
            app_id: APP_ID.into(),
            title: "MiuMiu".into(),
            icon: resolve_desktop_icon(),
            size: (1280, 800),
            appearance,
            asset_base: Some(AssetBase::Directory(asset_root)),
            data_dir: Some(Path::new(&paths.root).join("desktop")),
            keep_alive_on_close: true,
            limits: Limits::standalone(),
            ..Default::default()
        };
        Ok(run_app(AppSource::Bundle(bundle), options))
    }

    pub fn run() {
        match try_run() {
            Ok(ExitCode::SUCCESS) => {}
            Ok(_) => std::process::exit(1),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub fn run() {
    macos::run();
}
