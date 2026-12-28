//! Shared wire contracts for the CLI, desktop host and daemon.
mod commands;
mod connection;
pub mod daemon;
mod desktop_layout;
pub mod rpc;
mod session;
mod settings;
mod stream;
mod wire;

pub use connection::{Client, Error, Result};
pub use desktop_layout::{DesktopLayout, LayoutFormat, PutDesktopLayout};
pub use session::*;
pub use settings::*;
pub use wire::*;

pub const API_VERSION: u32 = 4;
pub const API_VERSION_HEADER: &str = "x-miumiu-api-version";
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
