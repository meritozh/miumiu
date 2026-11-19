//! Validated application configuration and runtime paths published at startup.
pub mod codex;
mod config;
mod llm;
mod paths;
pub use config::*;
pub use llm::load_llm_config;
use nucleus_core::{Context, Plugin, ServiceKey};
pub use paths::RuntimePaths;
use std::sync::Arc;

pub const CONFIG: ServiceKey<AppConfig> = ServiceKey::new("miumiu/config");
pub const PATHS: ServiceKey<RuntimePaths> = ServiceKey::new("miumiu/paths");
use miumiu_core::profiles::*;

#[cfg(any(
    feature = "bundle-standard",
    not(any(feature = "bundle-minimal", feature = "bundle-research"))
))]
pub fn compiled_default_profile() -> FeatureProfile {
    standard_profile()
}

#[cfg(all(not(feature = "bundle-standard"), feature = "bundle-minimal"))]
pub fn compiled_default_profile() -> FeatureProfile {
    minimal_profile()
}

#[cfg(all(
    not(feature = "bundle-standard"),
    not(feature = "bundle-minimal"),
    feature = "bundle-research"
))]
pub fn compiled_default_profile() -> FeatureProfile {
    research_profile()
}

pub struct ConfigPlugin {
    paths: RuntimePaths,
    default_profile: miumiu_core::FeatureProfile,
}

impl ConfigPlugin {
    pub fn new(paths: RuntimePaths, default_profile: miumiu_core::FeatureProfile) -> Self {
        Self {
            paths,
            default_profile,
        }
    }
}

#[async_trait::async_trait]
impl Plugin for ConfigPlugin {
    fn name(&self) -> &str {
        "miumiu.config"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config =
            match load_config_for_profile(&self.paths, &self.default_profile).map_err(|error| {
                nucleus_core::Error::ApplyFailed(self.name().to_string(), error.to_string())
            })? {
                LoadConfigResult::Ok(config) => Arc::new(*config),
                LoadConfigResult::StubWritten { path } => {
                    return Err(nucleus_core::Error::ApplyFailed(
                        self.name().to_string(),
                        format!("config stub written at {path}; configure a provider and restart"),
                    ))
                }
            };
        ctx.provide_key(
            miumiu_contracts::paths::INSTALLATION_PATHS,
            Arc::new(miumiu_contracts::paths::InstallationPaths {
                runtime_store_dir: self.paths.runtime_store_dir.clone().into(),
                workspace_root: config.workspace_root.as_ref().map(std::path::PathBuf::from),
            }),
        )
        .await?;
        ctx.provide_key(PATHS, Arc::new(self.paths.clone())).await?;
        ctx.provide_key(CONFIG, config).await
    }
}
