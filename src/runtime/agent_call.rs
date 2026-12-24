//! The one way a turn reaches the harness: an agent call. A chat turn and a
//! Work round run as calls in the session their caller owns; a child call
//! (a tool's `delegate`, a graph's agent node) runs in a session of its
//! own, made for the call. The call runs the turn's harness attempts and
//! closes the turn.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};

use crate::agent::core::AgentTurn;
use crate::agent::prompt::PromptRequest;
use crate::agent::types::AgentRunBudget;
use crate::features::{FeatureSnapshot, KNOWLEDGE_MEMORY, ORCHESTRATION_DELEGATE};
use crate::harness::ledger::{
    AttemptLedger, AttemptPhase, AttemptRecord, AttemptReport, ControlAction, ControlCommand, ControlStatus, Spend,
};
use crate::llm::types::ChatContentPart;
use crate::runtime::chat_runtime::{now_u64, SessionAgent, SessionRuntime};
use crate::runtime::context::ContextCoordinator;
use crate::runtime::conversation::{ConversationEvent, ConversationStatus, ConversationTurnRecord};
use crate::runtime::run::{RunContext, RunEngine, RunGuard, RunKind, RunPhase, RunRecord, RunStatus};
use miumiu_contracts::harness::{AttemptKey, ChildCall};
use miumiu_contracts::permission::EffectiveMode;
use mmdb::context::RecordPin;
use tokio_util::sync::CancellationToken;

/// One agent call: a task run as harness attempts in a session's turn.
pub(crate) struct AgentCall<'a> {
    pub session: CallSession<'a>,
    pub selection: crate::harness::HarnessSelection,
    /// What the model is asked.
    pub task: Vec<ChatContentPart>,
    /// The Work round the call runs; none for a chat turn or a child call.
    pub round: Option<RoundSpec>,
}

/// The session a call runs in.
pub(crate) enum CallSession<'a> {
    /// A turn of a session its caller owns, a chat turn or a Work round, in
    /// the run the caller began there.
    Owned(OwnedTurn<'a>),
    /// A session of the call's own, made for the call under the attempt
    /// that makes it: a child call.
    Child(ChildRequest),
}

/// What the caller that owns a session's turn set up before the call.
pub(crate) struct OwnedTurn<'a> {
    pub session: &'a SessionAgent,
    pub run: RunGuard,
    /// The turn its watchers subscribed to and its caller cancels.
    pub turn: &'a AgentTurn,
    /// The turn's view as first presented.
    pub initial_turn: ConversationTurnRecord,
    /// The words the turn records; a chat turn's model may be asked more.
    pub canonical_user_parts: Vec<ChatContentPart>,
    pub human_input: Option<crate::runtime::chat_requests::HumanInputReceipt>,
    pub route_decision: Option<miumiu_contracts::topic::TopicRouteDecision>,
}

/// A child call beyond its task: which call of which attempt it is, and how
/// the child runs.
pub(crate) struct ChildRequest {
    /// The call's id under its parent's run, the same each time the same
    /// call is made: a tool call's id. With the parent's run it names the
    /// child (`ChildCall::of`).
    pub key: String,
    pub parent: CallParent,
    /// The system prompt the child runs under.
    pub instructions: String,
    /// What the child's opening record depends on: the parent's record of
    /// the call.
    pub sources: Vec<RecordPin>,
}

/// The attempt that makes a child call, as far as the child depends on it.
pub(crate) struct CallParent {
    pub run: RunContext,
    /// The attempt itself, which waits for the call, so the child's
    /// attempts work beside its workspace lease; none when no attempt makes
    /// the call.
    pub attempt: Option<AttemptKey>,
    /// The mode it runs at, which the child runs within.
    pub mode: EffectiveMode,
    /// The features it runs with; the child gets them less delegation, so
    /// it cannot delegate in turn. A Work step runs with its lease's
    /// instead (see `round`).
    pub features: Arc<FeatureSnapshot>,
    /// The workspace it runs in, which the child runs in too.
    pub workspace: Option<PathBuf>,
    /// What the child may spend: what the parent has left of its limits,
    /// less the model call it keeps for its closing response. The child runs
    /// within it and within the configured run budget.
    pub budget: AgentRunBudget,
    /// The parent's own stop, cancelled once the parent stops: the child
    /// stops then too.
    pub stop: CancellationToken,
    /// The round the call runs a graph node of, holding the graph's lease:
    /// the child runs under that lease re-identified for its own run
    /// (`ExecutionHandle::for_node_call`), so its model calls and tools
    /// are its Work's. None for a call that runs no Work graph's node.
    pub round: Option<crate::harness::round::RoundStep>,
}

/// How an agent call ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentCallOutcome {
    /// The session and run the call ran in.
    pub session: String,
    pub run: String,
    pub status: CallStatus,
    /// A child call's answer when it completed, why it did not otherwise.
    /// An owned turn's answer is in its turn.
    pub text: Option<String>,
    /// What a child call's run spent, its model calls and tokens, each
    /// unknown where its attempts could not tell; zero for an owned turn,
    /// whose caller reads its run instead.
    pub spend: Spend,
    /// How many effects a child call's attempts completed: each passed the
    /// gate and ran to a receipt, however it ended. A child that ended
    /// without completing may so have changed something. Zero for an owned
    /// turn.
    pub completed_effects: u64,
    /// Why routing ran no harness for a child call, when it ran none: the
    /// reason its blocked routing decision gives (`RoutingDecision::reason`,
    /// such as `UNKNOWN_PROFILE` or `MODE_REFUSED`); none once any attempt
    /// ran it, and for an owned turn.
    pub refused: Option<String>,
}

impl AgentCallOutcome {
    /// What the call a child call was made for gets back of it: how it
    /// ended, its answer or why it has none, and where it ran (the
    /// delegate tool's output).
    pub(crate) fn returned(&self) -> serde_json::Value {
        serde_json::json!({
            "status": self.status,
            "output": self.text.as_deref().unwrap_or("(no output)"),
            "childSession": self.session,
            "childRunId": self.run,
        })
    }
}

/// How a call's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CallStatus {
    Completed,
    Failed,
    Cancelled,
    /// The daemon stopped while it ran, before anything of it was in doubt.
    Interrupted,
    /// What it did is in doubt: its attempt waits for reconciliation.
    EffectUnknown,
}

/// A child call that never began its run: nothing of it ran.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct CallNotStarted(#[source] anyhow::Error);

/// What the stores keep of the child calls made: how each ended, read the
/// same for a call made again and at startup, before the session runtime
/// exists.
pub struct CallRecords<'a> {
    pub(crate) ledger: &'a AttemptLedger,
    pub(crate) runs: &'a RunEngine,
}

impl CallRecords<'_> {
    /// How the child call `child` ended, from what it left: its attempt's
    /// phase, or its run's status when it dispatched none (its admission
    /// was blocked, say), with what its run spent and the effects its
    /// attempts completed. Errs while it still runs.
    pub(crate) fn outcome(&self, child: &ChildCall) -> anyhow::Result<AgentCallOutcome> {
        let run = self
            .runs
            .get_run(&child.run)?
            .ok_or_else(|| anyhow::anyhow!("child run '{}' has no record", child.run))?;
        let head = self.ledger.snapshot(&child.run)?;
        let attempt = head.as_ref().and_then(|head| head.current.clone());
        let error = || {
            attempt
                .as_ref()
                .and_then(|a| a.report.as_ref())
                .and_then(|r| r.error.clone())
                .or_else(|| run.error.clone())
        };
        let (status, text) = match &attempt {
            Some(a) if a.phase == AttemptPhase::NeedsReconciliation || (a.phase.is_terminal() && a.handoff.is_some()) => {
                (CallStatus::EffectUnknown, error())
            }
            Some(a) if a.phase == AttemptPhase::Settled => {
                let answer = a
                    .report
                    .as_ref()
                    .and_then(|r| r.artifact.as_ref())
                    .or_else(|| a.artifacts.iter().find(|pin| pin.id == "answer"));
                (CallStatus::Completed, answer.map(|pin| self.ledger.read_artifact(pin)).transpose()?)
            }
            Some(a) if a.phase == AttemptPhase::Failed => (CallStatus::Failed, error()),
            Some(a) if a.phase == AttemptPhase::Cancelled => (CallStatus::Cancelled, error()),
            Some(a) if a.phase == AttemptPhase::Interrupted => (CallStatus::Interrupted, error()),
            Some(_) => anyhow::bail!("child call '{}' is still running", child.run),
            None => match run.status {
                RunStatus::Completed => (CallStatus::Completed, None),
                RunStatus::Failed => (CallStatus::Failed, error()),
                RunStatus::Cancelled => (CallStatus::Cancelled, error()),
                RunStatus::Interrupted => (CallStatus::Interrupted, error()),
                RunStatus::Running => anyhow::bail!("child call '{}' is still running", child.run),
            },
        };
        let refused = match attempt {
            Some(_) => None,
            None => head.and_then(|head| head.blocked).map(|decision| decision.reason),
        };
        let spend = self.ledger.run_spend(&child.run)?;
        let completed_effects = self.ledger.run_completed_effects(&child.run)?;
        Ok(AgentCallOutcome { session: child.session.clone(), run: child.run.clone(), status, text, spend, completed_effects, refused })
    }

    /// What a restart finds of the child call `child` once the ledger
    /// decided alone what it could of the attempts the last process left:
    /// a run with no attempt never ran, nor did one whose only attempt is
    /// decided and known never to have started
    /// (`AttemptReport::never_started`; a decided attempt taken over from
    /// another ran, through its predecessor); one decided otherwise ended
    /// as it did; any other is in doubt. An attempt outside the daemon left
    /// in reconciliation stays in doubt even when it never got past
    /// dispatch, since its driver may have begun; once its owner reconciles
    /// it, it ended as the owner says.
    pub(crate) fn at_restart(&self, child: &ChildCall) -> anyhow::Result<CallAtRestart> {
        let Some(attempt) = self.ledger.current(&child.run)? else {
            return Ok(CallAtRestart::NeverRan);
        };
        if !attempt.phase.is_terminal() || attempt.handoff.is_some() {
            return Ok(CallAtRestart::InDoubt);
        }
        if attempt.previous.is_none() && attempt.report.as_ref().is_some_and(AttemptReport::never_started) {
            return Ok(CallAtRestart::NeverRan);
        }
        Ok(CallAtRestart::Ended(self.outcome(child)?))
    }

    /// How each action `attempt` awaits was ended by its agent call, when
    /// every one of them made a call that is in doubt no more; none while
    /// one makes no call or its call is in doubt.
    fn ended_calls(&self, attempt: &AttemptRecord) -> anyhow::Result<Option<Vec<CallEnd>>> {
        if attempt.handoff.is_some() || attempt.pending_actions.is_empty() {
            return Ok(None);
        }
        let mut ends = Vec::with_capacity(attempt.pending_actions.len());
        for action in &attempt.pending_actions {
            let Some(child) = self.ledger.action_child(&attempt.key, action)? else { return Ok(None) };
            let Some(end) = CallEnd::of(action, &child, self.at_restart(&child)?) else { return Ok(None) };
            ends.push(end);
        }
        Ok(Some(ends))
    }

    /// Reconciles `attempt` from how its calls ended
    /// (`reconcile_parents_of_ended_calls`); whether it did.
    async fn reconcile_parent(&self, context: &ContextCoordinator, attempt: &AttemptRecord) -> anyhow::Result<bool> {
        let Some(ends) = self.ended_calls(attempt)? else { return Ok(false) };
        for end in &ends {
            if self.ledger.child_charge(&attempt.key, &end.action)?.is_none() {
                self.ledger.record_child_spend(&attempt.key, &end.action, end.spend)?;
            }
            let (result, error) = (end.result.clone(), end.error.clone());
            context.record_call_result(&attempt.session_id, &attempt.key.run_id, &end.action, end.outcome, result, error).await?;
        }
        let reconcile = ControlAction::Reconcile {
            outcome: AttemptPhase::Interrupted,
            evidence: CallEnd::evidence(&ends),
            actor: "recovery".into(),
        };
        let command = ControlCommand {
            command_id: format!("recovery-{}", attempt.key.attempt_id),
            control_revision: attempt.control_revision,
            action: reconcile,
        };
        Ok(self.ledger.control(&attempt.key, &command)?.status == ControlStatus::Accepted)
    }
}

/// What a restart finds of a child call (`CallRecords::at_restart`).
pub(crate) enum CallAtRestart {
    /// It did nothing.
    NeverRan,
    /// Its attempt is decided, with nothing of it in doubt.
    Ended(AgentCallOutcome),
    /// What it did is in doubt: its attempt awaits reconciliation or a
    /// handoff.
    InDoubt,
}

impl CallAtRestart {
    /// The call as its caller would have got it back, once it is in doubt
    /// no more: its outcome, or `CallNotStarted` when it never ran.
    pub(crate) fn called(self) -> Option<anyhow::Result<AgentCallOutcome>> {
        match self {
            Self::NeverRan => Some(Err(CallNotStarted(anyhow::anyhow!("the agent call never began before the daemon restarted")).into())),
            Self::Ended(outcome) => Some(Ok(outcome)),
            Self::InDoubt => None,
        }
    }
}

/// What an action that made a child call learns of it after a restart, once
/// the call is in doubt no more: what the call spent, the result the
/// action's turn records for it, and how the reconciliation names its end.
struct CallEnd {
    action: String,
    spend: Spend,
    outcome: crate::tools::types::ToolOutcome,
    result: String,
    error: Option<String>,
    evidence: String,
}

impl CallEnd {
    /// How the action `action`, which made the call `child`, ends by what a
    /// restart found of the call: with no effect when the call never ran,
    /// with what the call returns to its caller once it ended; none while
    /// it is in doubt.
    fn of(action: &str, child: &ChildCall, found: CallAtRestart) -> Option<Self> {
        use crate::tools::types::ToolOutcome;
        match found {
            CallAtRestart::InDoubt => None,
            CallAtRestart::NeverRan => Some(Self {
                action: action.into(),
                spend: Spend::zero(),
                outcome: ToolOutcome::FailedNoEffect,
                result: serde_json::Value::Null.to_string(),
                error: Some("the agent call never began before the daemon restarted, so it had no effect".into()),
                evidence: format!("{action}: child run {} never ran", child.run),
            }),
            CallAtRestart::Ended(outcome) => {
                let returned = outcome.returned();
                Some(Self {
                    action: action.into(),
                    spend: outcome.spend,
                    outcome: ToolOutcome::Succeeded,
                    evidence: format!("{action}: child run {} ended {}", outcome.run, returned["status"].as_str().unwrap_or("?")),
                    result: returned.to_string(),
                    error: None,
                })
            }
        }
    }

    /// The reconciliation's evidence: how each call ended, cut to what the
    /// ledger keeps of evidence.
    fn evidence(ends: &[Self]) -> String {
        let lines: Vec<&str> = ends.iter().map(|end| end.evidence.as_str()).collect();
        let mut evidence = format!("its agent calls are in doubt no more after a restart: {}", lines.join("; "));
        let mut end = evidence.len().min(crate::harness::ledger::MAX_EVIDENCE_BYTES);
        while !evidence.is_char_boundary(end) {
            end -= 1;
        }
        evidence.truncate(end);
        evidence
    }
}

/// The startup's second pass (H-line §4.7), after the ledger decided what
/// it could alone and before the decided outcomes are replayed: an attempt
/// left in doubt only by the agent calls its actions made is in doubt no
/// more once each of those calls ended or never ran. Each call is charged
/// to the attempt with what it spent, its end becomes its action's result
/// in the attempt's turn, and the attempt ends Interrupted, reconciled by
/// `recovery` on that evidence; the replay and the open-turn walk then
/// close its turn. The results go into the turn before the ledger decides:
/// decided first, a start cut off in between would leave the walk to stamp
/// the calls EffectUnknown. An attempt one of whose calls is still in
/// doubt, or that awaits any other action, waits for the owner as before,
/// and so does one this pass fails to settle: the error is logged and the
/// start goes on. Returns how many attempts it reconciled.
pub(crate) async fn reconcile_parents_of_ended_calls(
    ledger: &AttemptLedger,
    runs: &RunEngine,
    context: &ContextCoordinator,
) -> anyhow::Result<usize> {
    let records = CallRecords { ledger, runs };
    let mut reconciled = 0;
    for attempt in ledger.awaiting_reconciliation()? {
        match records.reconcile_parent(context, &attempt).await {
            Ok(true) => reconciled += 1,
            Ok(false) => {}
            Err(error) => tracing::warn!(
                attempt_id = %attempt.key.attempt_id,
                %error,
                "an attempt whose agent calls are in doubt no more still awaits reconciliation"
            ),
        }
    }
    Ok(reconciled)
}

/// How a tool makes agent calls: through the session runtime, which is
/// built after the tools are registered and bound here then.
#[derive(Clone, Default)]
pub struct AgentCalls(Arc<OnceLock<Weak<SessionRuntime>>>);

impl AgentCalls {
    pub fn bind(&self, runtime: &Arc<SessionRuntime>) {
        let _ = self.0.set(Arc::downgrade(runtime));
    }

    pub(crate) async fn call(&self, call: AgentCall<'_>) -> anyhow::Result<AgentCallOutcome> {
        let runtime = self
            .0
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| CallNotStarted(anyhow::anyhow!("the session runtime has stopped")))?;
        runtime.run_agent_call(call).await
    }
}

/// A Work round's call: the round's admitted input and the owner the harness
/// asks about the round's attempts.
pub(crate) struct RoundSpec {
    pub input: crate::runtime::execution::ExecutionInput,
    pub owner: Box<dyn crate::harness::round::RoundOwner>,
}

struct TurnExecutionState {
    /// The turn's view to close with: the turn as first presented until the
    /// harness hands back its projection.
    recorded_turn: Option<ConversationTurnRecord>,
    terminal_event: Option<ConversationEvent>,
}

struct TurnExecutionInput {
    selection: crate::harness::HarnessSelection,
    opening: Opening,
    model_parts: Vec<ChatContentPart>,
    canonical_user_parts: Vec<ChatContentPart>,
    initial_turn: ConversationTurnRecord,
}

/// How a call's turn opens, which decides the workspace it runs in, the
/// window it restores, the record that opens it and what its model sees
/// ahead of the task.
enum Opening {
    /// A chat turn: in its topic's workspace and window, answering the human
    /// input it was admitted on, with the chat prefixes and recalled memories.
    Chat {
        human_input: Option<crate::runtime::chat_requests::HumanInputReceipt>,
        route_decision: Option<miumiu_contracts::topic::TopicRouteDecision>,
    },
    /// A Work round, opened on its admitted input in the round's own window.
    Round(RoundSpec),
    /// A child call: in its parent's workspace and within its parent's mode,
    /// in its own fresh session, its task sourced from `sources`.
    Child { workspace: Option<PathBuf>, parent: crate::harness::TurnParent, sources: Vec<RecordPin> },
}

impl SessionRuntime {
    /// Runs `call` as its session's turn, through `AttemptCoordinator::execute`
    /// (this is its only caller), then finalizes the run and closes the turn.
    ///
    /// An owned turn's caller ends the input it admitted by how the turn
    /// ended, so an owned turn that did not complete is an error, as is one
    /// whose attempt waits for reconciliation. A child call's run is its own:
    /// its outcome says how it ended, including in doubt, and it errs only
    /// when it could not run (`CallNotStarted` when it never began) or its
    /// outcome cannot be read. A child call already made for the same key
    /// is not made again: its recorded outcome comes back.
    pub(crate) async fn run_agent_call(&self, call: AgentCall<'_>) -> anyhow::Result<AgentCallOutcome> {
        let AgentCall { session, selection, task, round } = call;
        let owned = match session {
            CallSession::Owned(owned) => owned,
            CallSession::Child(mut request) => {
                anyhow::ensure!(round.is_none(), "a child call runs no Work round");
                let runtime = self
                    .me()
                    .ok_or_else(|| CallNotStarted(anyhow::anyhow!("the session runtime has stopped")))?;
                // The child stops with its parent, and once its caller stops
                // waiting for it; on a task of its own, it ends its run and
                // turn even then.
                request.parent.stop = request.parent.stop.child_token();
                let _stop_unawaited = request.parent.stop.clone().drop_guard();
                // A Work step's child still counts as its round's work, so
                // the round's quiescence waits for it.
                let child = crate::runtime::blocking::inherit_round(runtime.run_child(request, selection, task));
                return tokio::spawn(child).await?;
            }
        };
        let OwnedTurn {
            session,
            mut run,
            turn: agent_turn,
            initial_turn,
            canonical_user_parts,
            human_input,
            route_decision,
        } = owned;
        let turn_id = run.context().run_id.clone();
        let mut execution_state = TurnExecutionState {
            recorded_turn: Some(initial_turn.clone()),
            terminal_event: None,
        };
        let opening = match round {
            Some(round) => Opening::Round(round),
            None => Opening::Chat { human_input, route_decision },
        };
        let input = TurnExecutionInput {
            selection,
            opening,
            model_parts: task,
            canonical_user_parts,
            initial_turn,
        };
        let execution = self
            .execute_turn(session, &mut run, input, agent_turn, &mut execution_state)
            .await;
        let attempt = self.harness.ledger().current(&turn_id)?;
        if attempt.as_ref().is_some_and(|a| !a.phase.is_terminal() || a.handoff.is_some()) {
            anyhow::bail!("needs_reconciliation: {turn_id}");
        }
        let ended = self
            .end_call(session, run, agent_turn, execution, attempt.as_ref(), &mut execution_state)
            .await;
        if let Some(attempt) = &attempt {
            // An outcome this call could not bring into its turn goes to the
            // projection retry, which ends the turn; one it brought is no
            // longer owed, and nothing is handed.
            self.harness.retry_projection(&attempt.key);
        }
        ended?;
        Ok(AgentCallOutcome {
            session: session.session_id.clone(),
            run: turn_id,
            status: CallStatus::Completed,
            text: None,
            spend: Spend::zero(),
            completed_effects: 0,
            refused: None,
        })
    }

    /// Makes the child call `request` asks for, in its child session under
    /// its parent, unless the call was made already.
    async fn run_child(
        self: Arc<Self>,
        request: ChildRequest,
        selection: crate::harness::HarnessSelection,
        task: Vec<ChatContentPart>,
    ) -> anyhow::Result<AgentCallOutcome> {
        let ChildRequest { key, parent, instructions, sources } = request;
        let child = ChildCall::of(&parent.run.run_id, &key);
        if self.run_engine.get_run(&child.run)?.is_some() {
            return self.child_outcome(&child);
        }
        let Some((session, mut run, step)) = self
            .begin_child(&parent, &key, instructions)
            .await
            .map_err(CallNotStarted)?
        else {
            // Another call with the same key began the run since the check
            // above: the run is that call's, and while it runs its outcome
            // errs, so what this call did is unknown, not nothing.
            return self.child_outcome(&child);
        };
        let stop = parent.stop.clone();
        let agent_turn = session.agent.new_turn();
        let initial_turn = ConversationTurnRecord::new(
            &child.session,
            &child.run,
            RunKind::Subagent,
            crate::llm::types::content_parts_text(&task),
        );
        let mut execution_state = TurnExecutionState {
            recorded_turn: Some(initial_turn.clone()),
            terminal_event: None,
        };
        // The root the owner sees the child's requests in, as the approvals
        // view finds it.
        let root_session = self.store.root_session(&child.session);
        let input = TurnExecutionInput {
            selection,
            opening: Opening::Child {
                workspace: parent.workspace,
                parent: crate::harness::TurnParent { mode: parent.mode, attempt: parent.attempt, root_session, round: step },
                sources,
            },
            model_parts: task.clone(),
            canonical_user_parts: task,
            initial_turn,
        };
        let execution = {
            let mut turn = Box::pin(self.execute_turn(&session, &mut run, input, &agent_turn, &mut execution_state));
            tokio::select! {
                biased;
                execution = &mut turn => execution,
                () = stop.cancelled() => {
                    // The parent stopped: the child's turn is aborted, so the
                    // host cancels its attempt (`should_stop`) and the turn
                    // ends as its attempt does.
                    agent_turn.abort();
                    turn.await
                }
            }
        };
        let attempt = self.harness.ledger().current(&child.run)?;
        // An attempt in doubt keeps its run and turn open for whoever
        // reconciles it, as an owned turn's does.
        let ended = match &attempt {
            Some(a) if !a.phase.is_terminal() || a.handoff.is_some() => Ok(()),
            _ => {
                let ended = self
                    .end_call(&session, run, &agent_turn, execution, attempt.as_ref(), &mut execution_state)
                    .await;
                if let Some(attempt) = &attempt {
                    self.harness.retry_projection(&attempt.key);
                }
                ended
            }
        };
        // The child's own failure is its outcome; an error that kept its end
        // from being recorded matters only when the outcome cannot be read.
        self.child_outcome(&child).map_err(|unread| match ended {
            Err(error) => error.context(format!("the end of child call '{}' is unknown: {unread}", child.run)),
            Ok(()) => unread,
        })
    }

    /// The child session of the call `key` of `parent`, holding a fresh
    /// agent with `parent`'s features less delegation (a Work step's: its
    /// lease's, under that lease re-identified for the call's run), and the
    /// call's run begun there, with the round step the call runs under when
    /// it is a Work graph's node; `None` when another call began that run
    /// first.
    async fn begin_child(
        &self,
        parent: &CallParent,
        key: &str,
        instructions: String,
    ) -> anyhow::Result<Option<(SessionAgent, RunGuard, Option<crate::harness::round::RoundStep>)>> {
        let child = self.store.child_session(&parent.run.session_id, &parent.run.run_id, key)?;
        let features = match &parent.round {
            // A Work step runs with its lease's features, as an agent loop
            // under a lease must; the lease grants no tool that delegates.
            Some(round) => round.lease.features().clone(),
            None => {
                let kept: Vec<&str> = parent
                    .features
                    .grants
                    .keys()
                    .map(|feature| feature.as_str())
                    .filter(|feature| *feature != ORCHESTRATION_DELEGATE)
                    .collect();
                Arc::new(parent.features.attenuate("child", &kept)?)
            }
        };
        let context = parent.run.in_child_session(&child.session, &child.run, &features);
        let step = parent
            .round
            .as_ref()
            .map(|round| -> anyhow::Result<_> {
                let lease = round.lease.for_node_call(context.clone())?;
                Ok(crate::harness::round::RoundStep { lease, standing_shell: round.standing_shell })
            })
            .transpose()?;
        let lease = step.as_ref().map(|step| step.lease.clone());
        let agent = self.builder.build_child(&child.session, features.clone(), instructions, &parent.budget, lease);
        let session = self.session_agent(None, &child.session, Arc::new(agent), features.clone());
        let run = self.run_engine.begin_child(context).await?;
        Ok(run.map(|run| (session, run, step)))
    }

    /// How the child call `child` ended (`CallRecords::outcome`).
    fn child_outcome(&self, child: &ChildCall) -> anyhow::Result<AgentCallOutcome> {
        CallRecords { ledger: self.harness.ledger(), runs: &self.run_engine }.outcome(child)
    }

    /// Ends the call once its attempt, if any, is decided: finalizes the run,
    /// closes the turn with the run's outcome, acknowledges the attempt's
    /// projection and tells the turn's watchers. A settled attempt whose turn
    /// failed after it settled (its answer could not be projected, say) ends
    /// nothing here.
    async fn end_call(
        &self,
        session: &SessionAgent,
        mut run: RunGuard,
        agent_turn: &AgentTurn,
        execution: anyhow::Result<()>,
        attempt: Option<&crate::harness::ledger::AttemptRecord>,
        execution_state: &mut TurnExecutionState,
    ) -> anyhow::Result<()> {
        let turn_id = run.context().run_id.clone();
        if execution.is_err() && attempt.is_some_and(|a| a.phase == crate::harness::ledger::AttemptPhase::Settled) {
            return execution;
        }
        let execution_error = execution.err();
        let finalization = match execution_error.as_ref() {
            None => run.complete().await,
            Some(error) => {
                run.fail(stop_cause(agent_turn, attempt, error), &error.to_string()).await
            }
        };
        let durable_run = self
            .run_engine
            .get_run(&turn_id)?
            .ok_or_else(|| anyhow::anyhow!("terminal run '{turn_id}' is not durable"))?;
        let terminal_event = self
            .commit_terminal_turn(session, &durable_run, execution_state)
            .await?;
        if let Some(attempt) = attempt {
            if finalization.is_ok() && attempt.work.is_none() {
                self.harness.ledger().ack_projection(&attempt.key)?;
            }
        }
        let _ = session.conversation_tx.send(terminal_event);
        match (execution_error, finalization.err()) {
            (None, None) => Ok(()),
            (Some(e), None) | (None, Some(e)) => Err(e),
            (Some(e), Some(fe)) => Err(anyhow::anyhow!("{e}; additionally failed to finalize run: {fe}")),
        }
    }

    async fn execute_turn(
        &self,
        session: &SessionAgent,
        run: &mut RunGuard,
        input: TurnExecutionInput,
        agent_turn: &AgentTurn,
        execution: &mut TurnExecutionState,
    ) -> anyhow::Result<()> {
        let TurnExecutionInput { selection, opening, model_parts, canonical_user_parts, initial_turn } = input;
        let chat_workspace_root = match &opening {
            Opening::Chat { .. } => self.effective_workspace(&session.session_id, run.context().topic_id)?,
            Opening::Round(_) => None,
            Opening::Child { workspace, .. } => workspace.clone(),
        };
        run.begin_step(RunPhase::Prepare)?;
        ensure_turn_not_aborted(agent_turn)?;
        let (history, epoch) = match &opening {
            Opening::Round(_) => self.context.restore_before_execution(run.context()).await?,
            Opening::Chat { route_decision, .. } if run.context().topic_id.is_some() => {
                self.context
                    .restore_turn_window_with_topic(run.context(), route_decision.as_ref())
                    .await?
            }
            Opening::Chat { .. } | Opening::Child { .. } => {
                self.context.restore_window_at_epoch(&session.session_id).await?
            }
        };
        session.agent.restore_model_window(history).await;
        let (round, context, human_input) = match &opening {
            Opening::Round(spec) => {
                let lease = session
                    .execution
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("work scope is missing"))?
                    .handle();
                let context = self
                    .context
                    .begin_execution(&spec.input, &lease, initial_turn, Some(session.conversation_tx.clone()))
                    .await?;
                let round = crate::harness::round::Round { owner: spec.owner.as_ref(), input: &spec.input, lease };
                (Some(round), context, None)
            }
            Opening::Chat { human_input, route_decision } => {
                let context = self
                    .context
                    .begin_turn(
                        run.context().clone(),
                        canonical_user_parts.clone(),
                        initial_turn,
                        Some(session.conversation_tx.clone()),
                    )
                    .await?;
                context.set_route_decision(route_decision.clone());
                (None, context, human_input.as_ref())
            }
            Opening::Child { sources, .. } => {
                let context = self
                    .context
                    .begin_child_turn(run.context().clone(), canonical_user_parts.clone(), initial_turn, sources.clone())
                    .await?;
                (None, context, None)
            }
        };
        context.window_epoch.store(epoch, std::sync::atomic::Ordering::SeqCst);
        let _human_lease = human_input
            .map(|receipt| {
                context.authorize_user(
                    receipt,
                    session.feature_scope(),
                    agent_turn.abort_handle(),
                    session.feature_snapshot.as_ref().clone(),
                )
            })
            .transpose()?;
        ensure_turn_not_aborted(agent_turn)?;
        run.complete_step()?;

        let model_context = run.begin_step(RunPhase::AgentLoop)?;
        let chat = matches!(opening, Opening::Chat { .. });
        let parent = match &opening {
            Opening::Child { parent, .. } => Some(parent.clone()),
            Opening::Chat { .. } | Opening::Round(_) => None,
        };
        let prefixes = if chat { self.chat_prefixes(session, &model_context) } else { Vec::new() };
        let result = self
            .harness
            .execute(crate::harness::TurnRequest {
                selection,
                chat_workspace_root,
                run: model_context,
                turn: agent_turn,
                agent: &session.agent,
                context: context.clone(),
                canonical: &canonical_user_parts,
                model_parts,
                prefixes,
                recall_memory: chat && session.feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY),
                round,
                parent,
            })
            .await;
        let (turn, terminal) = context.projected_turn().await;
        execution.recorded_turn = Some(match &result {
            Ok(Some(external)) => {
                session
                    .agent
                    .restore_model_window(self.context.restore_window(&session.session_id).await?)
                    .await;
                external.clone()
            }
            _ => turn,
        });
        execution.terminal_event = terminal;
        match &result {
            Ok(_) => run.complete_step()?,
            Err(error) => {
                let attempt = self.harness.ledger().current(&run.context().run_id)?;
                run.fail_step(stop_cause(agent_turn, attempt.as_ref(), error), &error.to_string())?
            }
        }
        run.begin_step(RunPhase::Commit)?;
        if self.store.is_chat_session(&session.session_id)? {
            self.store.record_chat_activity(&session.session_id).await?;
        }
        run.complete_step()?;
        result?;
        self.metrics.inc_turns();
        Ok(())
    }

    /// What a chat turn's model sees ahead of the user's words: the board of
    /// the session's other topics, each linked Work tagged with the version
    /// this session was shown, then the prompt runtime's ephemeral parts.
    fn chat_prefixes(&self, session: &SessionAgent, run: &RunContext) -> Vec<ChatContentPart> {
        let prompt = self.prompts.render(
            &session.feature_snapshot,
            &PromptRequest { session_id: run.session_id.clone(), topic_id: run.topic_id },
        );
        let board = run.topic_id.and_then(|focus| {
            #[cfg(feature = "feature-work")]
            let presented_works = self
                .work_intake
                .get()
                .map(|intake| intake.presented_work_tags(&run.session_id))
                .unwrap_or_default();
            #[cfg(not(feature = "feature-work"))]
            let presented_works = std::collections::HashMap::new();
            self.context.render_ephemeral_topics_board(&run.session_id, focus, &presented_works)
        });
        board.into_iter().chain(prompt.ephemeral).map(ChatContentPart::text).collect()
    }

    async fn commit_terminal_turn(
        &self,
        session: &SessionAgent,
        durable_run: &RunRecord,
        execution_state: &mut TurnExecutionState,
    ) -> anyhow::Result<ConversationEvent> {
        let status = match durable_run.status {
            RunStatus::Completed => ConversationStatus::Completed,
            RunStatus::Failed => ConversationStatus::Failed,
            RunStatus::Cancelled => ConversationStatus::Cancelled,
            RunStatus::Running | RunStatus::Interrupted => {
                anyhow::bail!("run '{}' has no durable terminal decision", durable_run.run_id)
            }
        };
        let mut turn = execution_state
            .recorded_turn
            .take()
            .ok_or_else(|| anyhow::anyhow!("conversation run '{}' has no view", durable_run.run_id))?;
        let (projected_completed_at, usage) = match execution_state.terminal_event.take() {
            Some(ConversationEvent::TurnCompleted { completed_at_ts, usage, .. }) => {
                (Some(completed_at_ts), usage)
            }
            _ => (None, None),
        };
        let completed_at_ts = projected_completed_at.or(durable_run.completed_at_ts).unwrap_or_else(now_u64);
        let terminal_error = match status {
            ConversationStatus::Completed => None,
            ConversationStatus::Failed | ConversationStatus::Cancelled => durable_run
                .error
                .clone()
                .or_else(|| Some("turn terminated".to_string())),
            ConversationStatus::Running | ConversationStatus::Interrupted => unreachable!(),
        };
        crate::runtime::conversation::finish_turn(&mut turn, status, completed_at_ts, terminal_error.clone());
        if let Some(topic_id) = turn.topic_id.or(durable_run.topic_id) {
            turn.topic_id = Some(topic_id);
            let item_ids: Vec<String> = turn.items.iter().map(|i| i.item_id.clone()).collect();
            let _ = self.topics.bind_items(&session.session_id, &item_ids, topic_id);
        }
        let outcome = crate::runtime::context::turn_outcome(
            status,
            terminal_error.as_deref(),
            usage.as_ref(),
            turn.elapsed_ms,
        )?;
        // A non-chat turn's final view is its presentation; a chat turn projects
        // from its records.
        let presentation = (turn.run_kind != RunKind::Chat).then_some(&turn);
        self.context
            .close_turn(&durable_run.context(), outcome, presentation)
            .await?;
        Ok(ConversationEvent::TurnCompleted {
            session_id: session.session_id.clone(),
            run_id: durable_run.run_id.clone(),
            status,
            completed_at_ts,
            error: terminal_error,
            usage,
        })
    }
}

/// A turn is cancelled when its caller aborted it, the agent loop stopped on a
/// cancellation, or its harness attempt ended cancelled; every other error fails it.
fn stop_cause(
    turn: &AgentTurn,
    attempt: Option<&crate::harness::ledger::AttemptRecord>,
    error: &anyhow::Error,
) -> crate::runtime::run::StopCause {
    use crate::llm::providers::agent_loop::ControlledStop;
    let loop_cancelled = error
        .chain()
        .any(|cause| cause.downcast_ref::<ControlledStop>() == Some(&ControlledStop::Cancelled));
    let attempt_cancelled =
        attempt.is_some_and(|a| a.phase == crate::harness::ledger::AttemptPhase::Cancelled);
    if turn.is_aborted() || loop_cancelled || attempt_cancelled {
        crate::runtime::run::StopCause::Cancelled
    } else {
        crate::runtime::run::StopCause::Failed
    }
}

fn ensure_turn_not_aborted(turn: &AgentTurn) -> anyhow::Result<()> {
    anyhow::ensure!(!turn.is_aborted(), "aborted by caller");
    Ok(())
}
