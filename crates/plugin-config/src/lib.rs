//! Validated application configuration and runtime paths published at startup.
pub mod codex;
mod config;
mod llm;
mod paths;
pub use config::*;
pub use llm::load_llm_config;
pub use paths::RuntimePaths;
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
