//! Background memory projection worker loop.
//!
//! Moved here from `runtime::chat_runtime` in Phase 6b. The loop is zero-coupled
//! from sessions: it only drains an [`AssistantMemory`] projection queue in
//! response to wakeups, so it now lives next to the memory implementation and
//! is spawned directly by the memory feature plugin.

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::system::AssistantMemory;

const MEMORY_WORKER_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
const MEMORY_WORKER_STALL_RETRY_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
];

pub async fn memory_worker_loop(memory: Arc<AssistantMemory>, mut wakeups: mpsc::Receiver<()>) {
    while wakeups.recv().await.is_some() {
        while wakeups.try_recv().is_ok() {}
        let mut stalled_retries = 0;
        let mut pass_start_cursor: Option<Option<Vec<u8>>> = None;
        let mut pass_wrapped = false;
        loop {
            match memory.drain(MEMORY_WORKER_DRAIN_BUDGET).await {
                Ok(report) if report.fully_drained => break,
                Ok(report) if report.accepted_jobs == 0 => {
                    tracing::debug!(
                        pending_jobs = report.pending_jobs,
                        "memory worker has unresolved jobs but nothing schedulable"
                    );
                    break;
                }
                Ok(report) if report.retired_jobs > 0 => {
                    // A bounded batch left the scheduler. Yield so live turns
                    // can acquire short memory gates, then continue this same
                    // wake until even very large startup backlogs are drained.
                    stalled_retries = 0;
                    pass_start_cursor = None;
                    pass_wrapped = false;
                    tokio::task::yield_now().await;
                }
                Ok(report) => {
                    let start_cursor = pass_start_cursor
                        .get_or_insert_with(|| report.scheduler_cursor_before.clone());
                    pass_wrapped |= report.scheduler_wrapped;
                    let completed_pass = match start_cursor {
                        None => report.scheduler_reached_end,
                        Some(start_cursor) => {
                            pass_wrapped
                                && (report.scheduler_reached_end
                                    || report
                                        .scheduler_cursor_after
                                        .as_deref()
                                        .is_some_and(|after| after >= start_cursor.as_slice()))
                        }
                    };
                    if !completed_pass {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    pass_start_cursor = None;
                    pass_wrapped = false;
                    let Some(delay) = MEMORY_WORKER_STALL_RETRY_DELAYS.get(stalled_retries) else {
                        tracing::debug!(
                            pending_jobs = report.pending_jobs,
                            "memory worker stopped after bounded stalled retries"
                        );
                        break;
                    };
                    stalled_retries += 1;
                    tracing::debug!(
                        pending_jobs = report.pending_jobs,
                        timed_out = report.timed_out,
                        "memory worker will retry stalled jobs"
                    );
                    tokio::time::sleep(*delay).await;
                }
                Err(error) => {
                    let Some(delay) = MEMORY_WORKER_STALL_RETRY_DELAYS.get(stalled_retries) else {
                        tracing::warn!("memory worker stopped after drain failures: {error}");
                        break;
                    };
                    stalled_retries += 1;
                    tracing::warn!("memory worker drain failed: {error}");
                    tokio::time::sleep(*delay).await;
                }
            }
        }
    }
}
