//! Work is the sole issuer of child execution leases. Serialized graph
//! provenance names the creator; only a live root invocation can drive it.
use super::{model::*, runtime::WorkRuntime};
use crate::{
    llm::router::LlmRouter,
    runtime::{
        execution::{ExecutionHandle, ExecutionInput, ExecutionOperation, ExecutionTool},
        graph::{
            engine::{pending_decision, CarriedLeaves, WorkCallSettlement},
            model::*,
            runtime_executor::{tool_set_contracts, WorkNodeExecutor},
            GraphEngine, GraphRunRequest, GraphStore, LlmGraphPlanner, ToolContract,
        },
    },
    tools::types::*,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};

pub(super) struct GraphServices {
    pub(super) tasks: tokio_util::task::TaskTracker,
    router: Arc<LlmRouter>,
    /// How a delegated step makes its agent call.
    pub(super) calls: crate::runtime::agent_call::AgentCalls,
}
impl WorkRuntime {
    pub(crate) fn install_graph_services(
        &self,
        router: Arc<LlmRouter>,
        calls: crate::runtime::agent_call::AgentCalls,
    ) {
        let tasks = tokio_util::task::TaskTracker::new();
        // close only affects the wait predicate. The work driver stops admission
        // before draining, so a future round cannot race its quiescence check.
        tasks.close();
        assert!(
            self.graph_services
                .set(GraphServices { tasks, router, calls })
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
        if !crate::work::model::orchestration_compiled(mode)
            || runtime.graph_services.get().is_none()
            || !runtime
                .host_features
                .as_ref()
                .is_some_and(|host| host.contains_feature_id(mode.feature()))
        {
            continue;
        }
        let (desc, variants, op) = match mode {
            WorkOrchestration::Delegate => (
                "Delegate one task in this work's environment. List only necessary tools. Use resume_child only for a previously created execution.",
                vec![json!({
                    "type":"object", "properties":{"task":{"type":"string"},"tools":list},
                    "required":["task","tools"],"additionalProperties":false
                }), resume.clone()],
                ExecutionOperation::Delegate,
            ),
            WorkOrchestration::Graph => (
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
                tool_name(mode),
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

/// The name of the tool a round runs `mode`'s child graph with: the one
/// place the Work graph tools are named.
fn tool_name(mode: WorkOrchestration) -> &'static str {
    match mode {
        WorkOrchestration::Graph => "work_graph",
        WorkOrchestration::Delegate => "delegate",
    }
}

/// Whether `name` is the name of a Work graph tool (`tool_name`).
pub(super) fn is_graph_tool(name: &str) -> bool {
    [WorkOrchestration::Graph, WorkOrchestration::Delegate]
        .into_iter()
        .any(|mode| tool_name(mode) == name)
}

/// The id of the graph the call `invocation` of the round run `run_id`
/// creates.
fn child_graph_id(run_id: &str, invocation: &str) -> anyhow::Result<String> {
    Ok(format!("wg-{}", super::runtime::digest(&(run_id, invocation))?))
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
    /// Opens the graph `id` under a lease for `tools`, driven by the round
    /// attempt `round` (the owner records it): its leaves pass the gate of
    /// the attempt that dispatched `ctx`, and its delegated steps are child
    /// calls under `round`.
    fn open_child(
        &self,
        id: &str,
        tools: &BTreeSet<String>,
        root: &ExecutionHandle,
        ctx: &ToolInvocationContext,
        round: RoundAttempt,
    ) -> anyhow::Result<(ExecutionHandle, GraphEngine, Vec<ToolContract>)> {
        let child = root.child(id, tools).map_err(NoToolEffect::new)?;
        let snapshot = ctx
            .tool_snapshot()
            .ok_or_else(|| anyhow::anyhow!("missing parent tool instances"))?
            .for_child(child.clone())?;
        let contracts = tool_set_contracts(&snapshot)?;
        let attempt = driving_attempt(ctx)?;
        let services = self
            .runtime
            .graph_services
            .get()
            .ok_or_else(|| anyhow::anyhow!("work graph services missing"))?;
        let planner = Arc::new(LlmGraphPlanner::for_work(
            services.router.clone(),
            child.clone(),
        ));
        let engine = GraphEngine::new(
            GraphStore::new(self.runtime.runtime.clone()),
            Arc::new(WorkNodeExecutor {
                sources: self.input.guard_sources(),
                router: services.router.clone(),
                tools: snapshot,
                lease: child.clone(),
                attempt,
                round,
                calls: services.calls.clone(),
            }),
        )
        .with_feature_snapshot(child.features().clone())
        .with_planner(planner);
        Ok((child, engine, contracts))
    }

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
        root.validate_run(root.run())?;
        let binding = self.input.run.work.expect("work input");
        if let Some(resume) = &req.resume_child {
            return self.resume(resume, root, ctx, invocation).await;
        }
        let id = child_graph_id(&self.input.run.run_id, invocation)?;
        let at = driving_attempt(ctx)?;
        let round = RoundAttempt { attempt: at.attempt.key.clone(), mode: at.attempt.grant.mode };
        let (child, engine, contracts) = self.open_child(&id, &req.tools, root, ctx, round.clone())?;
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
            request_digest: super::runtime::digest(&(self.mode, raw))?,
            round,
        };
        let engine = engine.with_work(owner.clone(), child);
        if let Some(found) = engine.store().get_run(&id)? {
            anyhow::ensure!(
                found.value.work_owner.as_ref().is_some_and(|found| found.same_graph(&owner)),
                "conflicting parent invocation"
            );
            // A replay observes the original execution; it cannot obtain a second driver.
            return Ok(child_result(&found.value));
        }
        // A graph that fails validation is never stored, so refusing it
        // has no effect: the model learns why, the round goes on.
        let create_explicit = |graph| {
            let mut request = GraphRunRequest::new(&self.input.run.session_id, graph, json!({}));
            request.topic_id = self.input.run.topic_id;
            request.run_id = Some(id.clone());
            async {
                engine.create_run(request).await.map_err(|error| {
                    if error.is::<miumiu_contracts::graph::GraphValidationErrors>() {
                        NoToolEffect::new(error).into()
                    } else {
                        error
                    }
                })
            }
        };
        let created = match (self.mode, req.task, req.steps, req.goal) {
            (WorkOrchestration::Delegate, Some(task), None, None) if !task.trim().is_empty() => {
                create_explicit(linear_graph(vec![(
                    NodeKind::Agent {
                        prompt: task,
                        selection: Default::default(),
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
        self.runtime.graph_call_result(&self.input, invocation, &run)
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
        // The resuming round's attempt drives the graph on, at no wider a
        // mode than the rounds before it; a node's start records it.
        let at = driving_attempt(ctx)?;
        let round = owner.round.continued_by(at.attempt.key.clone(), at.attempt.grant.mode);
        let owner = &WorkGraphOwner { round: round.clone(), ..owner.clone() };
        let (child, engine, _) = self.open_child(id, &owner.tools, root, ctx, round)?;
        let roles = owner
            .tool_roles
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing child tool roles"))?;
        anyhow::ensure!(
            owner
                .tools
                .iter()
                .all(|name| roles.get(name).copied() == child.role(name)),
            "child tool operation changed since creation"
        );
        let engine = engine.with_work(owner.clone(), child);
        if let Some(decision) = pending_decision(&run) {
            let state = self.runtime.store.work(binding.work_id)?;
            let key =
                super::store::numbered(binding.work_id, "attention", state.attention_sequence);
            let answered = self
                .runtime
                .store
                .get::<super::Attention>(&key)?
                .and_then(|a| {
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
                return self.runtime.graph_call_result(&self.input, invocation, &run);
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
        self.runtime.graph_call_result(&self.input, invocation, &run)
    }
}
/// The round attempt whose tool call drives a Work graph, which `ctx` the
/// call was dispatched with carries; a graph runs only under one.
fn driving_attempt(ctx: &ToolInvocationContext) -> anyhow::Result<crate::harness::native::DispatchAttempt> {
    ctx.attempt
        .clone()
        .ok_or_else(|| NoToolEffect::new(anyhow::anyhow!("a Work graph runs only in its round's attempt")).into())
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
/// How a Work graph call of a round that a restart cut off ended, as the
/// graph it drove tells (`WorkRuntime::graph_call_end`).
pub(super) enum GraphCallEnd {
    /// The call was to create a graph and created none: it had no effect.
    NoGraph,
    /// The call drove `graph`, which tells `settlement` of it.
    Drove { graph: GraphRun, settlement: WorkCallSettlement },
}

impl GraphCallEnd {
    /// The leaves of the attempt the call ran in that its graph carries.
    pub(super) fn leaves(&self) -> Option<&CarriedLeaves> {
        match self {
            Self::NoGraph => None,
            Self::Drove { settlement: WorkCallSettlement::Settled(leaves) | WorkCallSettlement::Asks(_, leaves), .. } => Some(leaves),
            Self::Drove { settlement: WorkCallSettlement::CannotTell, .. } => None,
        }
    }
}

impl WorkRuntime {
    /// How the Work graph call `call` of `round` ended in the round attempt
    /// `attempt`, as the graph it drove tells: a resuming call drove the
    /// graph its recorded arguments name, a creating one the graph its round
    /// and call identify (none, when it made none). None when the turn
    /// cannot give the call's arguments, the graph is not one of this
    /// round's Work and cycle, a creating call's graph names another call,
    /// a resumed graph is gone, or the graph cannot tell. The startup
    /// settlement of a cut-off round and the round's settlement both judge a
    /// graph call by it.
    pub(super) fn graph_call_end(
        &self,
        round: &ExecutionRound,
        call: &str,
        attempt: &crate::harness::ledger::AttemptKey,
    ) -> WorkResult<Option<GraphCallEnd>> {
        let corrupt = |e: anyhow::Error| WorkError::Corrupt(e.to_string());
        let Some(arguments) = self.round_call_arguments(round, call)? else { return Ok(None) };
        // A request that does not parse was refused before any graph.
        let resumed = ChildRequest::parse(&arguments).ok().and_then(|request| request.resume_child);
        let id = match &resumed {
            Some(id) => id.clone(),
            None => child_graph_id(&round.run_id, call).map_err(corrupt)?,
        };
        let store = GraphStore::new(self.runtime.clone());
        let Some(graph) = store.get_run(&id).map_err(corrupt)?.map(|stored| stored.value) else {
            return Ok(resumed.is_none().then_some(GraphCallEnd::NoGraph));
        };
        let Some(owner) = &graph.work_owner else { return Ok(None) };
        let ours = owner.binding.work_id == round.binding.work_id
            && owner.binding.cycle_no == round.binding.cycle_no
            && (resumed.is_some() || owner.root_run_id == round.run_id && owner.invocation_id == call);
        if !ours {
            return Ok(None);
        }
        let settlement = store.work_call_settlement(&graph, attempt).map_err(corrupt)?;
        if settlement == WorkCallSettlement::CannotTell {
            return Ok(None);
        }
        Ok(Some(GraphCallEnd::Drove { graph, settlement }))
    }

    /// What the round's call `invocation` that drove the graph `run`
    /// returns: the graph's state, once a decision the graph waits for is
    /// posted as the round's question (`request_child_decision`).
    pub(super) fn graph_call_result(
        &self,
        input: &ExecutionInput,
        invocation: &str,
        run: &GraphRun,
    ) -> anyhow::Result<Value> {
        if let Some(decision) = pending_decision(run) {
            return self.request_child_decision(input, invocation, run, decision);
        }
        Ok(child_result(run))
    }

    fn request_child_decision(
        &self,
        input: &ExecutionInput,
        invocation: &str,
        run: &GraphRun,
        child: ChildDecision,
    ) -> anyhow::Result<Value> {
        let binding = input.run.work.expect("work input");
        let identity = format!("tool/{}/{invocation}", input.run.run_id);
        let (question, choices) = self.child_question(run, &child)?;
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

    /// The question that asks the Work's owner for the decision `child`
    /// the graph `run` waits for, with the choices it offers, which
    /// `read_decision` reads back: whether to approve an approval step, or
    /// whether a step whose effect is in doubt happened.
    fn child_question(&self, run: &GraphRun, child: &ChildDecision) -> anyhow::Result<(String, Vec<String>)> {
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
            // A delegated step's own attempt, while it awaits
            // reconciliation, closes with the answer
            // (`WorkDriver::release_answered_steps`); one that already ended
            // has nothing left to close, and a tool leaf has no attempt.
            let delegated = GraphStore::new(self.runtime.clone())
                .get_node_execution(&child.run_id, &child.execution_id)?
                .is_some_and(|stored| stored.value.child.is_some());
            let closes = if delegated { "这一步的尝试若还在等核对，回答也会了结它。" } else { "" };
            (
                format!(
                    "{} · {} 的效果未知。请核对实际目标后回答。{closes}",
                    child.run_id, child.execution_id
                ),
                ["确认已发生", "确认未发生"],
            )
        };
        Ok((question, choices.into_iter().map(Into::into).collect()))
    }
}

pub(super) fn child_result(run: &GraphRun) -> Value {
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

/// A step of a Work graph whose effect was in doubt and whose owner
/// answered whether it happened (`Attention::step_observation`).
pub(super) struct AnsweredStep {
    /// The question, by its number.
    pub(super) attention: u64,
    /// The owner's answer, as recorded.
    pub(super) answer: mmdb::context::RecordPin,
    pub(super) decision: ChildDecision,
    pub(super) observation: ChildEffectObservation,
}

impl AnsweredStep {
    /// How the action `action` of the step's own attempt ended, by the
    /// owner's answer for the whole step: with no effect when it did not
    /// happen; done, with no output anyone saw, when it did.
    pub(super) fn end(&self, action: &str) -> crate::harness::ledger::ActionEnd {
        let call = match self.observation {
            ChildEffectObservation::Absent => crate::harness::ledger::CallResult {
                outcome: ToolOutcome::FailedNoEffect,
                result: Value::Null.to_string(),
                error: Some("its Work's owner answered that the step did not happen, so it had no effect".into()),
            },
            ChildEffectObservation::Occurred | ChildEffectObservation::Partial => {
                crate::harness::ledger::CallResult { outcome: ToolOutcome::Succeeded, result: Value::Null.to_string(), error: None }
            }
        };
        crate::harness::ledger::ActionEnd { action: action.into(), call: Some(call) }
    }

    /// What the Work `work` knows of the step when it closes the step's
    /// attempt on the owner's answer: the question, the answer's record,
    /// the step and what the answer says. All of it is recorded, so the
    /// same release made again says the same.
    pub(super) fn evidence(&self, work: miumiu_core::WorkId) -> String {
        let said = match self.observation {
            ChildEffectObservation::Absent => "did not occur",
            ChildEffectObservation::Occurred | ChildEffectObservation::Partial => "occurred",
        };
        format!(
            "Work {work} question {}: its owner answered (record {}) that step {} of graph {} {said}",
            self.attention, self.answer.record.id, self.decision.execution_id, self.decision.run_id
        )
    }
}

impl WorkRuntime {
    /// The steps in doubt of the Work `work`'s graphs whose owner answered
    /// whether they happened, read from its questions.
    pub(super) fn answered_steps(&self, work: miumiu_core::WorkId) -> WorkResult<Vec<AnsweredStep>> {
        let mut steps = Vec::new();
        let mut after = None;
        loop {
            let page: miumiu_contracts::work::Page<Attention> =
                self.store.page(&format!("work/{work}/attention/"), after.as_deref(), 50)?;
            for attention in page.items {
                let observation = attention.step_observation();
                if let (Some(observation), Some(decision), AttentionStatus::Answered { source, .. }) =
                    (observation, attention.child, attention.status)
                {
                    steps.push(AnsweredStep { attention: attention.id, answer: source, decision, observation });
                }
            }
            after = page.next;
            if after.is_none() {
                return Ok(steps);
            }
        }
    }

    /// The agent call the answered `step` made, when it is a delegated step.
    pub(super) fn step_call(&self, step: &AnsweredStep) -> anyhow::Result<Option<miumiu_contracts::harness::ChildCall>> {
        Ok(GraphStore::new(self.runtime.clone())
            .get_node_execution(&step.decision.run_id, &step.decision.execution_id)?
            .and_then(|stored| stored.value.child))
    }

    /// The delegated steps in doubt that the graphs of `work`'s cycle wait
    /// on: each graph not ended whose decision is whether a step that made
    /// an agent call happened.
    pub(super) fn steps_in_doubt(&self, work: &WorkState) -> anyhow::Result<Vec<StepInDoubt>> {
        let store = GraphStore::new(self.runtime.clone());
        let mut steps = Vec::new();
        for graph in self.active_children(work.work_id, work.cycle_no)? {
            let Some(decision) = pending_decision(&graph).filter(|d| d.reason == GraphSuspensionReason::EffectUnknown) else {
                continue;
            };
            let Some(call) = store.get_node_execution(&decision.run_id, &decision.execution_id)?.and_then(|stored| stored.value.child) else {
                continue;
            };
            let (question, choices) = self.child_question(&graph, &decision)?;
            steps.push(StepInDoubt { decision, call, question, choices });
        }
        Ok(steps)
    }

    /// Makes the question of the delegated `step` in doubt the question of
    /// the Work `work`, as it stood when read: it waits for its owner's
    /// answer before any round. Fails with a revision conflict when the
    /// Work changed since.
    pub(super) fn ask_step(&self, work: &WorkState, step: StepInDoubt) -> WorkResult<WorkReceipt> {
        let decision = &step.decision;
        self.internal(
            work.work_id,
            work.revision,
            super::context::operation(&format!("ask/{}/{}/{}", decision.run_id, decision.execution_id, work.revision)),
            InternalAction::AskChildDecision { child: step.decision, question: step.question, choices: step.choices },
        )
    }
}

/// A delegated step of one of a Work's graphs whose effect is in doubt,
/// which the graph waits on (`WorkRuntime::steps_in_doubt`).
pub(super) struct StepInDoubt {
    /// The decision the graph waits for.
    pub(super) decision: ChildDecision,
    /// The agent call the step made, whose attempt may still await
    /// reconciliation.
    pub(super) call: miumiu_contracts::harness::ChildCall,
    /// What asks the owner about it (`child_question`).
    question: String,
    choices: Vec<String>,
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
    pub(super) fn active_children(
        &self,
        work_id: miumiu_core::WorkId,
        cycle_no: u64,
    ) -> WorkResult<Vec<GraphRun>> {
        Ok(GraphStore::new(self.runtime.clone())
            .work_children(work_id, cycle_no)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?
            .into_iter()
            .filter(|g| {
                !matches!(
                    g.status,
                    GraphRunStatus::Completed | GraphRunStatus::Cancelled | GraphRunStatus::Failed
                )
            })
            .collect())
    }
    pub(super) fn check_child_settlement(&self, state: &super::model::WorkState) -> WorkResult<()> {
        if !self.active_children(state.work_id, state.cycle_no)?.is_empty() {
            return Err(WorkError::Blocked(
                "child graph requires settlement before delivery or cleanup",
            ));
        }
        Ok(())
    }
}
impl WorkRuntime {
    pub(super) fn graph_guidance(&self, id: miumiu_core::WorkId, cycle: u64) -> WorkResult<String> {
        let active = self.active_children(id, cycle)?;
        Ok(if let Some(run) = active.first() {
            format!("Continue existing child {} by calling {} with only resume_child set to its ID. The work driver applies the human decision; do not interpret or invent one.", run.run_id, tool_name(run.work_owner.as_ref().map_or(WorkOrchestration::Graph, |o| o.mode)))
        } else {
            format!("When authorized, use {} for a multi-step plan or {} for a single child task. Honor an explicit orchestration request. Only the root submits the final report.", tool_name(WorkOrchestration::Graph), tool_name(WorkOrchestration::Delegate))
        })
    }
}
