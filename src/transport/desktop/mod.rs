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

// gpui-kit is the longbridge facade: `gpui_kit::*` re-exports the pinned GPUI
// runtime (gpui-pre 0.3.7), `gpui_kit::platform` is the platform crate,
// `gpui_kit::component` the styled UI kit, and `gpui_kit::assets` the bundled
// default icon assets. The UI source files keep their existing fully-qualified
// `gpui::…` / `gpui_component::…` paths via the aliases each module sets up.
use gpui_kit::component::{Root, TitleBar};
use gpui_kit::{
    px, size, App, AppContext as _, SharedString, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions,
};

use crate::memory::paths::RuntimePaths;

pub(crate) use engine::EngineHandle;

struct ReopenState {
    engine: Option<EngineHandle>,
}

impl gpui_kit::Global for ReopenState {}

/// Own the process main thread and open the desktop window.
pub fn run() {
    // Honor the same isolated root the daemon uses, so validation/fixture runs
    // never touch the user's real ~/.miumiu. Falls back to the default root only
    // when the env var is unset or empty.
    let root = std::env::var("MIUMIU_DAEMON_DATA_ROOT")
        .ok()
        .filter(|root| !root.trim().is_empty())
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

    // Keep accessibility OFF: the macOS AccessKit adapter in this GPUI line aborts
    // in a nounwind ObjC method when accessibilityFrame hits a view with no
    // NSWindow (accesskit_macos `util.rs`). Zed ships the same pin with a11y off
    // unless ZED_EXPERIMENTAL_A11Y=1. `gpui_kit::application()` defaults to an
    // accessible platform, so we keep the explicit inaccessible construction and
    // only switch the types to the gpui-kit facade.
    let app = gpui_kit::Application::new_inaccessible(gpui_kit::platform::current_platform(false));
    app.run(move |cx: &mut App| {
        gpui_kit::init(cx);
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
