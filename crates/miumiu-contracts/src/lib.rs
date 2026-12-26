//! Shared Rust interfaces and durable data exchanged by MiuMiu plugins and the host.
//! The bundle selects implementations. Work and session owners issue execution authority.
pub mod agent_event;
pub mod approval;
pub mod context;
pub mod daemon;
pub mod desktop_layout;
pub mod execution;
pub mod extensions;
pub mod graph;
pub mod harness;
pub mod llm;
pub mod log;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod permission;
pub mod prompt;
pub mod run;
mod secret;
pub mod session;
pub mod tool;
pub mod topic;
pub mod work;
pub mod working_context;
pub mod workspace;
