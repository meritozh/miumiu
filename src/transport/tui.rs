use anyhow::Result;

use crate::memory::paths::RuntimePaths;

mod app;
mod commands;
mod launchboard;
mod markdown;
mod render;
mod slash;
mod state;
mod support;
mod theme;
mod timeline;

pub use launchboard::run_setup;

pub async fn run(paths: RuntimePaths) -> Result<()> {
    // Run the first-run setup wizard if the config has no usable API key.
    match launchboard::run_if_needed(&paths).await? {
        launchboard::LaunchboardAction::Continue => {}
        launchboard::LaunchboardAction::Quit => return Ok(()),
    }
    app::run(paths).await
}
