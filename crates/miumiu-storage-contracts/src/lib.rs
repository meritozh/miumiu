//! Storage integration contracts for MiuMiu.
//!
//! This crate exposes MMDB-backed service contracts at a clear storage
//! integration boundary. It depends on miumiu-contracts + nucleus-core +
//! mmdb. It does NOT open databases, schedule tasks, or do recall/compaction.
//!
//! Only trusted plugins that need MMDB native interfaces depend on this crate.
//! daemon-client/TUI do NOT depend on it.

pub mod context;
pub mod conversation;
pub mod mcp;
pub mod run;
pub mod skills;
pub mod store;
pub mod window_control;
pub mod working_context;

pub use context::*;
pub use conversation::*;
pub use mcp::*;
pub use run::*;
pub use skills::*;
pub use store::*;
pub use window_control::*;
pub use working_context::*;
