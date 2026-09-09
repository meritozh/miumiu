use anyhow::Result;

use crate::memory::paths::RuntimePaths;

pub(crate) mod app;
pub(crate) mod commands;
pub(crate) mod launchboard;
mod markdown;
mod render;
pub(crate) mod slash;
pub(crate) mod state;
pub(crate) mod support;
mod theme;
pub(crate) mod timeline;

pub use launchboard::run_setup;

pub async fn run(paths: RuntimePaths) -> Result<()> {
    // Run the first-run setup wizard if the config has no usable API key.
    match launchboard::run_if_needed(&paths).await? {
        launchboard::LaunchboardAction::Continue => {}
        launchboard::LaunchboardAction::Quit => return Ok(()),
    }
    app::run(paths).await
}
