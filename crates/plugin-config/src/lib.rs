//! Validated application configuration and runtime paths published at startup.
mod config;
mod llm;
mod paths;
pub use config::*;
pub use llm::load_llm_config;
pub use paths::RuntimePaths;
