//! Executes graph leaves with the tool instances and live lease captured by
//! the owning worker. No global registry fallback or implicit memory recall.
use super::*;
use crate::runtime::execution::{ExecutionHandle, ModelCallKind};
use crate::runtime::graph::{binding::stable_hash, model::GraphNode};

pub(crate) struct WorkNodeExecutor {
    pub context: Arc<crate::runtime::context::ContextCoordinator>,
    pub sources: Vec<mmdb::context::RecordPin>,
    pub registry: Arc<ToolRegistry>,
    pub router: Arc<LlmRouter>,
    pub tools: ToolSetSnapshot,
    pub lease: ExecutionHandle,
}

#[async_trait]
impl GraphNodeExecutor for WorkNodeExecutor {
    async fn current_tool_contracts(&self) -> anyhow::Result<Option<Vec<ToolContract>>> {
        self.lease.validate_run(self.lease.run())?;
        Ok(Some(tool_set_contracts(&self.tools)?))
    }
    fn effect_identity(&self, node: &GraphNode, input: &Value) -> anyhow::Result<String> {
        match &node.kind {
            NodeKind::Tool { tool_name, .. } => {
                let tool = self
                    .tools
                    .get(tool_name)
                    .ok_or_else(|| anyhow::anyhow!("tool outside work graph grant"))?;
                stable_hash(&json!({"tool":tool_name,"input":tool.handler.effect_input(input)?}))
            }
            _ => stable_hash(&json!({"kind":node.kind,"input":input})),
        }
    }
    async fn execute(
        &self,
        req: NodeExecutionRequest,
    ) -> Result<NodeExecutionOutput, NodeExecutionFailure> {
        let reject =
            |e: anyhow::Error| NodeExecutionFailure::permanent("work_admission", e.to_string());
        self.lease.validate_run(self.lease.run()).map_err(reject)?;
        if req.run_id != self.lease.run().run_id {
            return Err(reject(anyhow::anyhow!(
                "graph lease belongs to another run"
            )));
        }
        match &req.node.kind {
            NodeKind::Tool {
                tool_name,
                tool_schema_hash,
            } => {
                let result = RuntimeGraphExecutor::execute_tool(
                    self.lease.scope(),
                    self.lease.features(),
                    &req,
                    &self.tools,
                    tool_name,
                    tool_schema_hash.as_deref(),
                )
                .await?;
                let tool = self
                    .tools
                    .get(tool_name)
                    .ok_or_else(|| reject(anyhow::anyhow!("missing work tool")))?;
                validate_tool_output_schema(
                    tool_name,
                    &tool.output_schema,
                    &result.output,
                    req.node.effect_class,
                )?;
                let mut out = bounded_output(result.output, req.node.effect_class)?;
                out.context_sources = result.context_sources;
                Ok(out)
            }
            NodeKind::RestrictedAgent {
                prompt,
                allowed_tools,
                output_schema,
            } if allowed_tools.is_empty() => {
                let request=ChatRequest {
                    messages: vec![ChatMessage::User(format!("{prompt}\nInput: {}",req.input))],
                    task_type: TaskType::General,
                    system_prompt: Some(format!("Answer this bounded node. Output must conform to the following JSON schema when supplied: {}",json!(output_schema))),
                    max_tokens:Some(2048),temperature:Some(0.0),tools:Vec::new(),reasoning_effort:None,
                };
                let response = self
                    .router
                    .work_chat(
                        &self.lease,
                        ModelCallKind::GraphNode,
                        format!("{}:model", req.execution_id),
                        request,
                    )
                    .await
                    .map_err(reject)?;
                let value = finish_restricted_agent_response(response, output_schema.as_ref(), true)?;
                bounded_output(value, EffectClass::Pure)
            }
            NodeKind::OpaqueLegacy { adapter, config } if adapter == "work_delegate" => {
                let task = config["task"]
                    .as_str()
                    .ok_or_else(|| reject(anyhow::anyhow!("missing delegate task")))?;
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
                    DurableTurnError::ContextWrite(e)
                    | DurableTurnError::ContextRead(e)
                    | DurableTurnError::ContextBudget(e) => reject(e),
                    DurableTurnError::Projection(e) => {
                        NodeExecutionFailure::effect_unknown("child_projection", e.to_string())
                    }
                    DurableTurnError::Prompt {
                        error,
                        dispatched_tools,
                    }
                    | DurableTurnError::EmptyAnswer {
                        error,
                        dispatched_tools,
                    } => delegate_failure(dispatched_tools, error.to_string()),
                })?;
                let mut result = bounded_output(
                    json!({ "text": turn.text.unwrap_or_default() }),
                    req.node.effect_class,
                )?;
                result.context_sources = turn.context_sources;
                Ok(result)
            }
            _ => Err(reject(anyhow::anyhow!(
                "node has no work-scoped execution adapter"
            ))),
        }
    }
}

fn delegate_failure(dispatched_tools: bool, message: String) -> NodeExecutionFailure {
    if dispatched_tools {
        NodeExecutionFailure::effect_unknown("delegate_interrupted", message)
    } else {
        // Model usage is accounted independently. A denied first model call
        // cannot have written to the worktree before the first tool dispatch.
        NodeExecutionFailure::permanent("delegate_before_tools", message)
    }
}
