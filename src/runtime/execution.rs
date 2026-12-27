//! Process-local execution authority. Durable identities never grant permission
//! by themselves; model and tool dispatch share this interface.
use crate::agent::types::TokenUsage;
use crate::features::{FeatureScopeId, FeatureSnapshot};
use crate::runtime::run::{RunContext, RunKind};
use crate::tools::types::{ApprovalClass, ToolEffectContract, WorkToolRole};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

pub(crate) use miumiu_contracts::execution::{
    ExecutionAuthority, ExecutionStop, ModelCall, ModelCallKind,
};

/// How a project shell grant is classed: it acts outside Work's own records,
/// and asking before it is asking before a command. Nothing else a Work
/// grants is classed so.
const PROJECT_SHELL: (WorkToolRole, ApprovalClass) = (WorkToolRole::ExternalWrite, ApprovalClass::Command);

/// Whether `effect` is a Work round's own project shell, as its grant classes it.
pub(crate) fn is_project_shell(effect: &ToolEffectContract) -> bool {
    (effect.work_role, effect.approval) == (Some(PROJECT_SHELL.0), PROJECT_SHELL.1)
}

#[derive(Clone)]
struct ExecutionInner {
    run: RunContext,
    resume_child: Option<String>,
    scope: FeatureScopeId,
    features: Arc<FeatureSnapshot>,
    commands: BTreeMap<String, (WorkToolRole, Option<BTreeSet<String>>)>,
    authority: Arc<dyn ExecutionAuthority>,
    revoked: Arc<AtomicBool>,
}

/// Cloning a handle preserves the owning authority; it never extends a grant.
#[derive(Clone)]
pub(crate) struct ExecutionHandle(Arc<ExecutionInner>);
impl std::fmt::Debug for ExecutionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionHandle")
            .field("run", &self.0.run.run_id)
            .field("scope", &self.0.scope)
            .finish_non_exhaustive()
    }
}

impl ExecutionHandle {
    pub(crate) fn run(&self) -> &RunContext {
        &self.0.run
    }
    pub(crate) fn scope(&self) -> FeatureScopeId {
        self.0.scope
    }
    pub(crate) fn features(&self) -> &Arc<FeatureSnapshot> {
        &self.0.features
    }
    pub(crate) fn role(&self, name: &str) -> Option<WorkToolRole> {
        self.0.commands.get(name).map(|grant| grant.0)
    }
    pub(crate) fn permits_tool(&self, name: &str) -> bool {
        self.0.commands.contains_key(name)
    }
    pub(crate) fn same_authority(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub(crate) fn stopped(&self) -> Option<ExecutionStop> {
        if self.0.revoked.load(Ordering::SeqCst) {
            Some(ExecutionStop::Revoked)
        } else {
            self.0.authority.stopped()
        }
    }
    /// How much longer the execution may stay active before its owner's
    /// budget stops it, waiting included; none without such a budget.
    pub(crate) fn active_left(&self) -> Option<std::time::Duration> {
        self.0.authority.active_left()
    }
    pub(crate) fn validate_identity(&self, run: &RunContext) -> anyhow::Result<()> {
        let mut identity = run.clone();
        identity.step_id = self.0.run.step_id;
        anyhow::ensure!(
            identity == self.0.run,
            "execution authority does not own this run"
        );
        Ok(())
    }
    pub(crate) async fn stopped_signal(&self) -> ExecutionStop {
        loop {
            if let Some(stop) = self.stopped() {
                return stop;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
    pub(crate) fn validate_run(&self, run: &RunContext) -> anyhow::Result<()> {
        self.validate_identity(run)?;
        if let Some(stop) = self.stopped() {
            return Err(stop.into());
        }
        Ok(())
    }
    pub(crate) async fn model_call(
        &self,
        ordinal: usize,
        kind: ModelCallKind,
        input_tokens: u64,
        output_tokens: u64,
    ) -> anyhow::Result<ModelPermit> {
        self.reserve_call(
            format!("{}:model:{ordinal}", self.run().run_id),
            kind,
            input_tokens,
            output_tokens,
        )
        .await
    }
    pub(crate) async fn reserve_call(
        &self,
        id: String,
        kind: ModelCallKind,
        input_tokens: u64,
        output_tokens: u64,
    ) -> anyhow::Result<ModelPermit> {
        self.validate_run(self.run())?;
        anyhow::ensure!(output_tokens > 0, "work model output must have a bound");
        let call = ModelCall {
            id,
            run_id: self.run().run_id.clone(),
            kind,
            estimated_input_tokens: input_tokens,
            max_output_tokens: output_tokens,
        };
        self.0.authority.admit_model(call.clone()).await?;
        Ok(ModelPermit {
            handle: self.clone(),
            id: call.id,
        })
    }
    pub(crate) async fn admit_tool(
        &self,
        run: &RunContext,
        name: &str,
        input: &Value,
    ) -> anyhow::Result<()> {
        self.validate_run(run)?;
        if let Some(expected) = &self.0.resume_child {
            if self.0.run.kind == RunKind::Work {
                match self.role(name) {
                    Some(WorkToolRole::ChildExecution) => anyhow::ensure!(
                        input
                            .pointer("/request/resume_child")
                            .and_then(Value::as_str)
                            == Some(expected.as_str()),
                        "only the recorded child may resume"
                    ),
                    Some(WorkToolRole::ExternalWrite | WorkToolRole::Unknown) => {
                        anyhow::bail!("external effects belong to the recovered child")
                    }
                    _ => {}
                }
            }
        }
        let (_, commands) = self
            .0
            .commands
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("tool has no work grant"))?;
        if let Some(commands) = commands {
            let command = input
                .get("request")
                .unwrap_or(input)
                .get("command")
                .and_then(Value::as_str);
            anyhow::ensure!(
                command.is_some_and(|command| commands.contains(command)),
                "context operation exceeds the work grant"
            );
        }
        self.0.authority.admit_tool().await
    }
}

/// A model call's durable reservation. Exactly one of `settle` (the request was sent;
/// `None` records unknown usage) or `release` (it was never sent) must end it;
/// dropping a permit leaves the reservation unresolved.
pub(crate) struct ModelPermit {
    handle: ExecutionHandle,
    id: String,
}
impl ModelPermit {
    pub(crate) async fn settle(self, usage: Option<TokenUsage>) -> anyhow::Result<()> {
        self.handle.0.authority.settle_model(&self.id, usage).await
    }
    pub(crate) async fn release(self) -> anyhow::Result<()> {
        self.handle.0.authority.release_model(&self.id).await
    }
}
