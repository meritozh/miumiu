//! `ToolDyn` shim bridging our `ToolDispatch` seam into rig's agent tool loop.
//!
//! rig's `Agent` runs the tool-execution loop internally and dispatches tools
//! through `rig::tool::ToolDyn` (runtime string-name + JSON-string args), which
//! is exactly our `ToolDispatch` model. `DispatchTool` wraps one tool
//! definition and delegates execution to the shared `Arc<dyn ToolDispatch>` by
//! name — so House permission gating and lifecycle hooks (which live inside
//! `ToolRegistry::execute`, below the dispatch seam) are preserved unchanged.
//!
//! The shim also emits `AgentEvent::ToolStart`/`ToolEnd` directly around the
//! dispatch call. This is the source of truth for tool events: it has the real
//! `success`/`error` (rig folds tool errors into the result text and the stream
//! reports no failure), and it always fires regardless of how the provider
//! streamed the call. A shim-generated id correlates each start/end pair.

use std::sync::Arc;

use rig_core::completion::ToolDefinition;
use rig_core::tool::{ToolDyn, ToolError};
use rig_core::wasm_compat::WasmBoxedFuture;
use tokio::sync::broadcast;

use crate::agent::dispatch::ToolDispatch;
use crate::agent::types::{AgentEvent, AgentTool};

/// One rig tool backed by miumiu's `ToolDispatch`. All shims for a turn share
/// the same dispatch `Arc` and event sender; each carries the definition of the
/// single tool it represents.
pub struct DispatchTool {
    dispatch: Arc<dyn ToolDispatch>,
    def: AgentTool,
    events: broadcast::Sender<AgentEvent>,
}

impl DispatchTool {
    pub fn new(
        dispatch: Arc<dyn ToolDispatch>,
        def: AgentTool,
        events: broadcast::Sender<AgentEvent>,
    ) -> Self {
        Self {
            dispatch,
            def,
            events,
        }
    }

    /// Build the full set of rig tools from a dispatch's advertised tools,
    /// each wired to emit tool events on `events`.
    pub fn boxed_set(
        dispatch: Arc<dyn ToolDispatch>,
        events: broadcast::Sender<AgentEvent>,
    ) -> Vec<Box<dyn ToolDyn>> {
        dispatch
            .tools()
            .into_iter()
            .map(|def| {
                Box::new(DispatchTool::new(dispatch.clone(), def, events.clone())) as Box<dyn ToolDyn>
            })
            .collect()
    }
}

impl ToolDyn for DispatchTool {
    fn name(&self) -> String {
        self.def.name.clone()
    }

    fn definition<'a>(&'a self, _prompt: String) -> WasmBoxedFuture<'a, ToolDefinition> {
        let def = ToolDefinition {
            name: self.def.name.clone(),
            description: self.def.description.clone(),
            parameters: self.def.parameters_schema.clone(),
        };
        Box::pin(async move { def })
    }

    fn call<'a>(&'a self, args: String) -> WasmBoxedFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            let id = uuid::Uuid::new_v4().to_string();
            let name = self.def.name.clone();

            // Parse args; emit ToolStart with the parsed value (or the raw
            // string if it isn't valid JSON).
            let parsed = serde_json::from_str::<serde_json::Value>(&args);
            let start_args = parsed
                .as_ref()
                .cloned()
                .unwrap_or_else(|_| serde_json::Value::String(args.clone()));
            let _ = self.events.send(AgentEvent::ToolStart {
                tool_name: name.clone(),
                tool_call_id: id.clone(),
                arguments: start_args,
            });

            // On unparseable args, surface a tool error result (matching the
            // old loop: the model sees "Error: …", the event marks failure).
            let value = match parsed {
                Ok(value) => value,
                Err(error) => {
                    let message = format!("invalid arguments JSON: {error}");
                    let result = format!("Error: {message}");
                    let _ = self.events.send(AgentEvent::ToolEnd {
                        tool_name: name,
                        tool_call_id: id,
                        result: result.clone(),
                        success: false,
                        error: Some(message),
                    });
                    // Feed the error text back to the model as the tool result.
                    return Ok(result);
                }
            };

            match self.dispatch.dispatch(&name, value).await {
                Ok(output) => {
                    // Match rig's native `serialize_tool_output`: a bare JSON
                    // string is unwrapped to the raw string; everything else is
                    // serialized.
                    let result = match &output {
                        serde_json::Value::String(s) => s.clone(),
                        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
                    };
                    let _ = self.events.send(AgentEvent::ToolEnd {
                        tool_name: name,
                        tool_call_id: id,
                        result: result.clone(),
                        success: true,
                        error: None,
                    });
                    Ok(result)
                }
                Err(error) => {
                    let message = error.to_string();
                    let result = format!("Error: {message}");
                    let _ = self.events.send(AgentEvent::ToolEnd {
                        tool_name: name,
                        tool_call_id: id,
                        result: result.clone(),
                        success: false,
                        error: Some(message),
                    });
                    // Feed the error text back to the model (old-loop behavior).
                    Ok(result)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;

    struct EchoDispatch;

    #[async_trait]
    impl ToolDispatch for EchoDispatch {
        fn tools(&self) -> Vec<AgentTool> {
            vec![AgentTool {
                name: "echo".into(),
                description: "echoes input".into(),
                parameters_schema: json!({"type": "object"}),
            }]
        }
        async fn dispatch(
            &self,
            name: &str,
            args: serde_json::Value,
        ) -> anyhow::Result<serde_json::Value> {
            if name == "fail" {
                anyhow::bail!("boom");
            }
            Ok(json!({ "echoed": args }))
        }
    }

    fn shim(def: AgentTool) -> (DispatchTool, broadcast::Receiver<AgentEvent>) {
        let (tx, rx) = broadcast::channel(16);
        (DispatchTool::new(Arc::new(EchoDispatch), def, tx), rx)
    }

    #[tokio::test]
    async fn boxed_set_mirrors_dispatch_tools() {
        let (tx, _rx) = broadcast::channel(16);
        let tools = DispatchTool::boxed_set(Arc::new(EchoDispatch), tx);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name(), "echo");
    }

    #[tokio::test]
    async fn call_round_trips_and_emits_start_end() {
        let (tool, mut rx) = shim(EchoDispatch.tools().remove(0));
        let out = tool.call(r#"{"x":1}"#.to_string()).await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["echoed"]["x"], 1);

        let mut saw_start = false;
        let mut saw_end_ok = false;
        while let Ok(e) = rx.try_recv() {
            match e {
                AgentEvent::ToolStart { tool_name, .. } if tool_name == "echo" => saw_start = true,
                AgentEvent::ToolEnd { success, .. } => saw_end_ok = success,
                _ => {}
            }
        }
        assert!(saw_start);
        assert!(saw_end_ok);
    }

    #[tokio::test]
    async fn string_output_is_unwrapped_not_double_quoted() {
        struct StrDispatch;
        #[async_trait]
        impl ToolDispatch for StrDispatch {
            fn tools(&self) -> Vec<AgentTool> {
                vec![AgentTool {
                    name: "s".into(),
                    description: "s".into(),
                    parameters_schema: json!({}),
                }]
            }
            async fn dispatch(
                &self,
                _: &str,
                _: serde_json::Value,
            ) -> anyhow::Result<serde_json::Value> {
                Ok(serde_json::Value::String("done".into()))
            }
        }
        let (tx, _rx) = broadcast::channel(4);
        let tool = DispatchTool::new(Arc::new(StrDispatch), StrDispatch.tools().remove(0), tx);
        let out = tool.call("{}".to_string()).await.unwrap();
        assert_eq!(out, "done"); // not "\"done\""
    }

    #[tokio::test]
    async fn dispatch_error_emits_failed_tool_end_and_feeds_error_back() {
        let def = AgentTool {
            name: "fail".into(),
            description: "always fails".into(),
            parameters_schema: json!({}),
        };
        let (tool, mut rx) = shim(def);
        let out = tool.call("{}".to_string()).await.unwrap();
        assert!(out.contains("boom"));

        let mut saw_failed = false;
        while let Ok(e) = rx.try_recv() {
            if let AgentEvent::ToolEnd { success, error, .. } = e {
                if !success && error.as_deref().is_some_and(|s| s.contains("boom")) {
                    saw_failed = true;
                }
            }
        }
        assert!(saw_failed, "expected ToolEnd with success=false and error");
    }
}
