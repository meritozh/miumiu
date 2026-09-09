//! Tool registry: a flat map of `Tool` by name.
//!
//! Replaces the old two-map design (`interfaces` + `implementations`) with a
//! single `HashMap<String, Tool>`. Tools carry their schema, permission
//! metadata, and handler together. House permission gating happens in
//! `execute`, so every caller — rig agent loop, Rhai workflow engine, direct
//! API — goes through the same enforcement path.

use crate::house::broker::House;
use crate::tools::types::{Tool, ToolInvocationContext, ToolOutcome, ToolResult};
use futures::FutureExt;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::RwLock;

pub struct ToolRegistry {
    tools: RwLock<HashMap<String, Tool>>,
    house: Arc<House>,
}

impl ToolRegistry {
    pub fn new(house: Arc<House>) -> Self {
        Self {
            tools: RwLock::new(HashMap::new()),
            house,
        }
    }

    /// Register a tool (requires `&mut self` — use during initialization).
    pub fn register(&mut self, tool: Tool) {
        self.tools
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool.name.clone(), tool);
    }

    /// Register a tool through a shared reference. Uses interior mutability
    /// so tools can be added after the registry is wrapped in `Arc` (e.g.
    /// the delegate tool, which needs runtime state like the router).
    pub fn register_shared(&self, tool: Tool) {
        self.replace_shared(tool);
    }

    /// Replace a tool through a shared reference, returning the prior entry.
    /// Runtime-owned bridges use this to restore a shadowed tool when a
    /// dynamic provider disappears.
    pub fn replace_shared(&self, tool: Tool) -> Option<Tool> {
        self.tools
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool.name.clone(), tool)
    }

    /// Remove one exact tool name through a shared reference.
    pub fn unregister_shared(&self, name: &str) -> Option<Tool> {
        self.tools
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name)
    }

    /// Look up a tool by name.
    pub fn get(&self, name: &str) -> Option<Tool> {
        self.tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// Access the House permission broker for runtime policy updates.
    pub fn house(&self) -> &Arc<House> {
        &self.house
    }

    /// Execute a tool by name, with House permission checks and agent-type
    /// filtering. Returns `ToolResult` (never an `Err`) so callers can inspect
    /// `success` / `error` uniformly.
    pub async fn execute(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<ToolResult> {
        let tool = match self
            .tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(tool_name)
            .cloned()
        {
            Some(t) => t,
            None => {
                return Ok(ToolResult {
                    context_sources: Vec::new(),
                    success: false,
                    output: serde_json::Value::Null,
                    outcome: ToolOutcome::RejectedBeforeDispatch,
                    error: Some(format!("unknown tool: {tool_name}")),
                });
            }
        };

        self.execute_snapshot(&tool, input, context).await
    }

    /// Execute the exact registered tool snapshot exposed to a model turn.
    /// This keeps the effect contract, permission metadata, and handler bound
    /// to one dispatch even if a dynamic provider is reconciled concurrently.
    pub(crate) async fn execute_snapshot(
        &self,
        tool: &Tool,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<ToolResult> {
        let tool_name = tool.name.as_str();
        let agent_kind = context.agent_type;

        if !tool.allowed_agent_types.is_empty() && !tool.allowed_agent_types.contains(&agent_kind) {
            return Ok(ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::RejectedBeforeDispatch,
                error: Some(format!(
                    "agent type '{agent_kind}' not allowed for tool '{tool_name}'"
                )),
            });
        }

        // House permission check — each required ticket must be granted.
        if !tool.required_tickets.is_empty() {
            for domain in &tool.required_tickets {
                let request = crate::house::types::TicketRequest {
                    agent_type: agent_kind.to_string(),
                    domain: domain.clone(),
                    scope: None,
                    turn_id: context.run_id().map(str::to_string),
                };
                let result = self.house.request_ticket(&request).await;
                if let crate::house::types::TicketResult::Denied { reason } = result {
                    tracing::warn!(
                        tool = %tool_name,
                        agent_type = %agent_kind,
                        domain = %domain,
                        "tool permission denied: {reason}"
                    );
                    return Ok(ToolResult {
                        context_sources: Vec::new(),
                        success: false,
                        output: serde_json::Value::Null,
                        outcome: ToolOutcome::RejectedBeforeDispatch,
                        error: Some(format!("permission denied: {reason}")),
                    });
                }
            }
        }

        // Wrap handler execution in catch_unwind so a panic in any tool
        // handler degrades to a clean error result rather than crashing the
        // agent turn. The AssertUnwindSafe wrapper is acceptable here: we
        // treat the tool handler as a black box and don't rely on any
        // invariants being preserved across a panic.
        let handler_future = AssertUnwindSafe(tool.handler.execute_with_sources(input, context));
        match handler_future.catch_unwind().await {
            Ok(Ok(output)) => Ok(ToolResult {
                context_sources: output.sources,
                success: true,
                output: output.value,
                outcome: ToolOutcome::Succeeded,
                error: None,
            }),
            Ok(Err(err)) => Ok(ToolResult {
                context_sources: Vec::new(),
                success: false,
                output: serde_json::Value::Null,
                outcome: ToolOutcome::dispatched_failure(tool.effect),
                error: Some(err.to_string()),
            }),
            Err(panic_payload) => {
                let panic_msg = panic_payload
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic_payload.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown panic".to_string());
                tracing::error!(
                    tool = %tool_name,
                    "tool handler panicked: {panic_msg}"
                );
                Ok(ToolResult {
                    context_sources: Vec::new(),
                    success: false,
                    output: serde_json::Value::Null,
                    outcome: ToolOutcome::dispatched_failure(tool.effect),
                    error: Some(format!("tool handler panicked: {panic_msg}")),
                })
            }
        }
    }

    /// List all registered tools (for building rig tool sets or TUI display).
    pub fn list_tools(&self) -> Vec<Tool> {
        self.tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }
}
