//! Distillation records can outlive the bundle that created them.
//! Session purge must erase them even when the worker is compiled out.
use mmdb::{StateMutation, StateStore};

pub(super) const NS: &str = "memory.distill_v1";

pub(super) fn plan_key(session: &str) -> Vec<u8> {
    format!("plan/{session}").into_bytes()
}

pub(super) fn watermark_key(session: &str) -> Vec<u8> {
    format!("watermark/{session}").into_bytes()
}

/// Deletes a purged session's plan and watermark. Repeating it does nothing.
pub(crate) fn forget_session(state: &StateStore, session: &str) -> anyhow::Result<()> {
    let mut mutations = Vec::new();
    for key in [plan_key(session), watermark_key(session)] {
        if state.get(NS, &key)?.is_some() {
            mutations.push(StateMutation::Delete { key, expected_revision: None });
        }
    }
    if !mutations.is_empty() {
        state.apply(NS, mutations)?;
    }
    Ok(())
}
