//! Native gpui-kit desktop with an application-owned daemon connection.

mod actions;
mod app;
mod details;
mod engine;
mod inspector;
mod outbox;
mod session;
mod setup;
mod setup_job;
mod snapshot;
mod theme;
mod transcript;
mod work;

use std::sync::Arc;

use gpui_kit::component::TitleBar;
use gpui_kit::{
    px, size, App, AppContext as _, SharedString, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions,
};

use crate::memory::paths::RuntimePaths;

pub(crate) use engine::EngineHandle;

struct ReopenState {
    engine: Option<EngineHandle>,
    paths: RuntimePaths,
}

impl gpui_kit::Global for ReopenState {}

/// Own the process main thread and open the desktop window.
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

    let log_path = std::path::Path::new(&paths.root).join("miumiu.log");
    if let Ok(file) = std::fs::File::create(&log_path) {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(false)
            .with_writer(Arc::new(file))
            .try_init();
    }

    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    app.on_reopen(|cx| {
        if cx.windows().is_empty() && cx.has_global::<ReopenState>() {
            let state = cx.global::<ReopenState>();
            if let Some(engine) = state.engine.clone() {
                open_chat_window(engine, cx);
            } else {
                open_setup_window(state.paths.clone(), cx);
            }
        } else if let Some(window) = cx.windows().first().copied() {
            let _ = window.update(cx, |_, window, _| window.activate_window());
        }
        cx.activate(true);
    });
    app.run(move |cx: &mut App| {
        gpui_kit::init(cx);
        actions::init(cx);
        theme::apply(cx);

        cx.set_global(ReopenState {
            engine: None,
            paths: paths.clone(),
        });
        cx.on_app_quit(|cx| {
            let engine = cx.global::<ReopenState>().engine.clone();
            cx.background_executor().spawn(async move {
                if let Some(engine) = engine {
                    engine.shutdown();
                }
            })
        })
        .detach();

        let needs_setup = crate::transport::setup::config_needs_setup(&paths);
        if needs_setup {
            open_setup_window(paths.clone(), cx);
        } else {
            match engine::EngineHandle::start(paths.clone()) {
                Ok(handle) => {
                    cx.global_mut::<ReopenState>().engine = Some(handle.clone());
                    open_chat_window(handle, cx);
                }
                Err(error) => {
                    tracing::error!("failed to start desktop engine: {error}");
                    open_setup_window(paths.clone(), cx);
                }
            }
        }

        cx.set_menus(actions::app_menus());
        cx.activate(true);
    });
}

pub(super) fn window_options(cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(1280.), px(800.)), cx)),
        window_min_size: Some(size(px(800.), px(520.))),
        window_background: WindowBackgroundAppearance::Opaque,
        kind: WindowKind::Normal,
        app_id: Some("miumiu".into()),
        window_decorations: cfg!(target_os = "linux")
            .then_some(gpui_kit::WindowDecorations::Client),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from("MiuMiu")),
            appears_transparent: true,
            traffic_light_position: cfg!(target_os = "macos")
                .then_some(gpui_kit::point(px(9.0), px(9.0))),
        }),
        app_owns_titlebar_drag: true,
        ..TitleBar::window_options()
    }
}

fn open_chat_window(engine: EngineHandle, cx: &mut App) {
    gpui_kit::open_window(window_options(cx), cx, |window, cx| {
        cx.new(|cx| app::Workspace::new(engine, window, cx))
    })
    .expect("failed to open MiuMiu window");
}
fn open_setup_window(paths: RuntimePaths, cx: &mut App) {
    gpui_kit::open_window(window_options(cx), cx, |window, cx| {
        cx.new(|cx| setup::SetupView::new(paths, window, cx))
    })
    .expect("failed to open MiuMiu setup window");
}

pub(super) fn open_chat_after_setup(paths: RuntimePaths, cx: &mut App) {
    match engine::EngineHandle::start(paths) {
        Ok(handle) => {
            if cx.has_global::<ReopenState>() {
                cx.global_mut::<ReopenState>().engine = Some(handle.clone());
            }
            open_chat_window(handle, cx);
        }
        Err(error) => {
            tracing::error!("failed to start desktop engine after setup: {error}");
        }
    }
}
