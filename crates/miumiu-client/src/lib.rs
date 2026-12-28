//! Shared wire contracts for the CLI, desktop host and daemon.
mod settings;

pub use settings::*;

mod session;
mod wire;
pub use miumiu_contracts::daemon::DAEMON_API_VERSION_HEADER as API_VERSION_HEADER;
pub use miumiu_contracts::desktop_layout::{DesktopLayout, LayoutFormat, PutDesktopLayout};
pub use session::*;
pub use wire::*;

pub const API_VERSION: u32 = 3;

mod commands;
mod connection;
pub use connection::{Client, Error, Result};
mod stream;

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
