//! Executes graph leaves with the tool instances and live lease captured by
//! the owning worker. No global registry fallback or implicit memory recall.
//! Each tool leaf passes the gate of the round's attempt first; a delegated
//! step runs only tools that gate lets through unasked.
use super::*;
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
                    None,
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
