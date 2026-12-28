//! Core commands and projections shared by the private RPC connection and
//! the transitional API 4 adapter.
pub(crate) mod control;
mod error;
mod input;
pub(crate) mod memory;
pub(crate) mod projects;
pub(crate) mod sessions;
mod settings;
pub(crate) mod setup;
mod view;
pub(crate) mod watch;
mod workspace;

use crate::composition::Composition;
pub(crate) use error::invalid;
use error::{encoding, internal};
use miumiu_client::{self as wire, rpc::RpcError};
type Reply<T> = Result<T, RpcError>;

use miumiu_client::rpc::convert;
mod dispatch;
mod host;
mod phase;
mod server;
mod subscriptions;

pub use host::run_helper;

#[cfg(test)]
mod tests;
