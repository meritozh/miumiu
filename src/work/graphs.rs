//! Work is the sole issuer of child execution leases. Serialized graph
//! provenance names the creator; only a live root invocation can drive it.
use super::{contracts::*, runtime::WorkRuntime};
use crate::{
    llm::router::LlmRouter,
    runtime::{
        execution::{ExecutionHandle, ExecutionInput, ExecutionOperation, ExecutionTool},
        graph::{
            model::*,
            runtime_executor::{tool_set_contracts, WorkNodeExecutor},
            GraphEngine, GraphRunRequest, GraphStore, LlmGraphPlanner, ToolContract,
        },
    },
    tools::{registry::ToolRegistry, types::*},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};

pub(super) struct GraphServices {
    pub(super) tasks: tokio_util::task::TaskTracker,
    context: Arc<crate::runtime::context::ContextCoordinator>,
    serial: std::sync::Mutex<
        std::collections::HashMap<miumiu_core::WorkId, std::sync::Weak<tokio::sync::Mutex<()>>>,
    >,
    registry: Arc<ToolRegistry>,
    router: Arc<LlmRouter>,
}
impl WorkRuntime {
    pub(crate) fn install_graph_services(
        &self,
        context: Arc<crate::runtime::context::ContextCoordinator>,
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
    ) {
        let tasks = tokio_util::task::TaskTracker::new();
        // close only affects the wait predicate. The work driver stops admission
        // before draining, so a future round cannot race its quiescence check.
        tasks.close();
        assert!(
            self.graph_services
                .set(GraphServices {
                    tasks,
                    context,
                    registry,
                    router,
                    serial: Default::default()
                })
                .is_ok(),
            "duplicate graph services"
        );
    }
}

pub(super) fn tools(
    runtime: &Arc<WorkRuntime>,
    input: &ExecutionInput,
    mandate: &Mandate,
    grants: &[ExecutionTool],
) -> Vec<ExecutionTool> {
    let allowed = grants
        .iter()
        .filter(|g| g.role().delegatable())
        .collect::<Vec<_>>();
    let names = allowed
        .iter()
        .map(|g| g.tool.name.as_str())
        .collect::<Vec<_>>();
    let list = json!({"type":"array","items": {"type":"string","enum":names},"maxItems":16});
    let resume = json!({"type":"object","properties":{"resume_child":{"type":"string"}},"required":["resume_child"],"additionalProperties":false});
    let mut steps = allowed
        .iter()
        .map(|g| {
            json!({"type":"object","properties":{
        "tool":{"type":"string","enum":[g.tool.name]},"arguments":g.tool.input_schema
    },"required":["tool","arguments"],"additionalProperties":false})
        })
        .collect::<Vec<_>>();
    steps.push(json!({"type":"object","properties":{"approval":{"type":"string"}},"required":["approval"],"additionalProperties":false}));
    let mut result = Vec::new();
    for &mode in &mandate.orchestration {
        if !crate::work::contracts::orchestration_compiled(mode)
            || runtime.graph_services.get().is_none()
            || !runtime
                .host_features
                .as_ref()
                .is_some_and(|host| host.contains_feature_id(mode.feature()))
        {
            continue;
        }
        let (name, desc, variants, op) = match mode {
            WorkOrchestration::Delegate => (
                "delegate",
                "Delegate one task in this work's environment. List only necessary tools. Use resume_child only for a previously created execution.",
                vec![json!({
                    "type":"object", "properties":{"task":{"type":"string"},"tools":list},
                    "required":["task","tools"],"additionalProperties":false
                }), resume.clone()],
                ExecutionOperation::Delegate,
            ),
            WorkOrchestration::Graph => (
                "work_graph",
                "Run ordered steps in this work's environment, or give the planner a goal and allowed tools. An approval step gates the next action. Resume an existing graph using its child ID.",
                vec![
                    json!({"type":"object","properties":{"tools":list,"steps":{"type":"array","items":{"anyOf":steps},"maxItems":32}},"required":["tools","steps"],"additionalProperties":false}),
                    json!({"type":"object","properties":{"tools":list,"goal":{"type":"string"}},"required":["tools","goal"],"additionalProperties":false}),
                    resume.clone()
                ],
                ExecutionOperation::Graph,
            ),
        };
        let schema = json!({"type":"object","properties":{"request":{"anyOf":variants}},"required":["request"],"additionalProperties":false});
        let handler = Arc::new(ChildTool {
            runtime: runtime.clone(),
            input: input.clone(),
            mode,
        });
        result.push(ExecutionTool::work(
            super::tools::tool(
                name,
                desc,
                mode.feature(),
                schema,
                ToolEffectContract::non_idempotent_write(),
                handler,
            ),
            op,
        ));
    }
    result
}
#[derive(Clone)]
struct ChildTool {
    runtime: Arc<WorkRuntime>,
    input: ExecutionInput,
    mode: WorkOrchestration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChildRequest {
    #[serde(default)]
    tools: BTreeSet<String>,
    resume_child: Option<String>,
    task: Option<String>,
    goal: Option<String>,
    steps: Option<Vec<Step>>,
}
#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Step {
    Tool {
        tool: String,
        arguments: serde_json::Map<String, Value>,
    },
    Approval {
        approval: String,
    },
}

impl ChildRequest {
    fn parse(raw: &Value) -> anyhow::Result<Self> {
        anyhow::ensure!(
            serde_json::to_vec(raw)?.len() <= 64 * 1024,
            "child request too large"
        );
        let req: Self = serde_json::from_value(
            raw.get("request")
                .ok_or_else(|| anyhow::anyhow!("missing child request"))?
                .clone(),
        )?;
        // Every entry names a previously assembled work-owned instance. The
        // child cannot request reporting tools, intake, shell proxies or nesting.
        anyhow::ensure!(req.tools.len() <= 16, "invalid child tool request");
        if req.resume_child.is_some() {
            anyhow::ensure!(
                req.task.is_none()
                    && req.steps.is_none()
                    && req.goal.is_none()
                    && req.tools.is_empty(),
                "resume uses the recorded plan and tools"
            );
        }
        Ok(req)
    }
}

impl ChildTool {
    async fn start(&self, raw: &Value, ctx: &ToolInvocationContext) -> anyhow::Result<Value> {
        let root = ctx
            .execution
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("child requires work lease"))?;
        root.validate_run(&self.input.run)?;
        let invocation = ctx
            .invocation_id
            .as_deref()
            .filter(|id| !id.is_empty() && id.len() <= 512)
            .ok_or_else(|| anyhow::anyhow!("missing stable parent invocation"))?;
        let req = ChildRequest::parse(raw).map_err(NoToolEffect::new)?;
        let services = self
            .runtime
            .graph_services
            .get()
            .ok_or_else(|| anyhow::anyhow!("work graph services missing"))?;
        let serial = {
            let mut guards = services.serial.lock().unwrap_or_else(|e| e.into_inner());
            guards.retain(|_, gate| gate.strong_count() != 0);
            let weak = guards
                .entry(self.input.run.work.expect("work input").work_id)
                .or_default();
            weak.upgrade().unwrap_or_else(|| {
                let gate = Arc::new(tokio::sync::Mutex::new(()));
                *weak = Arc::downgrade(&gate);
                gate
            })
        };
        let _serial = serial.lock().await;
        root.validate_run(root.run())?;
        let binding = self.input.run.work.expect("work input");
        if let Some(resume) = &req.resume_child {
            return self.resume(resume, root, ctx, invocation).await;
        }
        let id = format!(
            "wg-{}",
            super::engine::digest(&(&self.input.run.run_id, invocation))?
        );
        let child = root.child(&id, &req.tools).map_err(NoToolEffect::new)?;
        let owner = WorkGraphOwner {
            tool_roles: Some(
                req.tools
                    .iter()
                    .map(|n| (n.clone(), child.role(n).expect("child grant")))
                    .collect(),
            ),
            binding,
            root_run_id: self.input.run.run_id.clone(),
            invocation_id: invocation.into(),
            tools: req.tools.clone(),
            mode: self.mode,
            spec_revision: self.input.spec_revision,
            control_revision: self.input.control_revision,
            environment_id: self.input.environment_id.clone(),
            request_digest: super::engine::digest(&(self.mode, raw))?,
        };
        let snapshot = ctx
            .tool_snapshot()
            .ok_or_else(|| anyhow::anyhow!("missing parent tool instances"))?
            .for_child(child.clone())?;
        let contracts = tool_set_contracts(&snapshot)?;
        let planner = Arc::new(LlmGraphPlanner::for_work(
            services.router.clone(),
            child.clone(),
        ));
        let engine = self.engine(&owner, child, snapshot, planner);
        if let Some(found) = engine.store().get_run(&id)? {
            anyhow::ensure!(
                found.value.work_owner.as_ref().is_some_and(|saved| {
                    let mut expected = owner.clone();
                    if saved.tool_roles.is_none() {
                        expected.tool_roles = None;
                    }
                    saved == &expected
                }),
                "conflicting parent invocation"
            );
            // A replay observes the original execution; it cannot obtain a second driver.
            return Ok(child_result(&found.value));
        }
        let create_explicit = |graph| {
            let mut request = GraphRunRequest::new(&self.input.run.thread_id, graph, json!({}));
            request.run_id = Some(id.clone());
            engine.create_run(request)
        };
        let created = match (self.mode, req.task, req.steps, req.goal) {
            (WorkOrchestration::Delegate, Some(task), None, None) if !task.trim().is_empty() => {
                create_explicit(linear_graph(vec![(
                    NodeKind::OpaqueLegacy {
                        adapter: "work_delegate".into(),
                        config: json!({"task":task}),
                    },
                    EffectClass::NonIdempotentWrite,
                    vec![],
                )]))
                .await?
            }
            (WorkOrchestration::Graph, None, Some(steps), None) => {
                create_explicit(explicit_graph(steps, &contracts).map_err(NoToolEffect::new)?)
                    .await?
            }
            (WorkOrchestration::Graph, None, None, Some(goal)) if !goal.trim().is_empty() => {
                engine
                    .create_planned_work(goal, self.input.guard_sources())
                    .await?
            }
            _ => {
                return Err(NoToolEffect::new(anyhow::anyhow!(
                    "invalid child request for the selected orchestration mode"
                ))
                .into())
            }
        };
        // Stay inside the work driver's owned task. Dropping the root must
        // never detach a second graph driver.
        let run = engine.drive_work(&created.run_id).await?;
        self.result(&run, invocation)
    }
    fn result(&self, run: &GraphRun, invocation: &str) -> anyhow::Result<Value> {
        if let Some(decision) = pending_decision(run) {
            return self
                .runtime
                .request_child_decision(&self.input, invocation, run, decision);
        }
        Ok(child_result(run))
    }
    async fn resume(
        &self,
        id: &str,
        root: &ExecutionHandle,
        ctx: &ToolInvocationContext,
        invocation: &str,
    ) -> anyhow::Result<Value> {
        let binding = self.input.run.work.expect("work input");
        let store = GraphStore::new(self.runtime.runtime.clone());
        let run = store
            .get_run(id)?
            .ok_or_else(|| anyhow::anyhow!("unknown child"))?
            .value;
        let owner = run
            .work_owner
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("standalone graph"))?;
        anyhow::ensure!(
            owner.binding.work_id == binding.work_id
                && owner.binding.cycle_no == binding.cycle_no
                && owner.spec_revision == self.input.spec_revision
                && owner.environment_id == self.input.environment_id
                && owner.mode == self.mode,
            "child no longer matches active work, specification or environment"
        );
        if self.input.resume_child.is_some() {
            anyhow::ensure!(
                self.input.resume_child.as_deref() == Some(id)
                    && self.input.predecessor_run.as_deref() == Some(owner.root_run_id.as_str())
                    && owner.control_revision == self.input.control_revision,
                "recovered child checkpoint changed"
            );
        }
        let child = root.child(id, &owner.tools)?;
        anyhow::ensure!(
            owner.tools.iter().all(|name| {
                let saved = match &owner.tool_roles {
                    Some(roles) => roles.get(name).copied(),
                    None => Some(WorkToolRole::legacy(name)),
                };
                saved == child.role(name)
            }),
            "child tool operation changed since creation"
        );
        let snap = ctx
            .tool_snapshot()
            .ok_or_else(|| anyhow::anyhow!("missing parent snapshot"))?
            .for_child(child.clone())?;
        let planner = Arc::new(LlmGraphPlanner::for_work(
            self.runtime.graph_services.get().unwrap().router.clone(),
            child.clone(),
        ));
        let engine = self.engine(owner, child, snap, planner);
        if let Some(decision) = pending_decision(&run) {
            let state = self.runtime.store.work(binding.work_id)?;
            let key =
                super::store::numbered(binding.work_id, "attention", state.attention_sequence);
            let answered = self
                .runtime
                .store
                .get::<super::Attention>(&key)?
                .and_then(|row| {
                    let a = row.value;
                    match (a.status, a.child_answer) {
                        (super::AttentionStatus::Answered { source, .. }, Some(answer))
                            if a.child.as_ref() == Some(&decision)
                                && a.spec_revision == self.input.spec_revision =>
                        {
                            Some((answer, source))
                        }
                        _ => None,
                    }
                });
            let Some((answer, source)) = answered else {
                return self.result(&run, invocation);
            };
            if decision.reason == GraphSuspensionReason::Approval {
                engine
                    .resolve_approval(
                        id,
                        answer,
                        json!({"userSource":source,"executionId":decision.execution_id}),
                    )
                    .await?;
            } else {
                anyhow::bail!("effect reconciliation must be committed by the work command");
            }
        }
        let run = engine.drive_work(id).await?;
        self.result(&run, invocation)
    }
    fn engine(
        &self,
        owner: &WorkGraphOwner,
        child: ExecutionHandle,
        tools: crate::tools::registry::ToolSetSnapshot,
        planner: Arc<LlmGraphPlanner>,
    ) -> GraphEngine {
        let services = self
            .runtime
            .graph_services
            .get()
            .expect("work graph services");
        GraphEngine::new(
            GraphStore::new(self.runtime.runtime.clone()),
            Arc::new(WorkNodeExecutor {
                context: services.context.clone(),
                sources: self.input.guard_sources(),
                registry: services.registry.clone(),
                router: services.router.clone(),
                tools,
                lease: child.clone(),
            }),
        )
        .with_feature_snapshot(child.features().clone())
        .with_work(owner.clone(), child)
        .with_planner(planner)
    }
}
#[async_trait::async_trait]
impl ToolHandler for ChildTool {
    async fn execute(&self, input: &Value, ctx: &ToolInvocationContext) -> anyhow::Result<Value> {
        let services = self
            .runtime
            .graph_services
            .get()
            .ok_or_else(|| anyhow::anyhow!("missing graph services"))?;
        let (owner, input, ctx) = (self.clone(), input.clone(), ctx.clone());
        // Poll the child independently: recursively polling two provider loops
        // can exhaust the runtime worker stack. Dropping the parent aborts the
        // child task; WorkRuntime::quiesce waits for its destruction and I/O.
        let job = services
            .tasks
            .spawn(crate::runtime::blocking::inherit_round(async move {
                owner.start(&input, &ctx).await
            }));
        tokio_util::task::AbortOnDropHandle::new(job).await?
    }
}
pub(super) fn pending_decision(run: &GraphRun) -> Option<ChildDecision> {
    let s = run.suspension.as_ref()?;
    if !matches!(
        s.reason,
        GraphSuspensionReason::Approval | GraphSuspensionReason::EffectUnknown
    ) {
        return None;
    }
    Some(ChildDecision {
        run_id: run.run_id.clone(),
        plan_revision: run.active_plan_revision,
        execution_id: s.execution_id.clone()?,
        reason: s.reason,
    })
}

impl WorkRuntime {
    fn request_child_decision(
        &self,
        input: &ExecutionInput,
        invocation: &str,
        run: &GraphRun,
        child: ChildDecision,
    ) -> anyhow::Result<Value> {
        let binding = input.run.work.expect("work input");
        let identity = format!("tool/{}/{invocation}", input.run.run_id);
        let (question, choices) = if child.reason == GraphSuspensionReason::Approval {
            (
                format!(
                    "{} · {}。{}",
                    child.run_id,
                    child.execution_id,
                    run.suspension
                        .as_ref()
                        .and_then(|s| s.payload.get("prompt"))
                        .and_then(Value::as_str)
                        .unwrap_or("是否批准此步骤？")
                ),
                ["批准", "拒绝"],
            )
        } else {
            (
                format!(
                    "{} · {} 的效果未知。请核对实际目标后回答。",
                    child.run_id, child.execution_id
                ),
                ["确认已发生", "确认未发生"],
            )
        };
        let save = |key: &str, body: String| -> anyhow::Result<_> {
            Ok(self
                .context
                .save(super::context::SaveContent {
                    identity: format!("{identity}/{key}"),
                    work_id: Some(binding.work_id),
                    binding: Some(binding),
                    run_id: Some(input.run.run_id.clone()),
                    kind: super::ContentKind::Report,
                    body,
                    sources: vec![],
                })?
                .pin)
        };
        let question = save("question", question)?;
        let choices = choices
            .into_iter()
            .enumerate()
            .map(|(i, v)| save(&format!("choice/{i}"), v.into()))
            .collect::<anyhow::Result<_>>()?;
        let body = save(
            "body",
            format!("子执行 {} 正在等待人工核对。", child.execution_id),
        )?;
        let state = self.store.work(binding.work_id)?;
        self.internal(
            binding.work_id,
            state.revision,
            super::context::operation(&identity),
            InternalAction::Report {
                binding,
                run_id: input.run.run_id.clone(),
                proposal: ReportDraft {
                    report: body,
                    processed_inputs: vec![],
                    artifacts: vec![],
                    new_sources: vec![],
                    next: ReportNext::NeedDecision {
                        child: Some(child),
                        question,
                        choices,
                    },
                },
            },
        )?;
        self.wake.notify_one();
        Ok(child_result(run))
    }
}

fn child_result(run: &GraphRun) -> Value {
    json!({"childRunId":run.run_id,"status":run.status,"nodes":run.state.get("nodes"),"suspension":run.suspension,"error":run.error})
}
/// Construct the entire explicit plan before publishing a child or dispatching a node.
fn explicit_graph(steps: Vec<Step>, contracts: &[ToolContract]) -> anyhow::Result<GraphDefinition> {
    anyhow::ensure!(
        !steps.is_empty() && steps.len() <= 32,
        "graph requires 1 to 32 steps"
    );
    let mut nodes = Vec::new();
    for step in steps {
        nodes.push(match step {
            Step::Approval { approval } => (
                NodeKind::Approval { prompt: approval },
                EffectClass::Pure,
                vec![],
            ),
            Step::Tool { tool, arguments } => {
                let contract = contracts
                    .iter()
                    .find(|c| c.name == tool)
                    .ok_or_else(|| anyhow::anyhow!("step tool outside child grant: {tool}"))?;
                let bindings = arguments
                    .into_iter()
                    .map(|(k, v)| NodeInputBinding {
                        target_pointer: format!("/{}", k.replace('~', "~0").replace('/', "~1")),
                        value: ValueBinding::Literal { value: v },
                    })
                    .collect();
                let effect = if contract.effect_class == EffectClass::IdempotentWrite {
                    EffectClass::NonIdempotentWrite
                } else {
                    contract.effect_class
                };
                (
                    NodeKind::Tool {
                        tool_name: tool,
                        tool_schema_hash: contract.schema_hash.clone(),
                    },
                    effect,
                    bindings,
                )
            }
        })
    }
    Ok(linear_graph(nodes))
}

fn linear_graph(steps: Vec<(NodeKind, EffectClass, Vec<NodeInputBinding>)>) -> GraphDefinition {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut approved = false;
    for (i, (kind, effect_class, input_bindings)) in steps.into_iter().enumerate() {
        let id = format!("step-{}", i + 1);
        if i > 0 {
            edges.push(GraphEdge {
                edge_id: format!("edge-{i}"),
                from_node_id: format!("step-{i}"),
                to_node_id: id.clone(),
                when: if approved {
                    EdgeWhen::OnApproval { approved: true }
                } else {
                    EdgeWhen::Always
                },
            })
        }
        approved = matches!(kind, NodeKind::Approval { .. });
        nodes.push(GraphNode {
            node_id: id,
            kind,
            effect_class,
            input_bindings,
            output_pointer: None,
            idempotency_key: None,
            retry_policy: Default::default(),
            timeout_ms: None,
        });
    }
    GraphDefinition {
        schema_version: GRAPH_SCHEMA_VERSION,
        graph_id: "work-steps".into(),
        entry_node_id: "step-1".into(),
        terminal_node_ids: vec![format!("step-{}", nodes.len())],
        nodes,
        edges,
        limits: GraphLimits {
            max_replans: 0,
            ..Default::default()
        },
    }
}

pub(super) fn read_decision(
    runtime: &super::WorkRuntime,
    source: &mmdb::context::RecordPin,
    child: &ChildDecision,
) -> WorkResult<bool> {
    let page = runtime
        .database
        .context(runtime.access.clone())
        .map_err(WorkError::SourceUnavailable)?
        .read_payload(source, 0, 64 * 1024)
        .map_err(WorkError::SourceUnavailable)?;
    if page.next_offset.is_some() {
        return Err(WorkError::LimitExceeded);
    }
    let raw = String::from_utf8(page.bytes)
        .map_err(|_| WorkError::Invalid("invalid decision encoding"))?;
    let answer = serde_json::from_str::<super::WorkCommandRequest>(&raw)
        .map(|cmd| cmd.text)
        .or_else(|_| {
            serde_json::from_str::<super::runtime::IntakeRequest>(&raw).map(|req| match req {
                super::runtime::IntakeRequest::Command(_, cmd) => cmd.text,
                super::runtime::IntakeRequest::Create(v) => v.spec.goal,
            })
        })
        .unwrap_or(raw);
    match (child.reason, answer.trim()) {
        (GraphSuspensionReason::Approval, "批准")
        | (GraphSuspensionReason::EffectUnknown, "确认已发生") => Ok(true),
        (GraphSuspensionReason::Approval, "拒绝")
        | (GraphSuspensionReason::EffectUnknown, "确认未发生") => Ok(false),
        _ => Err(WorkError::Invalid("请使用此节点列出的确切选项回答")),
    }
}
impl super::WorkRuntime {
    pub(super) fn retire_withdrawn_children(
        &self,
        change: &mut super::model::Change,
    ) -> WorkResult<()> {
        if change.state.active_run.is_some() {
            return Ok(());
        }
        let store = GraphStore::new(self.runtime.clone());
        let children = store
            .work_children(change.state.work_id, change.state.cycle_no)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        for child in children {
            if change.state.outcome.is_some()
                || child
                    .work_owner
                    .as_ref()
                    .is_some_and(|o| o.spec_revision != change.state.spec_revision)
            {
                let writes =
                    crate::runtime::graph::engine::retire_parked_work_child(&store, &child)
                        .map_err(|e| WorkError::Corrupt(e.to_string()))?;
                change.child_checkpoint.extend(writes);
            }
        }
        Ok(())
    }
    // Only a missing outer orchestration receipt can be explained by a child
    // observation. Keep unrelated unknown effects and all model/time uncertainty.
    pub(super) fn child_explains_unknown(
        &self,
        state: &super::model::WorkState,
        decision: &ChildDecision,
    ) -> WorkResult<bool> {
        let children = GraphStore::new(self.runtime.clone())
            .work_children(state.work_id, state.cycle_no)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        let Some(owner) = children
            .iter()
            .find(|g| g.run_id == decision.run_id)
            .and_then(|g| g.work_owner.as_ref())
        else {
            return Ok(false);
        };
        let mut matched = false;
        let mut round_cursor = None;
        loop {
            let page = self.store.page::<super::model::ExecutionRound>(
                &format!("work/{}/round/", state.work_id),
                round_cursor.as_deref(),
                50,
            )?;
            for round in page
                .items
                .iter()
                .filter(|r| r.binding.cycle_no == state.cycle_no)
            {
                let mut cursor = None;
                loop {
                    let (calls, next) = self
                        .runtime
                        .tool_receipts(&round.run_id, cursor.as_deref())
                        .map_err(|e| WorkError::Corrupt(e.to_string()))?;
                    for call in calls {
                        if call.terminal
                            && call
                                .outcome
                                .is_some_and(|o| o != ToolOutcome::EffectUnknown)
                        {
                            continue;
                        }
                        if call.id != owner.invocation_id
                            || round.run_id != owner.root_run_id
                            || !matches!(call.name.as_str(), "delegate" | "work_graph")
                        {
                            return Ok(false);
                        }
                        matched = true;
                    }
                    cursor = next;
                    if cursor.is_none() {
                        break;
                    }
                }
            }
            round_cursor = page.next;
            if round_cursor.is_none() {
                return Ok(matched);
            }
        }
    }
    pub(super) fn check_child_settlement(&self, state: &super::model::WorkState) -> WorkResult<()> {
        let children = GraphStore::new(self.runtime.clone())
            .work_children(state.work_id, state.cycle_no)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        if children.iter().any(|g| {
            !matches!(
                g.status,
                GraphRunStatus::Completed | GraphRunStatus::Cancelled | GraphRunStatus::Failed
            )
        }) {
            return Err(WorkError::Blocked(
                "child graph requires settlement before delivery or cleanup",
            ));
        }
        Ok(())
    }
}
impl WorkRuntime {
    pub(super) fn graph_guidance(&self, id: miumiu_core::WorkId, cycle: u64) -> WorkResult<String> {
        let children = GraphStore::new(self.runtime.clone())
            .work_children(id, cycle)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        let pending = children.iter().find(|g| {
            !matches!(
                g.status,
                GraphRunStatus::Completed | GraphRunStatus::Cancelled | GraphRunStatus::Failed
            )
        });
        Ok(if let Some(run) = pending {
            format!("Continue existing child {} by calling {} with only resume_child set to its ID. The work driver applies the human decision; do not interpret or invent one.", run.run_id,if run.work_owner.as_ref().is_some_and(|o|o.mode==WorkOrchestration::Delegate){"delegate"}else{"work_graph"})
        } else {
            String::from("When authorized, use work_graph for a multi-step plan or delegate for a single child task. Honor an explicit orchestration request. Only the root submits the final report.")
        })
    }
}
