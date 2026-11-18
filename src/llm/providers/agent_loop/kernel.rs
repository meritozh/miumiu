//! Pure transitions at a complete step boundary. The driver performs I/O
//! only after the corresponding host checks and durable request/response.
use super::{ControlledStop, RIG_EPOCH_MAX_TURNS};
use anyhow::{ensure, Result};
use rig_core::{completion::AssistantContent, message::ToolCall, OneOrMany};
use std::collections::HashSet;

pub(super) enum NextStep {
    Stop(ControlledStop),
    Rebind,
    Checkpoint,
    RequestModel,
}

pub(super) fn next_step(
    stopped: Option<ControlledStop>,
    route_changed: bool,
    epoch_steps: usize,
) -> NextStep {
    if let Some(stop) = stopped {
        NextStep::Stop(stop)
    } else if route_changed {
        NextStep::Rebind
    } else if epoch_steps >= RIG_EPOCH_MAX_TURNS {
        NextStep::Checkpoint
    } else {
        NextStep::RequestModel
    }
}

pub(super) enum Response {
    Complete,
    RunTools(Vec<ToolCall>),
}
impl Response {
    pub fn classify(content: &OneOrMany<AssistantContent>, has_text: bool) -> Result<Self> {
        let mut ids = HashSet::new();
        let mut calls = Vec::new();
        for part in content.iter() {
            if let AssistantContent::ToolCall(call) = part {
                ensure!(
                    !call.id.trim().is_empty() && ids.insert(&call.id),
                    "missing or duplicate provider tool call id"
                );
                calls.push(call.clone());
            }
        }
        if calls.is_empty() {
            ensure!(
                has_text
                    || content.iter().any(
                        |c| matches!(c,AssistantContent::Text(t) if !t.text.trim().is_empty())
                            || matches!(c, AssistantContent::Image(_))
                    ),
                "model returned no answer or tool calls"
            );
            Ok(Self::Complete)
        } else {
            Ok(Self::RunTools(calls))
        }
    }
    pub fn calls(&self) -> &[ToolCall] {
        match self {
            Self::Complete => &[],
            Self::RunTools(calls) => calls,
        }
    }
}
