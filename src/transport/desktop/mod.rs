//! Native Shell client for the daemon. The NSH surface owns the connection,
//! subscriptions and drafts for its lifetime, including macOS Dock reopen.
mod actions;
mod app;
mod details;
mod engine;
mod harness;
mod inspector;
mod outbox;
mod session;
mod setup;
mod setup_job;
mod snapshot;
mod transcript;
mod work;

use crate::memory::paths::RuntimePaths;
use miumiu_ui as ui;
use nsh_core::{element::Root, prelude::*};
use std::sync::Arc;

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;
#[cfg(target_os = "macos")]
use nsh_platform_macos as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

pub(crate) use engine::EngineHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    Chat,
    Work,
    Notifications,
}

#[derive(Clone, Debug, PartialEq, Props)]
struct DesktopProps {
    data_root: Prop<SharedString>,
}

#[component]
fn Desktop(props: DesktopProps) -> impl IntoElement {
    let paths = RuntimePaths::resolve(props.data_root.get().as_ref());
    let configured = signal(!crate::transport::setup::config_needs_setup(&paths));
    let attempt = signal(0_u64);
    ui::page().child(dynamic(move || {
        let ready = configured.get();
        attempt.get();
        // Only an explicit setup transition or reconnect may replace the root.
        untracked(|| {
            if !ready {
                return setup::screen(paths.clone(), move || configured.set(true));
            }
            match EngineHandle::start(paths.clone()) {
                Ok(engine) => workspace(engine),
                Err(error) => ui::inset()
                    .child(ui::error(error.to_string()))
                    .child(ui::button("重新连接", move || {
                        attempt.update(|n| *n += 1)
                    }))
                    .child(ui::button("打开配置", move || configured.set(false)))
                    .into_element(),
            }
        })
    }))
}

fn workspace(engine: EngineHandle) -> AnyElement {
    let section = signal(Section::Chat);
    let unread = signal(0_u64);
    let work = engine.work();
    let connection = engine.clone();
    cleanup(move || connection.shutdown());
    let mut nav = ui::nav_bar();
    for (target, caption) in [
        (Section::Chat, "聊天"),
        (Section::Work, "工作"),
        (Section::Notifications, "通知"),
    ] {
        nav = nav.child(ui::nav_tab(
            move || {
                if target == Section::Notifications && unread.get() > 0 {
                    format!("通知 · {}", unread.get())
                } else {
                    caption.into()
                }
            },
            move || section.get() == target,
            move || section.set(target),
        ));
    }
    ui::page()
        .child(nav)
        .child(app::chat(engine, section))
        .child(work::workspace(work, section, unread))
        .into_element()
}

/// Own the process main thread until the platform window exits.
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
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(std::path::Path::new(&paths.root).join("miumiu.log"))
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

    const APP_ID: &str = "com.miumiu.desktop";
    let options = platform::AppOptions {
        app_id: APP_ID.into(),
        title: "MiuMiu".into(),
        size: (1280, 800),
        appearance: Appearance::Dark,
        data_dir: Some(std::path::Path::new(&paths.root).join("desktop")),
        #[cfg(target_os = "macos")]
        keep_alive_on_close: true,
        ..Default::default()
    };
    let root = Root::new::<Desktop>(move || DesktopProps {
        data_root: root.clone().into(),
    })
    .app_id(APP_ID)
    .appearance(Appearance::Dark);
    platform::run_app(platform::AppSource::Rust(root), options);
}
