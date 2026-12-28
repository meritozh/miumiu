//! Shared Rust interfaces and durable data exchanged by MiuMiu plugins and the host.
//! The composition root selects implementations.
pub mod agents;
pub mod daemon;
pub mod desktop_layout;
pub mod extensions;
pub mod llm;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod permission;
pub mod prompt;
mod secret;
pub mod session;
pub mod tool;
pub mod workspace;
