//! Application-scoped work projections and native work management.
mod client;
mod export;
mod form;
mod outbox;
mod state;
pub(super) use client::{
    channel, run, startup_failed, unavailable_reason, WorkChannels, WorkHandle,
};

mod labels;
mod list;
mod panels;
mod view;
pub(super) use view::{WorkViewEvent, WorkWorkspace};
