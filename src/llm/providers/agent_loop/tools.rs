//! Only a consecutive group of explicitly compatible reads overlaps. Tool
//! starts are visible immediately. End receipts and model slots are committed
//! in the order in which the provider requested them.
use super::*;
use crate::tools::registry::ToolSetSnapshot;
use rig_core::message::ToolCall;
use tokio::sync::oneshot;

const MAX_READS: usize = 4;

pub(super) fn call_ids(params: &AgentRunParams, turn: usize, calls: &[ToolCall]) -> Vec<String> {
    let attempt = params.context.as_ref().and_then(|c| c.native_attempt());
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| {
            if let Some(a) = &attempt {
                format!("{}:{turn}:{index}", a.key.attempt_id)
            } else {
                format!(
                    "{}:{turn}:{}",
                    params
                        .run_context
                        .as_ref()
                        .map_or("agent", |r| r.run_id.as_str()),
                    call.id
                )
            }
        })
        .collect()
}

pub(super) async fn run(
    params: &AgentRunParams,
    snapshot: &ToolSetSnapshot,
    hook: &AbortHook,
    budget: Option<&WindowBudget>,
    calls: &[ToolCall],
    ids: &[String],
) -> Result<Vec<UserContent>> {
    let mut results = Vec::with_capacity(calls.len());
    let mut first = 0;
    while first < calls.len() {
        let concurrent = |call: &ToolCall| {
            snapshot
                .get(&call.function.name)
                .is_some_and(|t| t.effect.can_overlap_read())
        };
        let count = if concurrent(&calls[first]) {
            calls[first..]
                .iter()
                .take(MAX_READS)
                .take_while(|c| concurrent(c))
                .count()
        } else {
            1
        };
        let mut pending = Vec::with_capacity(count);
        let mut prior = None;
        for index in first..first + count {
            let (done, next) = oneshot::channel();
            let wait = prior.take();
            let call = &calls[index];
            let id = &ids[index];
            let cap = budget.map(|b| b.tool_bytes(calls.len()));
            pending.push(async move {
                // Dropping the sender on any exit opens the next receipt slot.
                // join_all drains every handler even if another handler fails.
                let _done = done;
                run_one(params, snapshot, hook, cap, call, id, wait).await
            });
            prior = Some(next);
        }
        for result in futures::future::join_all(pending).await {
            results.push(result?);
        }
        first += count;
    }
    Ok(results)
}

async fn run_one(
    params: &AgentRunParams,
    snapshot: &ToolSetSnapshot,
    hook: &AbortHook,
    cap: Option<usize>,
    call: &ToolCall,
    id: &str,
    wait: Option<oneshot::Receiver<()>>,
) -> Result<UserContent> {
    let name = &call.function.name;
    let args = serde_json::to_string(&call.function.arguments)?;
    let tool = snapshot.get(name);
    let reported = params.control.execution.as_ref().and_then(|e| e.stopped())
        == Some(crate::runtime::execution::ExecutionStop::Reported);
    let denial = if reported {
        Some((
            "execution_reported",
            "the execution has already submitted its report",
        ))
    } else if params.control.external_stop(hook.aborted()).is_some() {
        Some(("cancelled", "the attempt stopped before tool dispatch"))
    } else if tool.is_none() {
        Some((
            "tool_unavailable",
            "the requested tool is absent from this step's schema",
        ))
    } else if hook.is_repetitive_call(name, &args) {
        params.control.stop(ControlledStop::Stalled);
        Some((
            "repetition_limit",
            "repetitive calls exceeded the attempt limit",
        ))
    } else {
        None
    };
    let mut output = if let Some((code, reason)) = denial {
        let receipt=serde_json::json!({"error":true,"tool":name,"code":code,"message":reason,"outcome":"rejected_before_dispatch"}).to_string();
        emit(
            params,
            AgentEvent::ToolStart {
                tool_name: name.clone(),
                tool_call_id: id.into(),
                arguments: call.function.arguments.clone(),
                effect_contract: tool.as_ref().map(|t| t.effect).unwrap_or_default(),
                memory_exposure: crate::tools::types::MemoryExposureContract::none(),
            },
        )
        .await?;
        if let Some(wait) = wait {
            let _ = wait.await;
        }
        emit(
            params,
            AgentEvent::ToolEnd {
                tool_name: name.clone(),
                tool_call_id: id.into(),
                result: receipt.clone(),
                success: false,
                outcome: crate::tools::types::ToolOutcome::RejectedBeforeDispatch,
                error: Some(reason.into()),
            },
        )
        .await?;
        receipt
    } else {
        let mut shim = MiumiuTool::new(snapshot.clone(), &tool.expect("matched available tool"))
            .with_call_id(id.into())
            .with_abort(params.aborted.clone())
            .with_events(params.events.clone())
            .with_result_gate(wait);
        if let Some(run) = &params.run_context {
            shim = shim.with_run_context(run.clone());
        }
        if let Some(context) = &params.context {
            shim = shim.with_context(context.clone());
        }
        params.replay_guard.store(true, Ordering::SeqCst);
        shim.call(args).await?
    };
    if let Some(cap) = cap {
        output = crate::runtime::context::bounded_tool_output(&output, cap);
    }
    Ok(UserContent::ToolResult(ToolResult {
        id: call.id.clone(),
        call_id: call.call_id.clone(),
        content: ToolResultContent::from_tool_output(output),
    }))
}
