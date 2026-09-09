#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

fn main() -> anyhow::Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "service")
    {
        use clap::Parser;
        use miumiu::transport::cli::{Cli, Commands, ServiceCommands};
        anyhow::ensure!(
            matches!(
                Cli::parse().command,
                Commands::Service {
                    subcommand: ServiceCommands::Start { foreground: true }
                }
            ),
            "the desktop executable supports service start --foreground only"
        );
        let root = std::env::var("MIUMIU_DAEMON_DATA_ROOT")
            .ok()
            .filter(|root| !root.trim().is_empty())
            .unwrap_or_else(miumiu::memory::paths::RuntimePaths::default_root);
        let paths = miumiu::memory::paths::RuntimePaths::resolve(&root);
        let _ = tracing_subscriber::fmt().with_ansi(false).try_init();
        return tokio::runtime::Runtime::new()?
            .block_on(miumiu::daemon::service::run_foreground(paths));
    }
    miumiu::transport::desktop::run();
    Ok(())
}
