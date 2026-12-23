//! "Delegate" tool: hands one task to a focused sub-agent and returns its
//! answer. The sub-agent runs as a child call (`run_agent_call`) of the
//! attempt that called the tool: in a session of its own, made for the tool
//! call, within the attempt's mode and features less delegation, so it
//! cannot delegate in turn.

use crate::features::{FeatureId, ORCHESTRATION_DELEGATE};
use crate::harness::ledger::Spend;
use crate::harness::HarnessSelection;
use crate::llm::types::ChatContentPart;
use crate::runtime::agent_call::{
    AgentCall, AgentCalls, CallNotStarted, CallParent, CallSession, CallStatus, ChildRequest,
};
use crate::tools::types::{ApprovalClass, NoToolEffect, Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use miumiu_contracts::permission::{InteractionMode, RuntimeMode};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

struct DelegateToolHandler {
    calls: AgentCalls,
    /// The system prompt the sub-agent runs under.
    instructions: String,
}

/// What the model asks of a delegate call.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegateInput {
    task: String,
    /// The harness profile to run the sub-agent on.
    harness: Option<String>,
    runtime_mode: Option<RuntimeMode>,
    /// Have the sub-agent only read.
    #[serde(default)]
    plan: bool,
}

#[async_trait::async_trait]
impl ToolHandler for DelegateToolHandler {
    /// Its child is keyed by the call's id, as `execute` keys it.
    fn calls_child(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        input: &Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let input = DelegateInput::deserialize(input).map_err(NoToolEffect::new)?;
        if input.task.trim().is_empty() {
            return Err(NoToolEffect::new(anyhow::anyhow!("delegate requires a 'task'")).into());
        }
        let not_called = |what: &str| NoToolEffect::new(anyhow::anyhow!("delegate runs only {what}"));
        let attempt = context.attempt.as_ref().ok_or_else(|| not_called("as a tool call of a harness attempt"))?;
        let key = context.invocation_id.clone().ok_or_else(|| not_called("as a tool call with an id"))?;
        let record = context.call_record.clone().ok_or_else(|| not_called("in a turn that records its calls"))?;
        let control = context.run_control.as_ref().ok_or_else(|| not_called("in a turn that keeps its limits"))?;
        let budget = control.child_budget().map_err(|stop| {
            NoToolEffect::new(anyhow::anyhow!("delegate has no budget left for a sub-agent ({stop}); answer with what you have"))
        })?;
        // What the child spent counts against its parent's limits from now
        // on, in the turn and, for a successor, in the ledger.
        let charge = |spend: Spend| {
            control.charge_child(spend.calls, spend.tokens);
            attempt.attempt.ledger.record_child_spend(&attempt.attempt.key, &key, spend)
        };
        let parent = CallParent {
            run: attempt.turn.run.clone(),
            attempt: Some(attempt.attempt.key.clone()),
            mode: attempt.attempt.grant.mode,
            features: attempt.attempt.features.clone(),
            workspace: attempt.attempt.grant.workspace.clone(),
            budget,
            stop: attempt.attempt.stop.clone(),
            round: None,
        };
        let call = AgentCall {
            session: CallSession::Child(ChildRequest {
                key: key.clone(),
                parent,
                instructions: self.instructions.clone(),
                sources: vec![record],
            }),
            selection: HarnessSelection {
                fixed: input.harness,
                runtime_mode: input.runtime_mode,
                interaction_mode: input.plan.then_some(InteractionMode::Plan),
                ..Default::default()
            },
            task: vec![ChatContentPart::text(input.task)],
            round: None,
        };
        let outcome = match self.calls.call(call).await {
            Ok(outcome) => outcome,
            Err(error) if error.is::<CallNotStarted>() => return Err(NoToolEffect::new(error).into()),
            Err(error) => {
                // The child may have run: what it spent is unknown.
                return Err(match charge(Spend { calls: None, tokens: None }) {
                    Ok(()) => error,
                    Err(unrecorded) => error.context(format!("its unknown spend was not recorded: {unrecorded:#}")),
                });
            }
        };
        charge(outcome.spend)?;
        // The child's ledger knows what a finished child did, so its parent's
        // call has a known result however it ended; only a child in doubt
        // leaves its parent's call in doubt.
        if outcome.status == CallStatus::EffectUnknown {
            anyhow::bail!(
                "delegated child run {} needs reconciliation: {}",
                outcome.run,
                outcome.text.as_deref().unwrap_or("its effects are unknown")
            );
        }
        Ok(json!({
            "status": outcome.status,
            "output": outcome.text.unwrap_or_else(|| "(no output)".into()),
            "childSession": outcome.session,
            "childRunId": outcome.run,
        }))
    }
}

/// The instructions a delegated sub-agent runs under: the assistant's system
/// prompt, narrowed to the one task.
pub fn sub_agent_instructions(system_prompt: &str) -> String {
    format!(
        "{system_prompt}\n\nYou are a focused sub-agent working on one task. \
         Complete it and return the final result. Do not delegate."
    )
}

/// The delegate tool: its calls run through `calls`, each sub-agent under
/// `instructions`.
pub fn build_delegate_tool(calls: AgentCalls, instructions: String) -> Tool {
    Tool {
        name: "delegate".into(),
        description: "Hand one focused task to a sub-agent and get its answer. \
            Use this for research, code exploration, or a second opinion. \
            The sub-agent has your tools but cannot delegate, and runs \
            within your mode."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "The specific task for the sub-agent to perform"
                },
                "harness": {
                    "type": "string",
                    "description": "The harness profile to run the sub-agent on; routing chooses when omitted"
                },
                "runtimeMode": {
                    "type": "string",
                    "enum": ["approval-required", "auto-accept-edits", "auto", "full-access"],
                    "description": "The runtime mode to run the sub-agent at, no wider than yours; when omitted, its harness's default within yours"
                },
                "plan": {
                    "type": "boolean",
                    "description": "Have the sub-agent only read"
                }
            },
            "required": ["task"],
            "additionalProperties": false
        }),
        output_schema: json!({
            "type": "object",
            "properties": {
                "status": { "enum": ["completed", "failed", "cancelled", "interrupted"] },
                "output": { "type": "string" },
                "childSession": { "type": "string" },
                "childRunId": { "type": "string" }
            },
            "required": ["status", "output", "childSession", "childRunId"]
        }),
        feature: FeatureId::new(ORCHESTRATION_DELEGATE).expect("static feature id is valid"),
        effect: ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::Child),
        distillable: false,
        handler: Arc::new(DelegateToolHandler { calls, instructions }),
    }
}
