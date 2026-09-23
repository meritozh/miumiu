//! External agent-plugins.org extension-package loader.
//!
//! The manifest DTOs, `load_plugin_paths` / `inspect_plugin_paths`, the
//! `ExtensionCatalog` and `ExtensionCatalogPlugin` were extracted to the
//! `plugin-extensions` crate (Phase 7a). This module keeps the historical
//! `crate::plugins::*` paths working for the daemon inventory endpoint and the
//! root integration tests.

pub use plugin_extensions::{
    inspect_plugin_paths, load_plugin_paths, AgentPlugin, ExtensionCatalog, ExtensionCatalogPlugin,
    PluginLoadDiagnostic, PluginLoadReport, AGENT_PLUGINS_VERSION, EXTENSIONS, MCP_SCHEMA_V1,
    PLUGIN_SCHEMA_V1,
};
