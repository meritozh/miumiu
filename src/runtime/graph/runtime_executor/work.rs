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
                if response.stop_reason != crate::llm::types::StopReason::Stop {
                    return Err(reject(anyhow::anyhow!(
                        "incomplete model node: {}",
                        response.stop_reason
                    )));
                }
                if !response.tool_calls.is_empty() {
                    return Err(reject(anyhow::anyhow!(
                        "restricted agent returned tool calls"
                    )));
                }
                let text = response.content.unwrap_or_default();
                let value = if let Some(schema) = output_schema {
                    let value =
                        serde_json::from_str(&text).map_err(|e| reject(anyhow::Error::new(e)))?;
                    validate_json_schema(schema, &value)?;
                    value
                } else {
                    json!({"text":text})
                };
                bounded_output(value, EffectClass::Pure)
            }
            NodeKind::OpaqueLegacy { adapter, config } if adapter == "work_delegate" => {
                let task = config["task"]
                    .as_str()
                    .ok_or_else(|| reject(anyhow::anyhow!("missing delegate task")))?;
                let config=AgentConfig {
                    execution:Some(self.lease.clone()),feature_scope:self.lease.scope(),feature_snapshot:self.lease.features().clone(),
                    system_prompt:"Complete this single delegated step with only the granted tools. Return your result and exact evidence references to the parent worker.".into(),
                    run_budget:AgentRunBudget{max_model_iterations:std::num::NonZeroUsize::new(8),..Default::default()},..Default::default()
                };
                let agent = Agent::new(self.router.clone(), self.registry.clone(), config);
                let turn = self
                    .context
                    .begin_work_child(&self.lease, task, self.sources.clone())
                    .await
                    .map_err(reject)?;
                let parts = vec![crate::llm::types::ChatContentPart::text(task)];
                let response = agent
                    .prompt_parts_durable(
                        parts.clone(),
                        parts,
                        vec![],
                        self.lease.run().clone(),
                        turn.clone(),
                    )
                    .await;
                if let Err(error) = response {
                    return Err(delegate_failure(&turn, error.to_string()).await);
                }
                let messages = agent.messages().await;
                let output = messages
                    .iter()
                    .rev()
                    .find_map(|m| match m {
                        ChatMessage::Assistant(text) => Some(text.clone()),
                        ChatMessage::AssistantParts(_) => Some(m.text_for_storage()),
                        _ => None,
                    })
                    .unwrap_or_default();
                if output.trim().is_empty() {
                    return Err(delegate_failure(
                        &turn,
                        "delegate finished without an answer".into(),
                    )
                    .await);
                }
                let (completed, _) = turn.projected_turn().await;
                self.context
                    .runtime
                    .cache_conversation_turn(&completed)
                    .map_err(|e| {
                        NodeExecutionFailure::effect_unknown("child_projection", e.to_string())
                    })?;
                let mut result = bounded_output(json!({"text":output}), req.node.effect_class)?;
                result.context_sources = turn.context_sources().await;
                Ok(result)
            }
            _ => Err(reject(anyhow::anyhow!(
                "node has no work-scoped execution adapter"
            ))),
        }
    }
}

async fn delegate_failure(
    turn: &crate::runtime::context::ContextTurn,
    message: String,
) -> NodeExecutionFailure {
    if turn.has_dispatched_tools().await {
        NodeExecutionFailure::effect_unknown("delegate_interrupted", message)
    } else {
        // Model usage is accounted independently. A denied first model call
        // cannot have written to the worktree before the first tool dispatch.
        NodeExecutionFailure::permanent("delegate_before_tools", message)
    }
}
