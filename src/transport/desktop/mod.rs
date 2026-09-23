//! Native GPUI desktop shell for MiuMiu.
//!
//! The TUI `ChatTuiApp` remains the session controller. This module owns the
//! window, projects a snapshot of that controller, and sends commands back
//! through a dedicated tokio engine thread — the same split Waku uses between
//! a GPU UI thread and a background agent runtime.

mod actions;
mod app;
mod details;
mod engine;
mod setup;
mod snapshot;
mod theme;
mod transcript;

use std::sync::Arc;

use gpui::{
    px, size, App, AppContext as _, SharedString, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions,
};
use gpui_component::{Root, TitleBar};

use crate::memory::paths::RuntimePaths;

pub(crate) use engine::EngineHandle;

struct ReopenState {
    engine: Option<EngineHandle>,
}

impl gpui::Global for ReopenState {}

/// Own the process main thread and open the desktop window.
pub fn run() {
    let paths = RuntimePaths::resolve(&RuntimePaths::default_root());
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

    // This GPUI pin's macOS AccessKit adapter aborts in a nounwind ObjC
    // method when accessibilityFrame hits a view with no NSWindow
    // (accesskit_macos 0.26.3 `util.rs:58`). Zed ships the same pin with
    // a11y off unless ZED_EXPERIMENTAL_A11Y=1.
    let app = gpui::Application::new_inaccessible(gpui_platform::current_platform(false));
    // TODO: .with_assets(gpui_component_assets::Assets) — upstream package
    // gpui-component-assets does not exist; re-enable when upstream provides it.
    app.run(move |cx: &mut App| {
        gpui_component::init(cx);
        actions::init(cx);
        theme::apply(cx);

        cx.set_global(ReopenState { engine: None });

        let needs_setup = crate::transport::tui::launchboard::config_needs_setup(&paths);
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
        window_decorations: cfg!(target_os = "linux").then_some(gpui::WindowDecorations::Client),
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from("MiuMiu")),
            appears_transparent: true,
            traffic_light_position: cfg!(target_os = "macos")
                .then_some(gpui::point(px(9.0), px(9.0))),
        }),
        app_owns_titlebar_drag: true,
        ..TitleBar::window_options()
    }
}

fn open_chat_window(engine: EngineHandle, cx: &mut App) {
    let options = window_options(cx);
    cx.spawn(async move |cx| {
        cx.open_window(options, |window, cx| {
            let workspace = cx.new(|cx| app::Workspace::new(engine, window, cx));
            cx.new(|cx| Root::new(workspace, window, cx))
        })
        .expect("failed to open MiuMiu window");
    })
    .detach();
}

fn open_setup_window(paths: RuntimePaths, cx: &mut App) {
    let options = window_options(cx);
    cx.spawn(async move |cx| {
        cx.open_window(options, |window, cx| {
            let setup = cx.new(|cx| setup::SetupView::new(paths, window, cx));
            cx.new(|cx| Root::new(setup, window, cx))
        })
        .expect("failed to open MiuMiu setup window");
    })
    .detach();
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
