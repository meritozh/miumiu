//! Shared Rust interfaces and durable data exchanged by MiuMiu plugins and the host.
//! The bundle selects implementations. Work and session owners issue execution authority.
pub mod agent_event;
pub mod agent_loop;
pub mod context;
pub mod daemon;
pub mod execution;
pub mod extensions;
pub mod graph;
pub mod harness;
pub mod llm;
pub mod log;
pub mod mcp;
pub mod memory;
pub mod metrics;
pub mod model;
pub mod paths;
pub mod progress;
pub mod prompt;
pub mod run;
pub mod scope;
mod secret;
pub mod session;
pub mod tool;
pub mod work;
pub mod workflow;
pub mod working_context;
pub mod workspace;
