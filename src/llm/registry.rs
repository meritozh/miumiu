//! Runtime registry (re-exported from `plugin-llm`, Phase 3a).
//!
//! The registry layers user config over the catalog and resolves API keys from
//! config/env. Kept here so existing `crate::llm::registry::*` paths resolve.

pub use plugin_llm::registry::*;
