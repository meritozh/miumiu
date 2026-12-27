//! Legacy harness integration for external drivers.
mod acp_legacy;

pub(crate) use crate::agents::acp::Env;
#[cfg(test)]
pub(crate) use crate::agents::acp::{peer as acp_peer, AcpDriver};
pub(crate) use acp_legacy::driver_for;
pub(crate) use miumiu_contracts::harness::NativeBinding;
