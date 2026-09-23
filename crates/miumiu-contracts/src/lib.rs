//! Cross-plugin contracts for MiuMiu.
//!
//! This crate contains only traits, DTOs, typed service keys, and
//! registration handles. No business logic, no state, no database access.
//!
//! Dependency boundary: depends on nucleus-core (for ServiceKey, Plugin,
//! Context types) and miumiu-core (stable identity types). Does NOT depend
//! on mmdb or any plugin crate.

pub mod codex;
pub mod config;
pub mod features;
pub mod lifecycle;
pub mod llm;
pub mod mcp_config;
pub mod observability;
pub mod paths;
pub mod prompts;
pub mod tools;
pub mod working_context;

// Re-export commonly used types
pub use codex::*;
pub use config::*;
pub use features::*;
pub use lifecycle::*;
pub use llm::*;
pub use mcp_config::*;
pub use observability::*;
pub use paths::*;
pub use prompts::*;
pub use tools::*;
pub use working_context::*;
