//! A delegation is an explicit grant for one child Run. The model can invoke
//! the grant but cannot replace the approved text, profile or disclosure.
use super::{
    coordinator::TurnRequest,
    disclosure::Package,
    ledger::{AttemptKey, AttemptPhase},
    AttemptCoordinator, Candidate, HarnessSelection, RoutingDecision,
};
use crate::{
    agent::{
        core::Agent,
        prompt::PromptRuntime,
        types::{AgentConfig, AgentRunBudget, TokenUsage},
    },
    features::{FeatureSnapshot, ORCHESTRATION_DELEGATE, WORKSPACE_READ},
    llm::{providers::agent_loop::AgentRunControl, types::ChatContentPart},
    runtime::{
        context::ContextTurn,
        conversation::ConversationTurnRecord,
        run::{RunEngine, RunKind},
        store::InternalSessionPurpose,
    },
    tools::types::{DerivedToolOutput, ToolHandler, ToolInvocationContext},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DelegateGrant {
    pub profile: String,
    pub task: String,
    #[serde(default)]
    pub fork: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct GrantRevision {
    pub profile: String,
    pub revision: String,
    pub checkout: String,
    pub workspace: PathBuf,
    pub digest: String,
    pub fork: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ChildBinding {
    pub key: AttemptKey,
    pub grant: GrantRevision,
    pub budget: ChildBudget,
}

impl ChildBinding {
    pub(super) fn check_candidate(&self, candidate: &Candidate) -> Result<()> {
        ensure!(
            candidate.available
                && candidate.capabilities.read_only
                && candidate.capabilities.pinned_git_reads
                && self.grant.profile == candidate.profile_id
                && self.grant.revision == candidate.profile_rev
                && candidate.checkout_revision.as_ref() == Some(&self.grant.checkout),
            "delegated profile or checkout changed"
        );
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ChildBudget {
    pub model_calls: Option<usize>,
    pub tokens: Option<u64>,
    pub duration_ms: u64,
}
impl ChildBudget {
    fn native(&self) -> AgentRunBudget {
        AgentRunBudget {
            max_model_iterations: self.model_calls.and_then(std::num::NonZeroUsize::new),
            max_total_tokens: self.tokens.and_then(std::num::NonZeroU64::new),
            max_duration: Some(Duration::from_millis(self.duration_ms)),
        }
    }
}

pub(super) async fn validate_grant(
    host: &AttemptCoordinator,
    req: &TurnRequest<'_>,
    parent: &Candidate,
    decision: &RoutingDecision,
) -> Result<Option<GrantRevision>> {
    let Some(grant) = &req.selection.delegate else {
        return Ok(None);
    };
    ensure!(
        req.parent.is_none()
            && req.work.is_none()
            && req.run.parent_run_id.is_none()
            && req.context.user_turn().is_some()
            && !grant.task.trim().is_empty()
            && grant.task.len() <= 32 * 1024,
        "delegation requires an admitted root chat and a bounded explicit task"
    );
    ensure!(
        req.features.contains_feature_id(ORCHESTRATION_DELEGATE)
            && req.features.contains_feature_id(WORKSPACE_READ)
            && host.registry.driver(&parent.profile_id).is_none(),
        "delegate requires a local parent with a workspace grant"
    );
    let components = host
        .registry
        .components
        .get()
        .context("harness components unavailable")?;
    ensure!(
        components
            .tools
            .snapshot(req.agent.feature_scope(), req.features)
            .get("delegate")
            .is_some(),
        "delegate plugin unavailable"
    );
    if let Some(names) = parent.profile.as_ref().and_then(|p| p.tools.as_ref()) {
        ensure!(
            ["list_files", "read_file", "delegate"]
                .iter()
                .all(|s| names.contains(*s)),
            "parent profile does not grant child review capabilities"
        );
    }
    ensure!(
        req.selection.workspace.is_some(),
        "child review requires an explicit checkout"
    );
    let workspace = decision
        .workspace
        .clone()
        .context("child checkout unavailable")?;
    let selection = HarnessSelection {
        fixed: Some(grant.profile.clone()),
        workspace: Some(workspace.clone()),
        read_only: true,
        ..Default::default()
    };
    let hard = host.registry.hard_chat_budget
        || parent
            .profile
            .as_ref()
            .is_some_and(|p| p.token_limit.is_some() || p.model_call_limit.is_some());
    let routing = host
        .registry
        .evaluate(
            &selection,
            super::routing::Requirements {
                work_root: None,
                is_work: false,
                needs_work_mutation: false,
                hard_model_budget: hard,
                external_exclusion: None,
                recent_success: None,
            },
        )
        .await;
    ensure!(
        routing.selected.as_ref() == Some(&grant.profile),
        "child admission blocked: {}",
        routing.reason
    );
    let candidate = routing
        .candidates
        .iter()
        .find(|c| c.profile_id == grant.profile)
        .context("child candidate missing")?;
    ensure!(
        candidate.capabilities.read_only && candidate.capabilities.pinned_git_reads,
        "child requires enforceable Git reads"
    );
    let checkout = candidate
        .checkout_revision
        .clone()
        .context("child checkout not pinned")?;
    ensure!(
        parent
            .checkout_revision
            .as_ref()
            .is_none_or(|rev| *rev == checkout),
        "checkout changed during child admission"
    );
    Ok(Some(GrantRevision {
        profile: grant.profile.clone(),
        workspace,
        checkout,
        revision: candidate.profile_rev.clone(),
        digest: blake3::hash(grant.task.as_bytes()).to_hex().to_string(),
        fork: grant.fork,
    }))
}

#[derive(Clone)]
pub(crate) struct BoundDelegate {
    host: Weak<AttemptCoordinator>,
    parent: Weak<ContextTurn>,
    features: FeatureSnapshot,
    key: AttemptKey,
    task: String,
    grant: GrantRevision,
}
impl BoundDelegate {
    pub(super) fn bind(
        host: &AttemptCoordinator,
        req: &TurnRequest<'_>,
        key: &AttemptKey,
    ) -> Result<Option<Self>> {
        let Some(grant) = &req.selection.delegate else {
            return Ok(None);
        };
        let a = host
            .ledger()
            .attempt(key)?
            .context("parent attempt missing")?;
        let revision: GrantRevision = serde_json::from_value(a.scope["delegate"].clone())?;
        Ok(Some(Self {
            host: host.owner.clone(),
            parent: Arc::downgrade(&req.context),
            key: key.clone(),
            task: grant.task.clone(),
            grant: revision,
            features: req.features.clone(),
        }))
    }
    pub(crate) fn handler(self, control: Arc<AgentRunControl>) -> Arc<dyn ToolHandler> {
        Arc::new(ChildTool {
            bound: self,
            control,
        })
    }
}
struct ChildTool {
    bound: BoundDelegate,
    control: Arc<AgentRunControl>,
}
#[async_trait::async_trait]
impl ToolHandler for ChildTool {
    async fn execute(&self, input: &Value, context: &ToolInvocationContext) -> Result<Value> {
        Ok(self.execute_with_sources(input, context).await?.value)
    }
    async fn execute_with_sources(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> Result<DerivedToolOutput> {
        let host = self.bound.host.upgrade().context("harness closed")?;
        let stop = host.shutdown.child_token();
        ensure!(!stop.is_cancelled(), "daemon stopping");
        let _cancel_on_drop = stop.clone().drop_guard();
        let task = ChildTool {
            bound: self.bound.clone(),
            control: self.control.clone(),
        };
        let input = input.clone();
        let invocation = invocation.clone();
        host.tasks
            .spawn(async move { task.drive(&input, &invocation, stop).await })
            .await?
    }
}
impl ChildTool {
    async fn drive(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
        stop: tokio_util::sync::CancellationToken,
    ) -> Result<DerivedToolOutput> {
        ensure!(
            input.as_object().is_some_and(|v| v.is_empty()),
            "child grant accepts no replacement arguments"
        );
        let bound = &self.bound;
        let parent = bound.parent.upgrade().context("parent turn closed")?;
        let host = bound.host.upgrade().context("harness closed")?;
        ensure!(
            invocation.run_id() == Some(bound.key.run_id.as_str()),
            "wrong parent Run"
        );
        parent
            .user_turn()
            .context("parent authorization ended")?
            .validate(invocation.feature_scope, invocation.run.as_ref())
            .await?;
        ensure!(
            host.ledger().child_parent_active(&bound.key)?,
            "parent stopped"
        );
        let package = Package::chat(
            &parent,
            &HarnessSelection {
                disclose_history: bound.grant.fork,
                ..Default::default()
            },
            "",
            &[ChatContentPart::text(&bound.task)],
        )
        .await?;
        let allowed = bound
            .features
            .grants
            .iter()
            .filter(|(_, v)| v.feature.as_str() == WORKSPACE_READ)
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>();
        let features = bound.features.attenuate("delegated-review", &allowed)?;
        let mut child = parent.run.child(RunKind::Subagent, &features);
        let external = host.registry.driver(&bound.grant.profile).is_some();
        let budget = self.control.child_budget(external)?;
        let binding = ChildBinding {
            key: bound.key.clone(),
            grant: bound.grant.clone(),
            budget: budget.clone(),
        };
        if let Some(existing) = host.ledger().reserve_child(&binding, &child.run_id)? {
            return child_report(&host, &existing).await;
        }
        child.thread_id = host
            .store
            .internal_session(InternalSessionPurpose::HarnessChild {
                parent_run_id: parent.run.run_id.clone(),
                run_id: child.run_id.clone(),
            })?;
        let run_id = child.run_id.clone();
        let engine = RunEngine::new(host.store.clone());
        let mut run = engine.begin_delegated(child.clone()).await?;
        let task = if bound.grant.fork {
            package.prompt
        } else {
            bound.task.clone()
        };
        let parts = vec![ChatContentPart::text(&task)];
        let turn = ConversationTurnRecord::new(&child.thread_id, &run_id, RunKind::Subagent, &task);
        let ctx = parent
            .coordinator
            .begin_sourced_turn(
                child.clone(),
                parts.clone(),
                turn,
                None,
                Some(package.sources),
            )
            .await?;
        let components = host
            .registry
            .components
            .get()
            .context("components unavailable")?;
        let agent = Agent::new(
            components.model.clone(),
            components.tools.clone(),
            AgentConfig {
                feature_scope: components.tools.allocate_scope(),
                feature_snapshot: Arc::new(features.clone()),
                run_budget: budget.native(),
                system_prompt:
                    "Complete the delegated read-only review. Cite the files used in your report."
                        .into(),
                ..Default::default()
            },
        );
        let prompt = PromptRuntime::new();
        let child_turn = agent.new_turn();
        let selection = HarnessSelection {
            fixed: Some(bound.grant.profile.clone()),
            workspace: Some(bound.grant.workspace.clone()),
            read_only: true,
            ..Default::default()
        };
        let req = TurnRequest {
            parent: Some(&binding),
            selection,
            run: run.begin_step(crate::runtime::run::RunPhase::AgentLoop)?,
            turn: &child_turn,
            agent: &agent,
            prompts: &prompt,
            features: &features,
            context: ctx,
            canonical: &parts,
            model_parts: parts.clone(),
            review: None,
            work: None,
            lease: None,
        };
        self.control.hold_child(&budget);
        let deadline = tokio::time::sleep(Duration::from_millis(budget.duration_ms));
        tokio::pin!(deadline);
        let execution = host.execute(req);
        tokio::pin!(execution);
        let result = tokio::select! { result=&mut execution=>result, _=&mut deadline=>{child_turn.abort();execution.await},_=stop.cancelled()=>{child_turn.abort();execution.await} };
        let attempt = host.ledger().current(&run_id)?;
        // Unknown receipts keep the original reservation and the parent effect open.
        if let Some(attempt) = &attempt {
            if attempt.phase.is_terminal() {
                let observed = host.ledger().observed_model_usage(attempt)?;
                let unknown = observed.is_none();
                if let Some((calls, usage)) = observed {
                    host.ledger().record_event(&bound.key,&format!("child-{run_id}-usage"),"child_usage",json!({"child_run_id":run_id,"model_calls":if external{None}else{Some(calls)},"usage":usage,"released":true}))?;
                    self.control.settle_child(&budget, calls, usage);
                }
                if !external && unknown {
                    host.ledger().record_event(
                        &bound.key,
                        &format!("child-{run_id}-unconfirmed"),
                        "child_usage_unconfirmed",
                        json!({"child_run_id":run_id,"retained":budget}),
                    )?;
                    self.control.stop_if_budget_uncertain();
                }
                drop(run);
                host.ledger()
                    .replay_one(&host.store, &engine, &parent.coordinator, attempt)
                    .await?;
            }
        } else {
            self.control.settle_child(&budget, 0, TokenUsage::default());
            run.fail("child admission failed before dispatch").await?;
        }
        if let Err(error) = result {
            if attempt.as_ref().is_none_or(|a| a.phase.is_terminal()) {
                return Ok(DerivedToolOutput {
                    value: json!({"status":"failed","childRunId":run_id,"error":error.to_string()}),
                    sources: vec![parent.user.pin.clone()],
                });
            }
            return Err(error);
        }
        child_report(&host, &run_id).await
    }
}
impl AttemptCoordinator {
    pub(crate) fn stop_tasks(&self) {
        self.shutdown.cancel();
        self.tasks.close();
    }
    pub(crate) async fn join_tasks(&self) {
        self.tasks.wait().await;
    }
}

async fn child_report(host: &AttemptCoordinator, run_id: &str) -> Result<DerivedToolOutput> {
    let a = host
        .ledger()
        .current(run_id)?
        .context("child already reserved; dispatch not confirmed")?;
    ensure!(
        a.phase == AttemptPhase::Settled,
        "child review is {:?}",
        a.phase
    );
    let artifact = a
        .artifacts
        .iter()
        .find(|f| f.id == "answer")
        .context("child result artifact missing")?;

    let ctx = host
        .context
        .get()
        .and_then(Weak::upgrade)
        .context("context closed")?;
    let turn = host
        .store
        .get_conversation_turn(&a.session_id, run_id)
        .await?
        .context("child projection missing")?;
    let mut sources: Vec<mmdb::context::RecordPin> =
        serde_json::from_value(a.scope["sources"].clone())?;
    if let Some(pin) = turn.items.iter().rev().find_map(|i| {
        if matches!(
            i.content,
            crate::runtime::conversation::ConversationItemContent::AssistantMessage { .. }
        ) {
            i.source.clone()
        } else {
            None
        }
    }) {
        if !sources.contains(&pin) {
            sources.push(pin);
        }
    }
    let validation = sources.clone();
    let ledger = host.ledger().clone();
    let output_ref = artifact.clone();
    let text = ctx
        .call(
            ctx.access(None, mmdb::native_memory::Actor::System),
            move |store| {
                let _sources = store.validate_current_guard(&validation, None, None)?;
                Ok(ledger.read_artifact(&output_ref))
            },
        )
        .await??;
    Ok(DerivedToolOutput {
        value: json!({"status":"ok","output":text,"childRunId":run_id,"parentRunId":a.scope["parent"]["key"]["run_id"],"artifact":artifact}),
        sources,
    })
}
