use anyhow::Result;

use crate::memory::paths::RuntimePaths;

mod app;
mod commands;
mod render;
mod slash;
mod state;
mod support;

pub async fn run(paths: RuntimePaths) -> Result<()> {
    app::run(paths).await
}
