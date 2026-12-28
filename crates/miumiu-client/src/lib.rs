//! Public command types and the private desktop RPC protocol.
mod desktop_layout;
pub mod rpc;
mod session;
mod settings;
mod wire;

pub use desktop_layout::{DesktopLayout, LayoutFormat, PutDesktopLayout};
pub use session::*;
pub use settings::*;
pub use wire::*;

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
