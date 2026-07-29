//! "Delegate" tool: spawns a focused sub-agent to work on a subtask and
//! returns its final output. Wires the `SubAgentRegistry` for lifecycle
//! tracking so the TUI right panel can show live progress.
//!
//! Abort propagation: the child `Agent`'s cooperative-cancellation flag is
//! registered with `SubAgentRegistry` right after construction. When
//! `abort_all_turns()` (or `shutdown()`) calls `sub_agents.abort_all()`,
//! every running sub-agent's flag is set to `true`, which the `AbortHook`
//! in the agent loop picks up at the next model-call / tool-call /
//! text-delta boundary — so the sub-agent terminates promptly.

use crate::agent::core::Agent;
use crate::agent::subagent::{SubAgentRegistry, SubAgentStatus};
use crate::agent::types::AgentConfig;
use crate::llm::router::LlmRouter;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{AgentKind, Tool, ToolHandler, ToolInvocationContext};
use serde_json::{json, Value};
use std::sync::Arc;

/// Maximum delegate recursion depth. Level 0 = main agent, level 1 = first
/// sub-agent, level 2 = sub-sub-agent. Beyond this, delegate calls are
/// rejected with a clear error.
const MAX_DELEGATE_DEPTH: usize = 2;

pub struct DelegateToolHandler {
    pub router: Arc<LlmRouter>,
    pub tool_registry: Arc<ToolRegistry>,
    pub sub_agents: Arc<SubAgentRegistry>,
    pub system_prompt: String,
    /// Current delegation depth (0 = main agent).
    pub depth: usize,
}

#[async_trait::async_trait]
impl ToolHandler for DelegateToolHandler {
    async fn execute(
        &self,
        input: &Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        if self.depth >= MAX_DELEGATE_DEPTH {
            return Ok(json!({
                "status": "error",
                "error": format!(
                    "delegate depth limit ({MAX_DELEGATE_DEPTH}) reached — \
                     work on the task directly instead of delegating further"
                )
            }));
        }

        let task = input
            .get("task")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if task.is_empty() {
            anyhow::bail!("delegate requires a 'task' field");
        }

        let label = input
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("delegate")
            .to_string();

        let handle = self
            .sub_agents
            .register(context.run_id().map(str::to_string), &label);
        handle.mark_running();
        let agent_id = handle.id().to_string();

        let router = self.router.clone();
        let tool_registry = self.tool_registry.clone();
        let system_prompt = self.system_prompt.clone();
        let sub_agents = self.sub_agents.clone();

        // Spawn the sub-agent in a detached tokio task. We use a oneshot
        // channel to receive the result so we can register the abort handle
        // for cooperative cancellation (see SubAgentRegistry::abort_all).
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let agent_id_clone = agent_id.clone();
        let sub_agents_clone = sub_agents.clone();

        let join_handle = tokio::spawn(async move {
            let agent_id = agent_id_clone;
            let sub_agents = sub_agents_clone;

            let agent = Agent::new(
                router,
                tool_registry,
                AgentConfig {
                    system_prompt: format!(
                        "{system_prompt}\n\nYou are a focused sub-agent working on a single task. \
                         Complete the task and return your final answer. Be thorough but concise. \
                         Do NOT use the delegate tool — work directly."
                    ),
                    agent_kind: AgentKind::Subagent,
                    ..Default::default()
                },
            );

            // Register the child agent's cooperative-cancellation flag so
            // abort_all() can trip it from outside.
            sub_agents.register_abort_handle(&agent_id, agent.abort_handle());

            // Forward text deltas from the child agent to the registry so
            // the TUI right panel shows live progress.
            let mut rx = agent.subscribe();
            let text_agents = sub_agents.clone();
            let text_id = agent_id.clone();
            let text_task = tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(crate::agent::types::AgentEvent::TextDelta { delta }) => {
                            text_agents.record_text(&text_id, &delta);
                        }
                        Ok(crate::agent::types::AgentEvent::Done { .. })
                        | Ok(crate::agent::types::AgentEvent::Error { .. }) => break,
                        Err(_) => break,
                        _ => {}
                    }
                }
            });

            // Drive the sub-agent's turn. If abort_all() was called, the
            // AbortHook in the agent loop terminates this promptly.
            let prompt_result = agent.prompt(&task).await;

            // Give the text-forwarding task a moment to drain.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), text_task).await;

            // Determine the result and record finish status on the registry.
            let (response, status, error) = match prompt_result {
                Ok(()) => {
                    let messages = agent.messages().await;
                    let final_text = messages
                        .iter()
                        .rev()
                        .find(|m| m.role() == "assistant")
                        .map(|m| m.text_for_storage())
                        .unwrap_or_else(|| "(no output)".to_string());
                    (
                        json!({ "status": "ok", "output": final_text }),
                        SubAgentStatus::Done,
                        None,
                    )
                }
                Err(e) => {
                    let err_msg = e.to_string();
                    // Distinguish abort from genuine failure.
                    let is_abort = err_msg.contains("aborted");
                    let status = if is_abort {
                        SubAgentStatus::Aborted
                    } else {
                        SubAgentStatus::Failed
                    };
                    (
                        json!({ "status": "error", "error": err_msg }),
                        status,
                        Some(err_msg),
                    )
                }
            };

            // Record finish on the registry. This also removes the abort
            // handle (see SubAgentRegistry::record_finish).
            sub_agents.record_finish(&agent_id, status, error);

            // Send the response back to the caller.
            let _ = result_tx.send(response);
        });

        // We intentionally do NOT store `join_handle` for abort purposes.
        // Cooperative cancellation via the abort handle (registered above
        // inside the spawn) is the primary mechanism — it gives the
        // sub-agent a chance to clean up. The JoinHandle is dropped here;
        // if abort_all() fires, the flag trips the agent loop, the spawned
        // task completes, and `result_rx` resolves normally.
        drop(join_handle);

        // Wait for the sub-agent to produce a result.
        let final_result = match result_rx.await {
            Ok(value) => value,
            Err(_recv_error) => {
                // The oneshot sender was dropped without sending. This can
                // happen if the spawned task panicked or was cancelled.
                // Record a failure so the registry reflects it.
                sub_agents.record_finish(
                    &agent_id,
                    SubAgentStatus::Failed,
                    Some("sub-agent task ended without producing a result".to_string()),
                );
                json!({
                    "status": "error",
                    "error": "sub-agent task ended unexpectedly"
                })
            }
        };

        // Consume the handle so its Drop impl doesn't overwrite the status
        // we already recorded via record_finish above.
        handle.consume();

        Ok(final_result)
    }
}

/// Build a complete `Tool` for the delegate tool.
pub fn build_delegate_tool(
    router: Arc<LlmRouter>,
    tool_registry: Arc<ToolRegistry>,
    sub_agents: Arc<SubAgentRegistry>,
    system_prompt: String,
) -> Tool {
    let handler = DelegateToolHandler {
        router,
        tool_registry,
        sub_agents,
        system_prompt,
        depth: 0,
    };

    Tool {
        name: "delegate".into(),
        description: "Spawn a focused sub-agent to work on a subtask. \
            Use this for parallel research, code exploration, or when you \
            need a second opinion. The sub-agent has access to the same tools."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "The specific task for the sub-agent to perform"
                },
                "label": {
                    "type": "string",
                    "description": "Short label for tracking (e.g. 'research', 'code-review')"
                }
            },
            "required": ["task"]
        }),
        required_tickets: vec!["carrier".into()],
        allowed_agent_types: vec![AgentKind::Main],
        handler: Arc::new(handler),
    }
}
