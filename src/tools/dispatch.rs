//! Dispatch bridge between model tool calls and immutable `ToolSetSnapshot`s.

use std::sync::Arc;

use tokio::sync::{broadcast, oneshot};

use crate::agent::types::{AgentEvent, AgentTool};
use crate::features::{FeatureScopeId, FeatureSnapshot};
use crate::runtime::context::ContextTurn;
use crate::runtime::graph::model::EffectClass;
use crate::runtime::run::RunContext;
use crate::tools::registry::{ToolRegistry, ToolSetSnapshot};
use crate::tools::types::{Tool, ToolInvocationContext, ToolOutcome};

/// Maximum characters in a serialized tool result before it is truncated.
const MAX_TOOL_OUTPUT_CHARS: usize = 50_000;

pub struct ToolCallDispatch<'a> {
    pub snapshot: &'a ToolSetSnapshot,
    pub tool: &'a Tool,
    pub call_id: String,
    pub args: String,
    pub abort: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// The run control of the turn that makes the call, whose limits an
    /// agent call the tool makes spends from.
    pub(crate) control: Option<Arc<crate::llm::providers::agent_loop::AgentRunControl>>,
    pub run_context: Option<RunContext>,
    pub events: Option<&'a broadcast::Sender<AgentEvent>>,
    pub context: Option<&'a Arc<ContextTurn>>,
    pub result_gate: Option<oneshot::Receiver<()>>,
}

fn validate_tool_arguments(
    tool_name: &str,
    schema: &serde_json::Value,
    args: &serde_json::Value,
) -> Result<(), String> {
    let has_structure = schema.get("properties").is_some()
        || schema.get("type").is_some()
        || schema.get("required").is_some();
    if !has_structure {
        return Ok(());
    }
    let compiled = jsonschema::Validator::new(schema)
        .map_err(|e| format!("tool '{tool_name}' has invalid input schema: {e}"))?;
    compiled
        .validate(args)
        .map_err(|e| format!("tool '{tool_name}' arguments failed schema validation: {e}"))
}

async fn emit_event(
    context: Option<&Arc<ContextTurn>>,
    events: Option<&broadcast::Sender<AgentEvent>>,
    gate: &mut Option<oneshot::Receiver<()>>,
    event: AgentEvent,
    sources: Vec<mmdb::context::RecordPin>,
) -> anyhow::Result<Option<mmdb::context::RecordPin>> {
    if matches!(&event, AgentEvent::ToolEnd { .. }) {
        if let Some(prior) = gate.take() {
            let _ = prior.await;
        }
    }
    let source = if let Some(ctx) = context {
        Some(ctx.emit_receipt_with_sources(event.clone(), sources).await?)
    } else {
        None
    };
    if let Some(tx) = events {
        let _ = tx.send(event);
    }
    Ok(source)
}

async fn reject_dispatch(
    context: Option<&Arc<ContextTurn>>,
    events: Option<&broadcast::Sender<AgentEvent>>,
    gate: &mut Option<oneshot::Receiver<()>>,
    tool_name: String,
    tool_call_id: String,
    message: String,
) -> anyhow::Result<String> {
    let result = format_tool_error(&tool_name, &message);
    emit_event(
        context,
        events,
        gate,
        AgentEvent::ToolEnd {
            tool_name,
            tool_call_id,
            result: result.clone(),
            success: false,
            outcome: ToolOutcome::RejectedBeforeDispatch,
            error: Some(message),
        },
        Vec::new(),
    )
    .await?;
    Ok(result)
}

pub async fn dispatch_tool_call(dispatch: ToolCallDispatch<'_>) -> anyhow::Result<String> {
    let ToolCallDispatch {
        snapshot,
        tool,
        call_id,
        args,
        abort,
        control,
        run_context,
        events,
        context,
        mut result_gate,
    } = dispatch;
    let name = tool.name.clone();
    let parsed = serde_json::from_str::<serde_json::Value>(&args);
    let start_args = parsed
        .as_ref()
        .cloned()
        .unwrap_or_else(|_| serde_json::Value::String(args.clone()));

    let call_record = emit_event(
        context,
        events,
        &mut result_gate,
        AgentEvent::ToolStart {
            tool_name: name.clone(),
            tool_call_id: call_id.clone(),
            arguments: start_args,
            effect_contract: tool.effect,
        },
        Vec::new(),
    )
    .await?;

    let value = match parsed {
        Ok(value) => value,
        Err(error) => {
            return reject_dispatch(
                context,
                events,
                &mut result_gate,
                name,
                call_id,
                format!("invalid arguments JSON: {error}"),
            )
            .await;
        }
    };

    if let Err(message) = validate_tool_arguments(&name, &tool.input_schema, &value) {
        return reject_dispatch(context, events, &mut result_gate, name, call_id, message).await;
    }

    let mut ctx =
        ToolInvocationContext::from_snapshot(snapshot.scope(), snapshot.feature_digest())
            .with_execution(snapshot.execution().cloned())
            .with_invocation_id(call_id.clone());
    ctx.attempt_abort = abort;
    ctx.run_control = control;
    ctx.call_record = call_record;
    ctx.user_turn = context.and_then(|c| c.user_turn()).cloned();
    if let Some(run) = run_context {
        ctx = ctx.with_run(run);
    }

    let native = context.and_then(|c| c.native_attempt());
    ctx.attempt = native
        .clone()
        .zip(context.cloned())
        .map(|(attempt, turn)| crate::harness::native::DispatchAttempt { attempt, turn });
    let effectful = !matches!(
        tool.effect.effect_class,
        EffectClass::Pure | EffectClass::ReadOnly
    );
    let prepared = if let (Some(attempt), Some(ctx_turn)) = (&native, context) {
        let admission = if effectful {
            attempt.before_effect(ctx_turn, &call_id, tool, &value).await
        } else {
            attempt.before_read(ctx_turn).await.map(|()| None)
        };
        match admission {
            Ok(handler) => handler,
            Err(error) => {
                return reject_dispatch(
                    context,
                    events,
                    &mut result_gate,
                    name,
                    call_id,
                    error.to_string(),
                )
                .await;
            }
        }
    } else {
        None
    };

    let tool_result = snapshot
        .execute_prepared(&name, &value, &ctx, prepared.as_ref())
        .await;
    if tool_result.success {
        let raw_result = match &tool_result.output {
            serde_json::Value::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
        };
        let result = if context.is_none() && raw_result.chars().count() > MAX_TOOL_OUTPUT_CHARS {
            let truncated: String = raw_result.chars().take(MAX_TOOL_OUTPUT_CHARS).collect();
            let total = raw_result.chars().count();
            tracing::warn!(tool_name = %name, total_chars = total, limit = MAX_TOOL_OUTPUT_CHARS, "tool result truncated");
            format!("{truncated}\n\n... [truncated: {total} chars total, showing first {MAX_TOOL_OUTPUT_CHARS}]")
        } else {
            raw_result.clone()
        };
        let source = emit_event(
            context,
            events,
            &mut result_gate,
            AgentEvent::ToolEnd {
                tool_name: name,
                tool_call_id: call_id.clone(),
                result: raw_result,
                success: true,
                outcome: tool_result.outcome,
                error: None,
            },
            tool_result.context_sources,
        )
        .await?;
        if let Some(attempt) = native.as_ref().filter(|_| effectful) {
            attempt.receipt(&call_id, tool_result.outcome, source.clone())?;
        }
        if context.is_some() {
            return Ok(serde_json::json!({
                "result": serde_json::from_str::<serde_json::Value>(&result).unwrap_or(serde_json::Value::String(result)),
                "source": source,
            })
            .to_string());
        }
        return Ok(result);
    }

    let message = tool_result.error.unwrap_or_else(|| "tool failed".into());
    let diagnostic = format_tool_error(&name, &message);
    let source = emit_event(
        context,
        events,
        &mut result_gate,
        AgentEvent::ToolEnd {
            tool_name: name,
            tool_call_id: call_id.clone(),
            result: serde_json::to_string(&tool_result.output)
                .unwrap_or_else(|_| diagnostic.clone()),
            success: false,
            outcome: tool_result.outcome,
            error: Some(message),
        },
        Vec::new(),
    )
    .await?;
    if let Some(attempt) = native.as_ref().filter(|_| effectful) {
        attempt.receipt(&call_id, tool_result.outcome, source)?;
    }
    Ok(diagnostic)
}

fn categorize_tool_error(message: &str) -> (&'static str, Option<&'static str>) {
    let lower = message.to_lowercase();
    if lower.contains("permission denied")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
    {
        ("permission", Some("Request permission from the user or try a different approach."))
    } else if lower.contains("not found") || lower.contains("no such file") {
        ("not_found", Some("Check the path exists or try a different location."))
    } else if lower.contains("invalid argument")
        || lower.contains("schema validation")
        || lower.contains("invalid arguments")
    {
        ("invalid_args", Some("Fix the arguments and try again."))
    } else if lower.contains("timeout") || lower.contains("timed out") {
        ("timeout", Some("The operation timed out. Try again with a smaller scope."))
    } else if lower.contains("network") || lower.contains("connection") {
        ("network", Some("Network issue. Check connectivity and retry."))
    } else {
        ("execution", None)
    }
}

fn format_tool_error(tool_name: &str, message: &str) -> String {
    let (category, suggestion) = categorize_tool_error(message);
    let mut obj = serde_json::json!({
        "error": true,
        "tool": tool_name,
        "category": category,
        "message": message,
    });
    if let Some(sug) = suggestion {
        obj["suggestion"] = serde_json::Value::String(sug.to_string());
    }
    serde_json::to_string(&obj).unwrap_or_else(|_| format!("Error: {message}"))
}

/// Build tool definitions for display/inspection (without event wiring).
pub fn list_tool_definitions(
    registry: Arc<ToolRegistry>,
    feature_scope: FeatureScopeId,
    features: &FeatureSnapshot,
) -> Vec<AgentTool> {
    registry
        .snapshot(feature_scope, features)
        .list_tools()
        .into_iter()
        .map(|tool| AgentTool {
            name: tool.name,
            description: tool.description,
            parameters_schema: tool.input_schema,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::{FeatureId, WORKSPACE_READ, WORKSPACE_WRITE};
    use crate::tools::types::{ToolEffectContract, ToolHandler};
    use std::sync::Mutex as StdMutex;

    fn make_tool(name: &str, schema: serde_json::Value, effect: ToolEffectContract, handler: Arc<dyn ToolHandler>) -> Tool {
        Tool {
            name: name.into(),
            description: name.into(),
            input_schema: schema,
            output_schema: serde_json::json!({"type": "object"}),
            feature: FeatureId::new(WORKSPACE_READ).unwrap(),
            effect,
            distillable: false,
            handler,
        }
    }

    struct EchoHandler;
    #[async_trait::async_trait]
    impl ToolHandler for EchoHandler {
        async fn execute(&self, input: &serde_json::Value, _context: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({ "echoed": input }))
        }
    }

    async fn call_snapshot(
        snapshot: &ToolSetSnapshot,
        name: &str,
        args: &str,
        run_context: Option<RunContext>,
        events: Option<&broadcast::Sender<AgentEvent>>,
    ) -> String {
        let tool = snapshot.get(name).unwrap();
        dispatch_tool_call(ToolCallDispatch {
            snapshot,
            tool: &tool,
            call_id: "call-1".into(),
            args: args.into(),
            abort: None,
            control: None,
            run_context,
            events,
            context: None,
            result_gate: None,
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn dispatch_round_trips_validates_and_preserves_run_and_uncertainty() {
        let registry = Arc::new(ToolRegistry::new());
        let observed = Arc::new(StdMutex::new(None::<ToolInvocationContext>));
        struct CaptureHandler(Arc<StdMutex<Option<ToolInvocationContext>>>);
        #[async_trait::async_trait]
        impl ToolHandler for CaptureHandler {
            async fn execute(&self, input: &serde_json::Value, ctx: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
                *self.0.lock().unwrap() = Some(ctx.clone());
                Ok(serde_json::json!({"echoed": input}))
            }
        }
        struct FailsHandler;
        #[async_trait::async_trait]
        impl ToolHandler for FailsHandler {
            async fn execute(&self, _: &serde_json::Value, _: &ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
                anyhow::bail!("handler failed after dispatch")
            }
        }
        let greet_schema = serde_json::json!({"type": "object", "properties": {"x": {"type": "integer"}}, "required": ["x"]});
        let _regs = [
            registry.register_scoped(FeatureScopeId::GLOBAL, make_tool("echo", greet_schema, ToolEffectContract::pure(), Arc::new(CaptureHandler(observed.clone())))).unwrap(),
            registry.register_scoped(FeatureScopeId::GLOBAL, make_tool("ro_fail", serde_json::json!({"type": "object"}), ToolEffectContract::read_only(), Arc::new(FailsHandler))).unwrap(),
            registry.register_scoped(FeatureScopeId::GLOBAL, make_tool("wr_fail", serde_json::json!({"type": "object"}), ToolEffectContract::idempotent_write(), Arc::new(FailsHandler))).unwrap(),
        ];
        let snap = registry.snapshot(FeatureScopeId::GLOBAL, &crate::features::standard_snapshot());
        let (tx, mut rx) = broadcast::channel(16);
        let run_ctx = RunContext::chat("thread-1", &FeatureSnapshot::default()).with_step(2);

        let parsed: serde_json::Value = serde_json::from_str(&call_snapshot(&snap, "echo", r#"{"x":1}"#, Some(run_ctx.clone()), Some(&tx)).await).unwrap();
        assert_eq!(parsed["echoed"]["x"], 1);
        let inv = observed.lock().unwrap().clone().unwrap();
        assert_eq!((inv.run_id(), inv.idempotency_key()), (Some(run_ctx.run_id.as_str()), inv.invocation_id.as_deref()));

        let bad: serde_json::Value = serde_json::from_str(&call_snapshot(&snap, "echo", r#"{"y":2}"#, None, Some(&tx)).await).unwrap();
        assert_eq!((&bad["error"], &bad["category"]), (&serde_json::json!(true), &serde_json::json!("invalid_args")));

        call_snapshot(&snap, "ro_fail", "{}", None, Some(&tx)).await;
        call_snapshot(&snap, "wr_fail", "{}", None, Some(&tx)).await;

        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { tool_name, arguments, .. } if tool_name == "echo" && arguments["x"] == 1)));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, outcome: ToolOutcome::FailedNoEffect, .. } if tool_name == "ro_fail")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, outcome: ToolOutcome::EffectUnknown, .. } if tool_name == "wr_fail")));
    }

    #[test]
    fn external_schema_refs_are_rejected_without_fetching() {
        // An MCP server controls its tools' schemas; compiling one must not reach the network.
        let started = std::time::Instant::now();
        let error = validate_tool_arguments(
            "mcp__remote__lookup",
            &serde_json::json!({"type": "object", "properties": {"q": {"$ref": "http://192.0.2.1:9/x.json"}}}),
            &serde_json::json!({"q": "x"}),
        )
        .unwrap_err();
        assert!(error.contains("invalid input schema"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn list_tool_definitions_filters_by_scope() {
        let registry = Arc::new(ToolRegistry::new());
        let mut write = make_tool("write", serde_json::json!({"type": "object"}), ToolEffectContract::non_idempotent_write(), Arc::new(EchoHandler));
        write.feature = FeatureId::new(WORKSPACE_WRITE).unwrap();
        let _reg = registry.register_scoped(FeatureScopeId::new(7), write).unwrap();
        assert_eq!(list_tool_definitions(registry.clone(), FeatureScopeId::new(7), &crate::features::standard_snapshot()).len(), 1);
        assert!(list_tool_definitions(registry, FeatureScopeId::new(8), &crate::features::standard_snapshot()).is_empty());
    }

    #[test]
    fn format_tool_error_categorizes_and_suggests() {
        for (msg, cat, has_sug) in [
            ("permission denied: write", "permission", true),
            ("No such file or directory", "not_found", true),
            ("schema validation failed", "invalid_args", true),
            ("operation timed out", "timeout", true),
            ("connection refused", "network", true),
            ("something went wrong", "execution", false),
        ] {
            let parsed: serde_json::Value = serde_json::from_str(&format_tool_error("t", msg)).unwrap();
            assert_eq!((&parsed["error"], &parsed["category"], parsed["suggestion"].is_string()), (&serde_json::json!(true), &serde_json::json!(cat), has_sug));
        }
    }
}
