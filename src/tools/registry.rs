use crate::hooks::engine::HookEngine;
use crate::house::broker::House;
use crate::tools::types::{ToolImplementation, ToolInterface, ToolInvocationContext, ToolResult};
use std::collections::HashMap;
use std::sync::Arc;

pub struct ToolRegistry {
    interfaces: HashMap<String, ToolInterface>,
    implementations: HashMap<String, Vec<ToolImplementation>>,
    house: Arc<House>,
    hook_engine: Arc<HookEngine>,
}

impl ToolRegistry {
    pub fn new(house: Arc<House>, hook_engine: Arc<HookEngine>) -> Self {
        Self {
            interfaces: HashMap::new(),
            implementations: HashMap::new(),
            house,
            hook_engine,
        }
    }

    pub fn register_interface(&mut self, iface: ToolInterface) {
        self.interfaces.insert(iface.name.clone(), iface);
    }

    pub fn register_implementation(&mut self, imp: ToolImplementation) {
        self.implementations
            .entry(imp.interface_name.clone())
            .or_default()
            .push(imp);
    }

    pub fn get_interface(&self, name: &str) -> Option<&ToolInterface> {
        self.interfaces.get(name)
    }

    fn resolve_implementation(&self, interface_name: &str) -> Option<&ToolImplementation> {
        let imp_list = self.implementations.get(interface_name)?;
        imp_list.iter().max_by_key(|i| i.priority)
    }

    pub async fn execute(
        &self,
        tool_name: &str,
        input: &serde_json::Value,
        context: &ToolInvocationContext,
    ) -> anyhow::Result<ToolResult> {
        let iface = match self.interfaces.get(tool_name) {
            Some(i) => i,
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: serde_json::Value::Null,
                    error: Some(format!("unknown tool: {tool_name}")),
                });
            }
        };

        let agent_kind = context.agent_type;

        if !iface.allowed_agent_types.is_empty()
            && !iface.allowed_agent_types.contains(&agent_kind)
        {
            return Ok(ToolResult {
                success: false,
                output: serde_json::Value::Null,
                error: Some(format!(
                    "agent type '{agent_kind}' not allowed for tool '{tool_name}'"
                )),
            });
        }

        let imp = match self.resolve_implementation(tool_name) {
            Some(i) => i,
            None => {
                return Ok(ToolResult {
                    success: false,
                    output: serde_json::Value::Null,
                    error: Some(format!(
                        "no implementation available for tool '{tool_name}'"
                    )),
                });
            }
        };

        if !iface.required_tickets.is_empty() {
            let request = crate::house::types::TicketRequest {
                agent_type: agent_kind.to_string(),
                domain: iface.required_tickets[0].clone(),
                scope: None,
            };
            let result = self.house.request_ticket(&request).await;
            if let crate::house::types::TicketResult::Denied { reason } = result {
                return Ok(ToolResult {
                    success: false,
                    output: serde_json::Value::Null,
                    error: Some(format!("permission denied: {reason}")),
                });
            }
        }

        // Hook engine still receives a JSON value (since hook scripts are
        // schema-less) but it's now built via serde so the camelCase keys
        // come from the typed structs, not hand-written string literals.
        let context_json = serde_json::to_value(context).unwrap_or_default();
        let payload = serde_json::json!({
            "toolName": tool_name,
            "input": input,
            "context": context_json,
        });

        let before_result = self.hook_engine.emit_before("tool:before", &payload).await;
        if before_result.cancelled {
            return Ok(ToolResult {
                success: false,
                output: serde_json::Value::Null,
                error: Some(format!(
                    "cancelled by hook: {}",
                    before_result.reason.unwrap_or_default()
                )),
            });
        }

        self.hook_engine.emit("tool:before", &payload).await;

        match imp.handler.execute(input).await {
            Ok(output) => {
                let after_payload = serde_json::json!({
                    "toolName": tool_name,
                    "input": input,
                    "context": &context_json,
                    "result": &output,
                });
                self.hook_engine.emit("tool:after", &after_payload).await;
                Ok(ToolResult {
                    success: true,
                    output,
                    error: None,
                })
            }
            Err(err) => {
                let after_payload = serde_json::json!({
                    "toolName": tool_name,
                    "input": input,
                    "context": &context_json,
                    "error": err.to_string(),
                });
                self.hook_engine.emit("tool:after", &after_payload).await;
                Ok(ToolResult {
                    success: false,
                    output: serde_json::Value::Null,
                    error: Some(err.to_string()),
                })
            }
        }
    }

    pub fn list_available(&self) -> Vec<&ToolInterface> {
        self.interfaces
            .values()
            .filter(|iface| self.resolve_implementation(&iface.name).is_some())
            .collect()
    }
}
