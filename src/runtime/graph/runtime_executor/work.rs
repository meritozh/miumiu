//! Executes graph leaves with the tool instances and live lease captured by
//! the owning worker. No global registry fallback or implicit memory recall.
//! Each tool leaf passes the gate of the round's attempt first; a delegated
//! step runs only tools that gate lets through unasked.
use super::*;
use crate::agent::core::Agent;
use crate::agent::types::AgentConfig;
use crate::runtime::conversation::ConversationStatus;
use crate::harness::{
    native::{DispatchAttempt, NativeAttempt},
    permission::{builtin_gate, Gate},
};
use crate::runtime::execution::{ExecutionHandle, ModelCallKind};
use crate::runtime::graph::{binding::stable_hash, model::GraphNode};

pub(crate) struct WorkNodeExecutor {
    pub context: Arc<crate::runtime::context::ContextCoordinator>,
    pub sources: Vec<mmdb::context::RecordPin>,
    pub registry: Arc<ToolRegistry>,
    pub router: Arc<LlmRouter>,
    pub tools: ToolSetSnapshot,
    pub lease: ExecutionHandle,
    /// The attempt of the round whose tool call drives the graph: a leaf's
    /// approval, intent and receipt go on it.
    pub attempt: DispatchAttempt,
}

#[async_trait]
impl GraphNodeExecutor for WorkNodeExecutor {
    async fn current_tool_contracts(&self) -> anyhow::Result<Vec<ToolContract>> {
        self.lease.validate_run(self.lease.run())?;
        tool_set_contracts(&self.tools)
    }

    fn effect_identity(&self, node: &GraphNode, input: &Value) -> anyhow::Result<String> {
        match &node.kind {
            NodeKind::Tool { tool_name, .. } => {
                let tool = self
                    .tools
                    .get(tool_name)
                    .ok_or_else(|| anyhow::anyhow!("tool outside work graph grant"))?;
                stable_hash(&json!({"tool": tool_name, "input": tool.handler.effect_input(input)?}))
            }
            _ => stable_hash(&json!({"kind": node.kind, "input": input})),
        }
    }

    async fn execute(
        &self,
        req: NodeExecutionRequest,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let reject = |e: anyhow::Error| NodeExecutionFailure::permanent("work_admission", e.to_string());
        self.lease.validate_run(self.lease.run()).map_err(reject)?;
        if req.run_id != self.lease.run().run_id {
            return Err(reject(anyhow::anyhow!("graph lease belongs to another run")));
        }
        match &req.node.kind {
            NodeKind::Tool { tool_name, tool_schema_hash } => {
                let leaf = ToolLeaf::check(
                    self.lease.scope(),
                    self.lease.features(),
                    &req,
                    &self.tools,
                    tool_name,
                    tool_schema_hash.as_deref(),
                )?;
                let admitted = AdmittedLeaf::admit(&self.attempt, &req, &leaf.tool)
                    .await
                    .map_err(|e| NodeExecutionFailure::permanent("leaf_gate", e.to_string()))?;
                let result = leaf.run(&req.input, admitted.handler()).await;
                admitted
                    .finish(result.outcome)
                    .map_err(|e| NodeExecutionFailure::effect_unknown("leaf_receipt", e.to_string()))?;
                let output = leaf_output(result)?;
                finalize_tool_output(&self.tools, tool_name, output, req.node.effect_class)
            }
            NodeKind::RestrictedAgent { prompt, allowed_tools, output_schema }
                if allowed_tools.is_empty() =>
            {
                let request = ChatRequest {
                    messages: vec![ChatMessage::User(format!("{prompt}\nInput: {}", req.input))],
                    task_type: TaskType::General,
                    system_prompt: Some(format!(
                        "Answer this bounded node. Output must conform to the following JSON schema when supplied: {}",
                        json!(output_schema)
                    )),
                    max_tokens: Some(2048),
                    temperature: Some(0.0),
                    tools: Vec::new(),
                    reasoning_effort: None,
                };
                let response = self
                    .router
                    .work_chat(&self.lease, ModelCallKind::GraphNode, format!("{}:model", req.execution_id), request)
                    .await
                    .map_err(reject)?;
                let value = finish_restricted_agent_response(response, output_schema.as_ref(), true)?;
                bounded_output(value, EffectClass::Pure)
            }
            NodeKind::Agent { prompt: task, .. } => {
                // The delegated step runs its lease's tools, which the round
                // may not see, in a turn of its own, past no gate and with
                // nobody to ask, so it may hold only tools the round's mode
                // runs unasked.
                let at = &self.attempt.attempt;
                if let Some(tool) = self
                    .registry
                    .execution_snapshot(&self.lease)
                    .list_tools()
                    .into_iter()
                    .find(|t| builtin_gate(&t.effect, &at.grant.mode, at.consent) != Gate::Allow)
                {
                    return Err(reject(anyhow::anyhow!(
                        "a delegated step cannot ask its owner, and this round asks before {}; run it as a work_graph step",
                        tool.name
                    )));
                }
                let config = AgentConfig {
                    execution: Some(self.lease.clone()),
                    feature_scope: self.lease.scope(),
                    feature_snapshot: self.lease.features().clone(),
                    system_prompt: "Complete this single delegated step with only the granted tools. Return your result and exact evidence references to the parent worker.".into(),
                    run_budget: AgentRunBudget {
                        max_model_iterations: std::num::NonZeroUsize::new(8),
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let turn = run_durable_subagent_turn(
                    self.router.clone(),
                    self.registry.clone(),
                    config,
                    task,
                    DurableTurnMode::WorkChild {
                        context: &self.context,
                        lease: &self.lease,
                        sources: self.sources.clone(),
                    },
                    true,
                )
                .await
                .map_err(|error| match error {
                    DurableTurnError::Preflight(e) => reject(e),
                    DurableTurnError::PostDispatch { error, projection: true, .. } => {
                        NodeExecutionFailure::effect_unknown("child_projection", error.to_string())
                    }
                    DurableTurnError::PostDispatch { error, dispatched_tools: true, .. } => {
                        NodeExecutionFailure::effect_unknown("delegate_interrupted", error.to_string())
                    }
                    DurableTurnError::PostDispatch { error, .. } => {
                        NodeExecutionFailure::permanent("delegate_before_tools", error.to_string())
                    }
                })?;
                let mut result = bounded_output(json!({ "text": turn.text.unwrap_or_default() }), req.node.effect_class)?;
                result.context_sources = turn.context_sources;
                Ok(result)
            }
            _ => Err(reject(anyhow::anyhow!("node has no work-scoped execution adapter"))),
        }
    }
}

/// A tool leaf the round's attempt admitted. Its receipt goes on the attempt
/// when it ends, and one dropped before that (its node timed out, or its
/// graph was cancelled) is recorded with an unknown effect, as the engine
/// records its node. An unknown leaf effect is its graph's to reconcile: the
/// graph suspends on it and Work asks the owner, so the attempt goes on.
struct AdmittedLeaf {
    handler: Option<Arc<dyn ToolHandler>>,
    open: Option<(NativeAttempt, String)>,
}

impl AdmittedLeaf {
    /// Puts the leaf of `req` through the gate of `at`, as a call of its
    /// turn: a read once what the turn read still stands, an effect once the
    /// gate allows it or the owner accepts it, with its intent on the
    /// attempt. Fails with no effect when the gate refuses it, the owner
    /// declines it, or the attempt stopped.
    async fn admit(at: &DispatchAttempt, req: &NodeExecutionRequest, tool: &Tool) -> anyhow::Result<Self> {
        if matches!(tool.effect.effect_class, EffectClass::Pure | EffectClass::ReadOnly) {
            at.attempt.before_read(&at.turn).await?;
            return Ok(Self { handler: None, open: None });
        }
        let id = format!("leaf/{}", req.execution_id);
        let handler = at.attempt.before_effect(&at.turn, &id, tool, &req.input).await?;
        Ok(Self { handler, open: Some((at.attempt.clone(), id)) })
    }

    /// The handler pinned to the target the owner approved, if they did.
    fn handler(&self) -> Option<&Arc<dyn ToolHandler>> {
        self.handler.as_ref()
    }

    /// Records how the leaf's effect ended on the attempt.
    fn finish(mut self, outcome: ToolOutcome) -> anyhow::Result<()> {
        match self.open.take() {
            Some((attempt, id)) => attempt.record_receipt(&id, outcome, None),
            None => Ok(()),
        }
    }
}

impl Drop for AdmittedLeaf {
    fn drop(&mut self) {
        if let Some((attempt, id)) = self.open.take() {
            if let Err(error) = attempt.record_receipt(&id, ToolOutcome::EffectUnknown, None) {
                // The intent stays open: the attempt then ends awaiting reconciliation.
                tracing::warn!(action = %id, %error, "a dropped graph leaf left its intent open");
            }
        }
    }
}

pub(crate) enum DurableTurnMode<'a> {
    WorkChild {
        context: &'a Arc<ContextCoordinator>,
        lease: &'a ExecutionHandle,
        sources: Vec<RecordPin>,
    },
}

pub(crate) struct DurableTurnOutput {
    pub text: Option<String>,
    pub context_sources: Vec<RecordPin>,
}

pub(crate) enum DurableTurnError {
    Preflight(anyhow::Error),
    PostDispatch {
        error: anyhow::Error,
        dispatched_tools: bool,
        projection: bool,
    },
}

impl From<DurableTurnError> for anyhow::Error {
    fn from(value: DurableTurnError) -> Self {
        match value {
            DurableTurnError::Preflight(e) | DurableTurnError::PostDispatch { error: e, .. } => e,
        }
    }
}

pub(crate) async fn run_durable_subagent_turn(
    router: Arc<LlmRouter>,
    registry: Arc<ToolRegistry>,
    config: AgentConfig,
    prompt: &str,
    mode: DurableTurnMode<'_>,
    require_nonempty: bool,
) -> Result<DurableTurnOutput, DurableTurnError> {
    let agent = Agent::new(router, registry, config);
    let mut rx = agent.subscribe();
    let mut delta_text = String::new();

    let durable_setup = match mode {
        DurableTurnMode::WorkChild { context, lease, sources } => {
            let parts = vec![ChatContentPart::text(prompt)];
            let turn = match context.begin_work_child(lease, prompt, sources).await {
                Ok(turn) => turn,
                Err(error) => {
                    close_failed_turn(context, lease.run(), &error).await;
                    return Err(DurableTurnError::Preflight(error));
                }
            };
            (context, turn, lease.run().clone(), parts, Vec::new())
        }
    };

    let context_sources;
    {
        let (context, turn, run, parts, prefixes) = durable_setup;
        if let Err(error) = agent
            .prompt_turn(crate::agent::core::TurnInput {
                canonical_parts: parts,
                ephemeral_prefixes: prefixes,
                run_context: Some(run.clone()),
                context: Some(turn.clone()),
                ..Default::default()
            })
            .await
        {
            close_failed_turn(context, &run, &error).await;
            return Err(DurableTurnError::PostDispatch {
                error,
                dispatched_tools: turn.has_dispatched_tools().await,
                projection: false,
            });
        }
        context_sources = turn.context_sources().await;
        let (completed, terminal) = turn.projected_turn().await;
        let usage = match terminal {
            Some(crate::runtime::conversation::ConversationEvent::TurnCompleted { usage, .. }) => usage,
            _ => None,
        };
        let recorded = async {
            let outcome = crate::runtime::context::turn_outcome(
                ConversationStatus::Completed,
                None,
                usage.as_ref(),
                completed.elapsed_ms,
            )?;
            context.close_turn(&run, outcome, None).await
        }
        .await;
        recorded.map_err(|error| DurableTurnError::PostDispatch {
            error,
            dispatched_tools: false,
            projection: true,
        })?;
    }

    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::TextDelta { delta } => delta_text.push_str(&delta),
            AgentEvent::Done { .. } | AgentEvent::Error { .. } => break,
            _ => {}
        }
    }
    let message_text = agent
        .messages()
        .await
        .into_iter()
        .rev()
        .find(|m| m.role() == "assistant")
        .map(|m| m.text_for_storage())
        .or_else(|| (!delta_text.is_empty()).then_some(delta_text));
    if require_nonempty && message_text.as_deref().is_none_or(|t| t.trim().is_empty()) {
        return Err(DurableTurnError::PostDispatch {
            error: anyhow::anyhow!("delegate finished without an answer"),
            dispatched_tools: false,
            projection: false,
        });
    }
    Ok(DurableTurnOutput {
        text: message_text,
        context_sources,
    })
}

/// Ends a child run's turn after its agent loop stopped with `error`. Reporting
/// that error matters more than this write; if the write fails as well, startup
/// recovery closes the turn as interrupted.
async fn close_failed_turn(context: &ContextCoordinator, run: &RunContext, error: &anyhow::Error) {
    let closed = async {
        let outcome = crate::runtime::context::turn_outcome(
            ConversationStatus::Failed,
            Some(&error.to_string()),
            None,
            None,
        )?;
        context.close_turn(run, outcome, None).await
    }
    .await;
    if let Err(close) = closed {
        tracing::warn!(run_id = %run.run_id, error = %close, "child turn stays open until startup recovery");
    }
}
