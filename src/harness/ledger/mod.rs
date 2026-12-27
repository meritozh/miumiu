//! The dispatch commit is the last durable boundary before driver I/O. The run head
//! serializes all facts for that run, while attempt state is persisted once under `attempt/{id}`.
mod recovery;
pub(crate) use recovery::{ActionEnd, CallResult, LiveTurn, RunAttempt, TurnWithdrawn};

use super::{
    driver::ToolActivity,
    drivers::NativeBinding,
    round::{OwnerReport, RoundGuards},
    routing, RoutingDecision,
};
use anyhow::{bail, ensure, Context, Result};
use miumiu_contracts::permission::{ApprovalDecision, EffectiveMode, InteractionMode, RequestKind};
use miumiu_core::RunContext;
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

pub use miumiu_contracts::harness::AttemptKey;
use miumiu_contracts::harness::ChildCall;

const NS: &str = "runtime.harness_attempts_v1";
const VERSION: u32 = 1;
const MAX_FACT_BYTES: usize = 2 * 1024 * 1024;
const LEASE_GATE: &str = "meta/lease_revision";
/// The kind of the event that records what a native agent reported of one
/// of its tool calls.
const TOOL_CALL: &str = "external_tool_call";
/// The most events one read of a run returns.
const EVENT_PAGE: usize = 256;
/// The most a reconciliation's evidence may say.
const MAX_EVIDENCE_BYTES: usize = 8192;

/// `evidence` cut to what a reconciliation's evidence may say
/// (`MAX_EVIDENCE_BYTES`), on a character boundary.
fn bounded_evidence(mut evidence: String) -> String {
    let mut end = evidence.len().min(MAX_EVIDENCE_BYTES);
    while !evidence.is_char_boundary(end) {
        end -= 1;
    }
    evidence.truncate(end);
    evidence
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AttemptPhase {
    Dispatching,
    Running,
    Stopping,
    NeedsReconciliation,
    Settled,
    Failed,
    Cancelled,
    /// The attempt ended without an answer, and its leases are released: the daemon
    /// stopped while a builtin attempt ran with no tool effect in flight, or someone
    /// other than its owner reconciled it on evidence it recorded
    /// (`AttemptLedger::reconcile_from_ends`), which names neither an answer nor the
    /// owner's verdict.
    Interrupted,
}

impl AttemptPhase {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Settled | Self::Failed | Self::Cancelled | Self::Interrupted)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spend {
    pub calls: Option<u64>,
    pub tokens: Option<u64>,
}

impl Spend {
    pub(crate) fn zero() -> Self {
        Self {
            calls: Some(0),
            tokens: Some(0),
        }
    }

    pub(crate) fn add(&mut self, calls: Option<u64>, tokens: Option<u64>) {
        self.calls = self.calls.zip(calls).and_then(|(a, b)| a.checked_add(b));
        self.tokens = self.tokens.zip(tokens).and_then(|(a, b)| a.checked_add(b));
    }
}

/// What a restart may find of an attempt, fixed from its driver's traits and
/// mode at dispatch: startup recovery runs before any driver is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartPolicy {
    /// It ran in the daemon, so nothing of it outlives a restart.
    pub in_process: bool,
    /// Its driver can tell after a restart what became of it.
    pub observable: bool,
    pub effects: AttemptEffects,
}

/// The builtin's: in the daemon, not observable, free to change things.
impl Default for RestartPolicy {
    fn default() -> Self {
        Self { in_process: true, observable: false, effects: AttemptEffects::MayWrite }
    }
}

/// What an attempt may have changed, by the mode it was dispatched at, not by
/// what it was seen doing: a write a driver makes without asking is known
/// only once made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptEffects {
    /// It ran in plan.
    ReadOnly,
    MayWrite,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AttemptScope {
    pub run: Option<RunContext>,
    /// The attempt whose agent call the attempt runs for, if any: it waits
    /// for the call, so the attempt works beside its workspace lease.
    pub parent: Option<AttemptKey>,
    /// The session at the top of the attempt's chain of child sessions,
    /// where the owner answers its requests; none when the attempt runs in
    /// no child session. Read it through `AttemptRecord::root_session`.
    pub root_session: Option<String>,
    /// The mode the attempt runs at; a successor runs at no wider one.
    pub mode: EffectiveMode,
    pub restart: RestartPolicy,
    /// No daemon meter counts the attempt's model calls: its round reserves
    /// them as unknown, and a handoff counts its calls as unknown.
    pub unmetered: bool,
    pub checkout_revision: Option<String>,
    pub host: String,
    pub tools: Option<BTreeSet<String>>,
    pub calls: Option<u64>,
    pub tokens: Option<u64>,
    pub deadline_ms: Option<i64>,
    pub prior: Spend,
    pub explicit_workspace: bool,
    pub work_root: Option<PathBuf>,
    pub work_mutation: bool,
    /// The spend limits of the round the attempt runs for.
    pub owner_budget: miumiu_contracts::work::WorkBudget,
    /// What the attempt's round had spent when the attempt was dispatched,
    /// as its owner metered it.
    pub owner_meter_at_dispatch: Option<Spend>,
    pub external_exclusion: Option<String>,
    pub disclose_history: bool,
    pub disclose_standing_orders: bool,
    pub standing_orders_digest: Option<String>,
    pub sources: Vec<mmdb::context::RecordPin>,
    pub epoch: u64,
    pub workspace: Option<PathBuf>,
    pub work: Option<miumiu_core::WorkBinding>,
    pub spec_revision: Option<u64>,
    pub control_revision: Option<u64>,
    pub input_digest: Option<String>,
    pub context_digest: Option<String>,
}

/// How a terminal attempt's outcome reaches its run's turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutcomeProjection {
    /// Its driver wrote the turn while it ran; only the terminal event is left.
    #[serde(rename = "builtin")]
    Live,
    /// The host writes the attempt's answer into the turn, then its terminal notice.
    #[serde(rename = "external")]
    Answer,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AttemptReport {
    pub projection: Option<OutcomeProjection>,
    pub error: Option<String>,
    pub artifact: Option<ArtifactRef>,
    pub answer: Option<String>,
    pub usage: Option<crate::agent::types::TokenUsage>,
    pub model_calls: Option<u64>,
    pub terminal: Option<crate::agent::types::AgentEvent>,
    pub sources: Option<Vec<mmdb::context::RecordPin>>,
    /// The report the round's owner made of the attempt's answer.
    pub(crate) owner_report: Option<OwnerReport>,
    pub not_started: bool,
    pub observed: bool,
    pub observed_result: Option<Box<AttemptReport>>,
    pub previous_phase: Option<AttemptPhase>,
    pub action_id: Option<String>,
    pub source: Option<mmdb::context::RecordPin>,
    pub reconciliation: Option<ReconciliationNote>,
}

impl AttemptReport {
    pub(crate) fn error(msg: impl Into<String>) -> Self {
        Self { error: Some(msg.into()), ..Default::default() }
    }

    /// Whether the attempt is known never to have begun: marked
    /// `not_started`, and decided since by no reconciliation. A restart
    /// marks an attempt outside the daemon that never got past dispatch
    /// and leaves it awaiting reconciliation, since its driver may have
    /// begun; whoever reconciles it attests only how it ended, so the
    /// mark, which stays in the report, no longer counts. One outside the
    /// daemon that a restart ends by itself (an unobservable plan attempt)
    /// is not marked: its process may have begun.
    pub(crate) fn never_started(&self) -> bool {
        self.not_started && self.reconciliation.is_none()
    }

    pub(crate) fn external_error(
        msg: impl Into<String>,
        observed: bool,
        usage: Option<crate::agent::types::TokenUsage>,
    ) -> Self {
        Self {
            projection: Some(OutcomeProjection::Answer),
            error: Some(msg.into()),
            observed,
            usage,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReconciliationNote {
    pub actor: String,
    pub evidence: String,
    pub resolved_actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub schema_version: u32,
    pub key: AttemptKey,
    pub session_id: String,
    pub previous: Option<AttemptKey>,
    pub work: Option<miumiu_core::WorkBinding>,
    pub work_report_applicable: Option<bool>,
    pub phase: AttemptPhase,
    pub decision: RoutingDecision,
    pub scope: AttemptScope,
    pub native: Option<NativeBinding>,
    #[serde(default)]
    pub acknowledged: bool,
    pub control_revision: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub report: Option<AttemptReport>,
    pub artifacts: Vec<ArtifactRef>,
    pub pending_actions: Vec<String>,
    #[serde(default)]
    pub completed_effects: u64,
    #[serde(default)]
    pub recent_effects: Vec<EffectReceipt>,
    pub approvals: Vec<Approval>,
    pub handoff: Option<Handoff>,
    pub stop_requested: bool,
    #[serde(default)]
    pub(crate) model_calls: u64,
    #[serde(default = "default_model_tokens")]
    pub(crate) model_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) open_model_requests: u64,
    /// What the agent calls of its actions spent, charged as each returned
    /// (`record_child_spend`).
    #[serde(default = "Spend::zero")]
    pub(crate) child_spend: Spend,
}

fn default_model_tokens() -> Option<u64> {
    Some(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Handoff {
    #[serde(default)]
    pub profile_revision: Option<String>,
    pub profile_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactRef {
    pub key: AttemptKey,
    pub id: String,
    pub revision: u64,
    pub digest: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub schema_version: u32,
    pub run_id: String,
    pub session_id: String,
    pub parent_run_id: Option<String>,
    pub current: Option<AttemptRecord>,
    pub blocked: Option<RoutingDecision>,
    pub last_cursor: u64,
}

#[derive(Serialize, Deserialize)]
struct StoredRunHead {
    schema_version: u32,
    run_id: String,
    session_id: String,
    parent_run_id: Option<String>,
    current_key: Option<AttemptKey>,
    blocked: Option<RoutingDecision>,
    last_cursor: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttemptEvent {
    pub schema_version: u32,
    pub kind: String,
    pub session_id: String,
    pub run_id: String,
    pub key: Option<AttemptKey>,
    pub source_event_id: Option<String>,
    pub cursor: u64,
    pub at_ms: i64,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPhase {
    Pending,
    Approved,
    Denied,
    Released,
    Invalidated,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Approval {
    pub approval_id: String,
    pub action_digest: String,
    pub kind: RequestKind,
    /// What the request is about, stable across the session's attempts: the
    /// tool and a digest of its effective input.
    pub subject: String,
    pub description: String,
    pub expires_at_ms: i64,
    pub phase: ApprovalPhase,
    /// The owner's answer, once given.
    pub decision: Option<ApprovalDecision>,
}

/// An approval that waits for the owner, with the attempt that asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApproval {
    pub key: AttemptKey,
    pub session_id: String,
    pub work: Option<miumiu_core::WorkBinding>,
    pub approval: Approval,
}

impl PendingApproval {
    fn of(attempt: &AttemptRecord, approval: &Approval) -> Self {
        Self {
            key: attempt.key.clone(),
            session_id: attempt.session_id.clone(),
            work: attempt.work,
            approval: approval.clone(),
        }
    }
}

/// A change to what waits for the owner, announced once it is committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalNotice {
    /// An attempt asks the owner.
    Requested(PendingApproval),
    /// An approval no longer waits: the owner answered it with `decision`,
    /// or, with none, it ended unanswered (it expired, its target changed, or
    /// its attempt stopped or moved on).
    Resolved {
        key: AttemptKey,
        session_id: String,
        approval_id: String,
        decision: Option<ApprovalDecision>,
    },
}

/// The approvals an attempt had waiting when a transaction began.
struct Waiting {
    key: AttemptKey,
    session_id: String,
    ids: Vec<String>,
}

impl Waiting {
    fn of(attempt: &AttemptRecord) -> Self {
        Self {
            key: attempt.key.clone(),
            session_id: attempt.session_id.clone(),
            ids: attempt
                .approvals
                .iter()
                .filter(|g| g.phase == ApprovalPhase::Pending)
                .map(|g| g.approval_id.clone())
                .collect(),
        }
    }

    fn holds(&self, key: &AttemptKey, id: &str) -> bool {
        self.key == *key && self.ids.iter().any(|waiting| waiting == id)
    }
}

/// What an attempt asks the owner to decide before one of its effects.
pub struct ApprovalRequest<'a> {
    pub id: &'a str,
    /// The digest of the exact action the approval releases.
    pub digest: &'a str,
    pub kind: RequestKind,
    pub subject: &'a str,
    pub description: &'a str,
    pub expires_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlCommand {
    pub command_id: String,
    pub control_revision: u64,
    pub action: ControlAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlAction {
    Cancel,
    Decide { approval_id: String, action_digest: String, decision: ApprovalDecision },
    Handoff { profile_id: String, reason: String },
    Reconcile { outcome: AttemptPhase, evidence: String, actor: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlStatus {
    Accepted,
    AlreadyResolved,
    StaleFence,
    ScopeChanged,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlReceipt {
    pub command_id: String,
    pub key: AttemptKey,
    pub status: ControlStatus,
    pub control_revision: u64,
    pub phase: AttemptPhase,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectReceipt {
    pub action_id: String,
    pub outcome: String,
    pub at_ms: i64,
}

#[derive(Debug, thiserror::Error)]
#[error("{reason}: conflicting attempt {owner:?}")]
pub struct LeaseConflict {
    pub owner: AttemptKey,
    pub reason: &'static str,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Lease {
    pub key: AttemptKey,
    session_id: String,
    /// The attempt only reads its workspace, so it shares it with any other
    /// attempt that only reads.
    shares_workspace: bool,
    workspace: Option<PathBuf>,
    /// The attempt whose agent call the attempt runs for (`AttemptScope::parent`).
    #[serde(default)]
    parent: Option<AttemptKey>,
}

/// How many attempts a chain of agent calls may nest, as `RuntimeStore`
/// bounds its chain of child sessions.
const MAX_CALL_DEPTH: usize = 16;

#[derive(Serialize, Deserialize)]
struct Action {
    digest: String,
    result: Option<Value>,
    /// The agent call the action makes, recorded with its intent, before it
    /// runs: whoever finds the action in doubt finds the call's child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child: Option<ChildCall>,
    /// What that call spent, once it returned and was charged to the attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_spend: Option<Spend>,
}

#[derive(Serialize, Deserialize)]
struct RecordedCommand {
    digest: String,
    receipt: ControlReceipt,
}

#[derive(Clone)]
pub struct AttemptLedger {
    state: Arc<StateStore>,
    notify: Arc<tokio::sync::Notify>,
    /// Absent when no round owner is compiled in; a write bound to a round then fails.
    guards: Option<Arc<dyn RoundGuards>>,
    /// What starts and stops waiting for the owner, as it is committed.
    approvals: tokio::sync::broadcast::Sender<ApprovalNotice>,
}

impl AttemptRecord {
    /// The session the owner answers the attempt's requests in, which keeps
    /// what the owner accepts there for the rest of the session: the root of
    /// a child call's chain of sessions, the attempt's own session otherwise.
    pub(crate) fn root_session(&self) -> &str {
        self.scope.root_session.as_deref().unwrap_or(&self.session_id)
    }

    /// Whether the attempt still waits for a reconciliation to decide it,
    /// no handoff having taken it over: the one a reconciliation from the
    /// ends of its actions closes (`reconcile_from_ends`), and the one that
    /// holds its lease, and its checkout, until then.
    pub(crate) fn awaits_reconciliation(&self) -> bool {
        self.phase == AttemptPhase::NeedsReconciliation && self.handoff.is_none()
    }

    fn note_effect(&mut self, id: &str, outcome: &str) -> Result<()> {
        self.completed_effects = self
            .completed_effects
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("action receipt count exhausted"))?;
        if self.recent_effects.len() == 32 {
            self.recent_effects.remove(0);
        }
        self.recent_effects.push(EffectReceipt {
            action_id: id.into(),
            outcome: outcome.into(),
            at_ms: now(),
        });
        Ok(())
    }

    /// Asks the running attempt to stop: no handoff, and no approval left
    /// open.
    fn request_stop(&mut self) {
        self.handoff = None;
        if self.phase != AttemptPhase::NeedsReconciliation {
            self.phase = AttemptPhase::Stopping;
        }
        self.stop_requested = true;
        self.invalidate_approvals();
    }

    fn invalidate_approvals(&mut self) {
        for approval in &mut self.approvals {
            if matches!(approval.phase, ApprovalPhase::Pending | ApprovalPhase::Approved) {
                approval.phase = ApprovalPhase::Invalidated;
            }
        }
    }
}

pub(crate) fn usage_tokens(usage: &crate::agent::types::TokenUsage) -> Option<u64> {
    let parts = usage.input_tokens.checked_add(usage.output_tokens)?;
    Some(parts.max(usage.total_tokens))
}

fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn digest(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= MAX_FACT_BYTES, "harness fact exceeds size limit");
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn same_json(a: &impl Serialize, b: &impl Serialize) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

fn bounded_id(id: &str) -> Result<()> {
    ensure!(
        !id.trim().is_empty() && id.len() <= 512 && !id.chars().any(char::is_control),
        "invalid harness identifier"
    );
    Ok(())
}

/// What the ledger keeps of a decided attempt's projection while it is still
/// to be made, under `projection/{attempt id}`: the attempt, the cursor of
/// its outcome event, and how many tries to make it failed so far, across
/// starts (`AttemptLedger::projection_failed`). A row written before the
/// count was kept is the pair `[key, cursor]` and reads as none failed.
#[derive(Serialize, Deserialize)]
struct PendingProjection {
    key: AttemptKey,
    cursor: u64,
    #[serde(default)]
    failed: u32,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn put(key: String, fact: &impl Serialize, revision: u64) -> Result<NamespacedStateMutation> {
    Ok(NamespacedStateMutation::new(
        NS,
        StateMutation::Put {
            key: key.into_bytes(),
            value: serde_json::to_value(fact)?,
            expected_revision: Some(revision),
        },
    ))
}

fn del(key: String, revision: u64) -> NamespacedStateMutation {
    NamespacedStateMutation::new(
        NS,
        StateMutation::Delete {
            key: key.into_bytes(),
            expected_revision: Some(revision),
        },
    )
}

fn get<T: DeserializeOwned>(state: &StateStore, key: &str) -> Result<Option<(T, u64)>> {
    state
        .get(NS, key)?
        .map(|row| Ok((serde_json::from_value(row.value)?, row.revision)))
        .transpose()
}

fn head_key(run: &str) -> String {
    format!("run/{}", hash(run))
}
fn attempt_key(key: &AttemptKey) -> String {
    format!("attempt/{}", hash(&key.attempt_id))
}
fn event_prefix(run: &str) -> String {
    format!("event/{}/", hash(run))
}
fn action_key(key: &AttemptKey, action_id: &str) -> String {
    format!("action/{}/{}", hash(&key.attempt_id), hash(action_id))
}
fn session_grants(session: &str) -> String {
    format!("grant/{}/", hash(session))
}
/// Where the owner's consent to `subject` for the rest of `session` is kept.
/// The session is the root of its chain of child sessions.
fn session_grant(session: &str, subject: &str) -> String {
    format!("{}{}", session_grants(session), hash(subject))
}

/// The owner accepted a request about `subject` for the rest of the session.
#[derive(Serialize, Deserialize)]
struct SessionGrant {
    subject: String,
    /// The attempt and approval the owner answered.
    attempt: AttemptKey,
    approval_id: String,
    at_ms: i64,
}

struct Transaction<'a> {
    ledger: &'a AttemptLedger,
    head: StoredRunHead,
    head_rev: u64,
    attempt: Option<(AttemptRecord, u64)>,
    attempt_dirty: bool,
    writes: Vec<NamespacedStateMutation>,
}

impl Transaction<'_> {
    fn current_record(&self) -> Option<&AttemptRecord> {
        self.attempt.as_ref().map(|(a, _)| a)
    }

    fn current(&self, key: &AttemptKey) -> Result<&AttemptRecord> {
        self.current_record().filter(|a| a.key == *key).context("stale_fence")
    }

    fn current_mut(&mut self, key: &AttemptKey) -> Result<&mut AttemptRecord> {
        self.attempt
            .as_mut()
            .map(|(a, _)| a)
            .filter(|a| a.key == *key)
            .context("stale_fence")
    }

    fn event(
        &mut self,
        key: Option<&AttemptKey>,
        kind: &str,
        source: Option<&str>,
        payload: Value,
    ) -> Result<AttemptEvent> {
        let cursor = self.head.last_cursor.checked_add(1).context("event cursor exhausted")?;
        let event = AttemptEvent {
            schema_version: VERSION,
            kind: kind.into(),
            key: key.cloned(),
            source_event_id: source.map(str::to_owned),
            cursor,
            at_ms: now(),
            run_id: self.head.run_id.clone(),
            session_id: self.head.session_id.clone(),
            payload,
        };
        self.writes
            .push(put(format!("{}{cursor:020}", event_prefix(&self.head.run_id)), &event, 0)?);
        self.head.last_cursor = cursor;
        Ok(event)
    }

    fn save_attempt(&mut self) -> Result<()> {
        let (a, _) = self.attempt.as_mut().context("attempt missing")?;
        a.updated_at_ms = now();
        self.attempt_dirty = true;
        Ok(())
    }

    /// Takes the session and workspace lease of the attempt `key`, which
    /// runs in `scope`. A lease of another attempt in the same session, or
    /// of one that may write where it works, refuses it; the leases of the
    /// attempts whose agent calls it runs for do not: each waits for the
    /// call, so the two never work at once.
    fn acquire_lease(&mut self, key: &AttemptKey, scope: &AttemptScope) -> Result<()> {
        let next = Lease {
            key: key.clone(),
            session_id: self.head.session_id.clone(),
            shares_workspace: scope.mode.interaction == InteractionMode::Plan,
            workspace: scope
                .workspace
                .as_ref()
                .map(|p| -> Result<PathBuf> {
                    let path = Path::new(p).canonicalize().context("workspace unavailable at dispatch")?;
                    ensure!(path.is_dir(), "workspace is not a directory");
                    Ok(path)
                })
                .transpose()?,
            parent: scope.parent.clone(),
        };
        let callers = self.ledger.leased_callers(next.parent.as_ref())?;
        let revision = self.ledger.state.get(NS, LEASE_GATE)?.map_or(0, |r| r.revision);
        let mut after = None;
        loop {
            let page = self.ledger.state.scan_page_after(NS, "open/", after.as_deref(), 32, 128)?;
            for item in page.entries {
                let active: Lease = serde_json::from_value(item.value)?;
                if self.current_record().is_some_and(|a| {
                    a.key == active.key && a.phase.is_terminal() && a.handoff.is_some()
                }) {
                    self.writes.push(NamespacedStateMutation::new(
                        NS,
                        StateMutation::Delete { key: item.key, expected_revision: Some(item.revision) },
                    ));
                    continue;
                }
                if callers.contains(&active.key) {
                    continue;
                }
                let reason = if active.session_id == next.session_id {
                    Some("session_busy")
                } else if (!next.shares_workspace || !active.shares_workspace)
                    && next.workspace.as_ref().zip(active.workspace.as_ref()).is_some_and(|(a, b)| a.starts_with(b) || b.starts_with(a))
                {
                    Some("workspace_busy")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    return Err(LeaseConflict { owner: active.key, reason }.into());
                }
            }
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        self.writes.push(put(LEASE_GATE.into(), &Value::Null, revision)?);
        self.writes.push(put(format!("open/{}", key.attempt_id), &next, 0)?);
        Ok(())
    }

    fn release_lease(&mut self, key: &AttemptKey) -> Result<()> {
        let open = format!("open/{}", key.attempt_id);
        let row = self.ledger.state.get(NS, &open)?.context("open attempt index missing")?;
        self.writes.push(del(open, row.revision));
        Ok(())
    }
}

impl AttemptLedger {
    pub(crate) fn new(state: Arc<StateStore>, guards: Option<Arc<dyn RoundGuards>>) -> Self {
        Self { state, notify: Arc::new(tokio::sync::Notify::new()), guards, approvals: tokio::sync::broadcast::channel(64).0 }
    }

    /// Follows what starts and stops waiting for the owner from now on.
    pub fn subscribe_approvals(&self) -> tokio::sync::broadcast::Receiver<ApprovalNotice> {
        self.approvals.subscribe()
    }

    /// Tells subscribers which approvals a committed transaction started or
    /// stopped waiting for the owner: `before` waited when it began, `after`
    /// is the run's attempt now.
    fn announce(&self, before: Option<Waiting>, after: Option<&AttemptRecord>) {
        let mut notices = Vec::new();
        if let Some(before) = &before {
            let same = after.filter(|a| a.key == before.key);
            for id in &before.ids {
                let now = same.and_then(|a| a.approvals.iter().find(|g| g.approval_id == *id));
                if now.is_none_or(|g| g.phase != ApprovalPhase::Pending) {
                    notices.push(ApprovalNotice::Resolved {
                        key: before.key.clone(),
                        session_id: before.session_id.clone(),
                        approval_id: id.clone(),
                        decision: now.and_then(|g| g.decision),
                    });
                }
            }
        }
        if let Some(after) = after {
            let asked = after
                .approvals
                .iter()
                .filter(|g| g.phase == ApprovalPhase::Pending && !before.as_ref().is_some_and(|b| b.holds(&after.key, &g.approval_id)));
            notices.extend(asked.map(|g| ApprovalNotice::Requested(PendingApproval::of(after, g))));
        }
        for notice in notices {
            // Nobody may be following; the ledger is the record.
            let _ = self.approvals.send(notice);
        }
    }

    fn guards(&self) -> Result<&dyn RoundGuards> {
        self.guards.as_deref().context("Work owner unavailable")
    }

    /// The attempts up the chain of agent calls from `parent` that still
    /// hold their leases: `parent`, the attempt whose call it runs for, and
    /// so on, up to the first that runs for none or holds no lease.
    fn leased_callers(&self, parent: Option<&AttemptKey>) -> Result<Vec<AttemptKey>> {
        let mut callers = Vec::new();
        let mut next = parent.cloned();
        while let Some(key) = next {
            ensure!(callers.len() < MAX_CALL_DEPTH, "agent calls nest too deep");
            let Some((lease, _)) = get::<Lease>(&self.state, &format!("open/{}", key.attempt_id))? else {
                break;
            };
            ensure!(lease.key == key, "open attempt index conflict");
            next = lease.parent;
            callers.push(key);
        }
        Ok(callers)
    }

    pub(crate) fn notified(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.notify.notified()
    }

    fn transaction<T>(
        &self,
        run_id: &str,
        seed: Option<&RunContext>,
        mut op: impl FnMut(&mut Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        bounded_id(run_id)?;
        let key = head_key(run_id);
        for _ in 0..32 {
            let (head, head_rev) = match get::<StoredRunHead>(&self.state, &key)? {
                Some((head, revision)) => {
                    ensure!(head.schema_version == VERSION && head.run_id == run_id, "unsupported harness run");
                    if let Some(seed) = seed {
                        ensure!(
                            head.session_id == seed.session_id && head.parent_run_id == seed.parent_run_id,
                            "run identity conflict"
                        );
                    }
                    (head, revision)
                }
                None => {
                    let seed = seed.context("harness run not found")?;
                    (
                        StoredRunHead {
                            schema_version: VERSION,
                            run_id: run_id.into(),
                            session_id: seed.session_id.clone(),
                            parent_run_id: seed.parent_run_id.clone(),
                            current_key: None,
                            blocked: None,
                            last_cursor: 0,
                        },
                        0,
                    )
                }
            };
            let attempt = match &head.current_key {
                Some(k) => Some(get::<AttemptRecord>(&self.state, &attempt_key(k))?.context("attempt record missing")?),
                None => None,
            };
            let waiting = attempt.as_ref().map(|(a, _)| Waiting::of(a));
            let mut tx = Transaction { ledger: self, head, head_rev, attempt, attempt_dirty: false, writes: Vec::new() };
            let value = op(&mut tx)?;
            if tx.attempt_dirty {
                let (a, rev) = tx.attempt.as_ref().context("attempt missing")?;
                tx.writes.push(put(attempt_key(&a.key), a, *rev)?);
            }
            if tx.writes.is_empty() {
                self.state.confirm_durable()?;
                return Ok(value);
            }
            tx.writes.push(put(key.clone(), &tx.head, tx.head_rev)?);
            match self.state.apply_namespaced(tx.writes) {
                Ok(()) => {
                    self.announce(waiting, tx.attempt.as_ref().map(|(a, _)| a));
                    return Ok(value);
                }
                Err(mmdb::core::Error::StateRevisionConflict { namespace, .. })
                    if namespace == "runtime.harness_inbox_v1" =>
                {
                    bail!("step input claim changed")
                }
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        bail!("harness state busy")
    }

    pub fn snapshot(&self, run_id: &str) -> Result<Option<RunSnapshot>> {
        let Some((head, _)) = get::<StoredRunHead>(&self.state, &head_key(run_id))? else {
            return Ok(None);
        };
        ensure!(head.schema_version == VERSION && head.run_id == run_id, "unsupported harness run");
        let current = head.current_key.as_ref().map(|k| self.attempt(k)).transpose()?.flatten();
        Ok(Some(RunSnapshot {
            schema_version: head.schema_version,
            run_id: head.run_id,
            session_id: head.session_id,
            parent_run_id: head.parent_run_id,
            current,
            blocked: head.blocked,
            last_cursor: head.last_cursor,
        }))
    }

    pub fn current(&self, run_id: &str) -> Result<Option<AttemptRecord>> {
        Ok(self.snapshot(run_id)?.and_then(|h| h.current))
    }

    pub fn attempt(&self, key: &AttemptKey) -> Result<Option<AttemptRecord>> {
        let record = get::<AttemptRecord>(&self.state, &attempt_key(key))?.map(|(v, _)| v);
        ensure!(
            record.as_ref().is_none_or(|a| a.schema_version == VERSION && a.key == *key),
            "attempt identity conflict"
        );
        Ok(record)
    }

    /// How many effects the attempts of the run `run` completed (each
    /// attempt's `completed_effects`): its current attempt's and those of
    /// the attempts it took over from; none before it dispatched one.
    pub(crate) fn run_completed_effects(&self, run: &str) -> Result<u64> {
        let mut effects = 0u64;
        let mut next = self.current(run)?;
        while let Some(attempt) = next {
            effects = effects.saturating_add(attempt.completed_effects);
            next = match &attempt.previous {
                Some(previous) => {
                    // Each attempt takes over from one fenced before it, so
                    // the walk ends.
                    ensure!(previous.fence < attempt.key.fence, "attempt '{}' took over from a later one", attempt.key.attempt_id);
                    Some(self.attempt(previous)?.with_context(|| format!("attempt '{}' of run '{run}' is missing", previous.attempt_id))?)
                }
                None => None,
            };
        }
        Ok(effects)
    }

    pub fn blocked(&self, run: &RunContext, decision: RoutingDecision) -> Result<()> {
        digest(&decision)?;
        self.transaction(&run.run_id, Some(run), |tx| {
            ensure!(tx.current_record().is_none_or(|a| a.phase.is_terminal()), "attempt already active");
            if tx.head.blocked.as_ref().is_none_or(|b| !same_json(b, &decision)) {
                tx.head.blocked = Some(decision.clone());
                tx.event(None, "routing_blocked", None, serde_json::to_value(&decision)?)?;
            }
            Ok(())
        })
    }

    pub fn dispatch(
        &self,
        run: &RunContext,
        expected: Option<&AttemptKey>,
        decision: RoutingDecision,
        scope: AttemptScope,
    ) -> Result<AttemptRecord> {
        digest(&decision)?;
        digest(&scope)?;
        self.transaction(&run.run_id, Some(run), |tx| {
            if let Some(guard) = routing::dispatch_guard(&self.state, &decision)? {
                tx.writes.push(guard);
            }
            let prior = tx.current_record();
            ensure!(prior.map(|a| &a.key) == expected, "stale_fence");
            ensure!(prior.is_none_or(|a| a.phase.is_terminal()), "attempt is not at a verified handoff boundary");
            if let Some(prior) = prior {
                ensure!(
                    prior.handoff.as_ref().is_some_and(|h| decision.selected.as_deref() == Some(&h.profile_id)),
                    "previous attempt has no authorized handoff to target"
                );
            }
            let outbox = prior.map(|p| format!("projection/{}", p.key.attempt_id));
            let fence = prior.map_or(0, |a| a.key.fence).checked_add(1).context("fence exhausted")?;
            if let Some(outbox) = outbox {
                if let Some(row) = self.state.get(NS, &outbox)? {
                    tx.writes.push(del(outbox, row.revision));
                }
            }
            if let Some(binding) = run.work {
                let guards = self.guards()?;
                tx.writes.push(guards.dispatch_guard(&self.state, binding, &run.run_id)?);
                if scope.unmetered {
                    tx.writes.push(guards.reserve_unmetered(&self.state, binding)?);
                }
            }
            let key = AttemptKey {
                run_id: run.run_id.clone(),
                attempt_id: uuid::Uuid::new_v4().to_string(),
                fence,
            };
            let time = now();
            let attempt = AttemptRecord {
                schema_version: VERSION,
                key: key.clone(),
                session_id: run.session_id.clone(),
                previous: expected.cloned(),
                work: run.work,
                work_report_applicable: None,
                phase: AttemptPhase::Dispatching,
                decision: decision.clone(),
                scope: scope.clone(),
                native: None,
                acknowledged: false,
                control_revision: 1,
                created_at_ms: time,
                updated_at_ms: time,
                report: None,
                artifacts: Vec::new(),
                pending_actions: Vec::new(),
                completed_effects: 0,
                recent_effects: vec![],
                approvals: Vec::new(),
                handoff: None,
                stop_requested: false,
                model_calls: 0,
                model_tokens: Some(0),
                open_model_requests: 0,
                child_spend: Spend::zero(),
            };
            tx.acquire_lease(&key, &scope)?;
            tx.attempt = Some((attempt.clone(), 0));
            tx.attempt_dirty = true;
            tx.head.current_key = Some(key.clone());
            tx.head.blocked = None;
            tx.event(Some(&key), "dispatch_intent", None, json!({ "decision": decision }))?;
            Ok(attempt)
        })
    }

    /// Replace the unsent delta under the same fence and lease before opening a fresh session.
    pub(super) fn resume_refused(&self, key: &AttemptKey, package: &super::disclosure::Package) -> Result<()> {
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            ensure!(a.phase == AttemptPhase::Dispatching && !a.acknowledged && !a.stop_requested, "dispatch no longer pending");
            ensure!(a.scope.epoch == package.epoch, "disclosure authorization changed");
            a.scope.bind_package(package);
            tx.save_attempt()?;
            tx.event(Some(key), "resume_refused", None, Value::Null)?;
            Ok(())
        })
    }

    pub fn accepted(&self, key: &AttemptKey, native: Option<NativeBinding>) -> Result<AttemptRecord> {
        digest(&native)?;
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            ensure!(a.native.is_none() || native.is_none() || a.native == native, "native identity conflict");
            let changed = !a.acknowledged || (a.native.is_none() && native.is_some());
            ensure!(
                matches!(a.phase, AttemptPhase::Dispatching | AttemptPhase::Running | AttemptPhase::Stopping),
                "attempt no longer accepts acknowledgements"
            );
            if changed {
                a.acknowledged = true;
                if a.native.is_none() {
                    a.native = native.clone();
                }
                if a.phase == AttemptPhase::Dispatching {
                    a.phase = AttemptPhase::Running;
                }
                tx.save_attempt()?;
                tx.event(Some(key), "driver_accepted", None, Value::Null)?;
            }
            Ok(tx.current(key)?.clone())
        })
    }

    pub(crate) fn model_intent(
        &self,
        key: &AttemptKey,
        id: &str,
        binding: Value,
        claims: Vec<NamespacedStateMutation>,
    ) -> Result<()> {
        bounded_id(id)?;
        digest(&binding)?;
        ensure!(
            claims.iter().all(|m| m.namespace() == "runtime.harness_inbox_v1"),
            "invalid model intent participant"
        );
        let name = format!("model/{}/{}", hash(&key.attempt_id), hash(id));
        self.transaction(&key.run_id, None, |tx| {
            let cur = tx.current(key)?;
            ensure!(cur.phase == AttemptPhase::Running && cur.pending_actions.is_empty(), "model admission closed");
            ensure!(self.state.get(NS, &name)?.is_none(), "model request already dispatched");
            if let Some(binding) = cur.work {
                tx.writes.push(self.guards()?.dispatch_guard(&self.state, binding, &key.run_id)?);
            }
            let a = tx.current_mut(key)?;
            a.model_calls = a.model_calls.saturating_add(1);
            a.open_model_requests = a.open_model_requests.saturating_add(1);
            tx.save_attempt()?;
            tx.writes.extend(claims.iter().cloned());
            let event = tx.event(Some(key), "model_request_intent", Some(id), binding.clone())?;
            tx.writes.push(put(name.clone(), &event.cursor, 0)?);
            Ok(())
        })
    }

    pub fn record_model_response(
        &self,
        key: &AttemptKey,
        source_event_id: &str,
        request_id: &str,
        message_digest: &str,
        source: Option<&mmdb::context::RecordPin>,
        actual_usage: Option<&crate::agent::types::TokenUsage>,
    ) -> Result<AttemptEvent> {
        bounded_id(source_event_id)?;
        bounded_id(request_id)?;
        let payload = json!({
            "request_id": request_id,
            "message_digest": message_digest,
            "source": source,
            "actual_usage": actual_usage,
        });
        digest(&payload)?;
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            ensure!(!a.phase.is_terminal(), "attempt closed");
            a.open_model_requests = a.open_model_requests.checked_sub(1).context("model response has no matching intent")?;
            a.model_tokens = a
                .model_tokens
                .zip(actual_usage.and_then(usage_tokens))
                .and_then(|(cur, delta)| cur.checked_add(delta));
            tx.save_attempt()?;
            tx.event(Some(key), "model_response", Some(source_event_id), payload.clone())
        })
    }

    pub fn record_event(
        &self,
        key: &AttemptKey,
        source_event_id: &str,
        kind: &str,
        payload: Value,
    ) -> Result<AttemptEvent> {
        bounded_id(source_event_id)?;
        bounded_id(kind)?;
        digest(&payload)?;
        self.transaction(&key.run_id, None, |tx| {
            ensure!(tx.current(key).is_ok_and(|a| !a.phase.is_terminal()), "attempt closed");
            tx.event(Some(key), kind, Some(source_event_id), payload.clone())
        })
    }

    /// Records what the native agent of the attempt `key` last reported of
    /// one of its tool calls.
    pub(crate) fn record_tool_call(&self, key: &AttemptKey, call: &ToolActivity) -> Result<()> {
        let source = format!("tool/{}", blake3::hash(call.id.as_bytes()).to_hex());
        self.record_event(key, &source, TOOL_CALL, serde_json::to_value(call)?).map(drop)
    }

    /// The tool calls the native agent of the attempt `key` reported, each
    /// as it last reported it, in the order they first appeared.
    pub(crate) fn tool_calls(&self, key: &AttemptKey) -> Result<Vec<ToolActivity>> {
        let (mut calls, mut seen) = (Vec::<ToolActivity>::new(), HashMap::<String, usize>::new());
        let mut after = 0;
        loop {
            let page = self.events(&key.run_id, after, EVENT_PAGE)?;
            for event in page.iter().filter(|event| event.kind == TOOL_CALL && event.key.as_ref() == Some(key)) {
                let call: ToolActivity = serde_json::from_value(event.payload.clone())?;
                match seen.get(&call.id) {
                    Some(&at) => calls[at] = call,
                    None => {
                        seen.insert(call.id.clone(), calls.len());
                        calls.push(call);
                    }
                }
            }
            match page.last() {
                Some(last) if page.len() == EVENT_PAGE => after = last.cursor,
                _ => return Ok(calls),
            }
        }
    }

    pub fn events(&self, run_id: &str, after: u64, limit: usize) -> Result<Vec<AttemptEvent>> {
        let prefix = event_prefix(run_id);
        let cursor = format!("{prefix}{after:020}");
        self.state
            .scan_prefix_after(NS, &prefix, Some(cursor.as_bytes()), limit.min(EVENT_PAGE))?
            .into_iter()
            .map(|row| {
                let event: AttemptEvent = serde_json::from_value(row.value)?;
                ensure!(event.schema_version == VERSION && event.run_id == run_id, "unsupported attempt event");
                Ok(event)
            })
            .collect()
    }

    pub fn request_approval(&self, key: &AttemptKey, request: &ApprovalRequest<'_>) -> Result<()> {
        let ApprovalRequest { id, digest, kind, subject, description, expires_at_ms } = *request;
        bounded_id(id)?;
        bounded_id(digest)?;
        bounded_id(subject)?;
        ensure!(description.len() <= 8192 && !description.trim().is_empty(), "missing approval description");
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            if let Some(old) = a.approvals.iter().find(|g| g.approval_id == id) {
                ensure!(
                    old.action_digest == digest
                        && old.kind == kind
                        && old.subject == subject
                        && old.description == description
                        && old.expires_at_ms == expires_at_ms,
                    "approval parameters changed"
                );
                return Ok(());
            }
            ensure!(a.phase == AttemptPhase::Running && now() < expires_at_ms, "approval admission closed");
            ensure!(a.approvals.len() < 256, "attempt approval limit reached");
            let approval = Approval {
                approval_id: id.into(),
                action_digest: digest.into(),
                kind,
                subject: subject.into(),
                description: description.into(),
                expires_at_ms,
                phase: ApprovalPhase::Pending,
                decision: None,
            };
            a.approvals.push(approval.clone());
            tx.save_attempt()?;
            tx.event(Some(key), "approval_requested", None, serde_json::to_value(approval)?)?;
            Ok(())
        })
    }

    /// Every attempt that waits for the owner to reconcile it, in the order
    /// of their leases. It keeps its lease until it is reconciled, so the
    /// open leases name them all, and every later turn of its session is
    /// refused (`session_busy`) meanwhile, as is every attempt that would
    /// write where it ran (`workspace_busy`): the attempt a session waits on
    /// need not be its latest turn's.
    pub fn awaiting_reconciliation(&self) -> Result<Vec<AttemptRecord>> {
        let mut waiting = Vec::new();
        let mut after = None;
        loop {
            let page = self.state.scan_page_after(NS, "open/", after.as_deref(), 64, 256)?;
            for item in page.entries {
                let lease: Lease = serde_json::from_value(item.value)?;
                waiting.extend(self.attempt(&lease.key)?.filter(|a| a.phase == AttemptPhase::NeedsReconciliation));
            }
            after = page.next_after;
            if after.is_none() {
                return Ok(waiting);
            }
        }
    }

    /// Every approval that waits for the owner: the pending, unexpired
    /// approvals of the running attempts. Only a running attempt asks, and it
    /// holds its lease until it ends, so the open leases name them all.
    pub fn pending_approvals(&self) -> Result<Vec<PendingApproval>> {
        let now = now();
        let mut pending = Vec::new();
        let mut after = None;
        loop {
            let page = self.state.scan_page_after(NS, "open/", after.as_deref(), 64, 256)?;
            for item in page.entries {
                let lease: Lease = serde_json::from_value(item.value)?;
                let Some(attempt) = self.attempt(&lease.key)?.filter(|a| a.phase == AttemptPhase::Running) else {
                    continue;
                };
                pending.extend(
                    attempt
                        .approvals
                        .iter()
                        .filter(|g| g.phase == ApprovalPhase::Pending && now < g.expires_at_ms)
                        .map(|approval| PendingApproval::of(&attempt, approval)),
                );
            }
            after = page.next_after;
            if after.is_none() {
                return Ok(pending);
            }
        }
    }

    pub(crate) fn invalidate_approval(&self, key: &AttemptKey, id: &str, digest: &str, reason: &str) -> Result<()> {
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            let approval = a.approvals.iter_mut().find(|v| v.approval_id == id).context("unknown approval")?;
            ensure!(approval.action_digest == digest, "approval digest conflict");
            if !matches!(approval.phase, ApprovalPhase::Pending | ApprovalPhase::Approved) {
                return Ok(());
            }
            approval.phase = ApprovalPhase::Invalidated;
            tx.save_attempt()?;
            tx.event(Some(key), "approval_invalidated", None, json!({ "approval_id": id, "reason": reason }))?;
            Ok(())
        })
    }

    /// Whether the owner accepted requests about `subject` for the rest of
    /// `session`.
    pub(crate) fn session_consents(&self, session: &str, subject: &str) -> Result<bool> {
        Ok(self.state.get(NS, session_grant(session, subject))?.is_some())
    }

    /// Releases the approved action `id` of `key`, recording its intent as
    /// `action_started` does.
    pub fn release_approval(&self, key: &AttemptKey, id: &str, digest: &str, child: Option<&ChildCall>) -> Result<()> {
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            let approval = a.approvals.iter_mut().find(|g| g.approval_id == id).context("unknown approval")?;
            ensure!(
                approval.phase == ApprovalPhase::Approved && approval.action_digest == digest && now() < approval.expires_at_ms,
                "approval expired or unavailable"
            );
            approval.phase = ApprovalPhase::Released;
            Self::start_action(tx, key, id, digest, child)
        })
    }

    /// Hands the approved request `id` of `key` to the driver that asked,
    /// which acts on it outside the daemon: the approval is released with no
    /// intent recorded, since the host sees no receipt of what the driver
    /// does with it (its restart policy covers that). False, with nothing
    /// changed, once the attempt no longer runs or the approval is no longer
    /// approved and unexpired.
    pub(crate) fn hand_over_approval(&self, key: &AttemptKey, id: &str, digest: &str) -> Result<bool> {
        self.transaction(&key.run_id, None, |tx| {
            let Ok(a) = tx.current_mut(key) else { return Ok(false) };
            if a.phase != AttemptPhase::Running {
                return Ok(false);
            }
            let Some(approval) = a.approvals.iter_mut().find(|g| g.approval_id == id) else { return Ok(false) };
            if approval.phase != ApprovalPhase::Approved || approval.action_digest != digest || now() >= approval.expires_at_ms {
                return Ok(false);
            }
            approval.phase = ApprovalPhase::Released;
            tx.save_attempt()?;
            tx.event(Some(key), "approval_handed_over", None, json!({ "approval_id": id }))?;
            Ok(true)
        })
    }

    /// The driver of the running attempt `key` saw its native session leave
    /// the attempt's mode for a wider one (review R24): the attempt may have
    /// changed what its mode forbids. In one write it awaits reconciliation
    /// and counts as able to write, so a restart before its driver returns
    /// leaves it for the owner too. Its driver cancels the native turn and
    /// reports the attempt awaiting reconciliation; an attempt already
    /// decided or awaiting reconciliation is left as it is.
    pub(crate) fn widened(&self, key: &AttemptKey, reason: &str) -> Result<()> {
        ensure!(!reason.trim().is_empty() && reason.len() <= 4096, "invalid widening reason");
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current_mut(key)?;
            if a.phase.is_terminal() || a.phase == AttemptPhase::NeedsReconciliation {
                return Ok(());
            }
            a.scope.restart.effects = AttemptEffects::MayWrite;
            a.stop_requested = true;
            a.handoff = None;
            tx.event(Some(key), "mode_widened", None, json!({ "reason": reason }))?;
            Self::transition_finish(tx, key, AttemptPhase::NeedsReconciliation, AttemptReport::error(reason))?;
            tx.save_attempt()
        })
    }

    pub fn control(&self, key: &AttemptKey, command: &ControlCommand) -> Result<ControlReceipt> {
        self.control_preflight(key, command, None)
    }

    pub(crate) fn control_preflight(
        &self,
        key: &AttemptKey,
        command: &ControlCommand,
        handoff: Option<(u64, Option<String>)>,
    ) -> Result<ControlReceipt> {
        bounded_id(&command.command_id)?;
        let sum = digest(&(key, command))?;
        let name = format!("cmd/{}/{}", hash(&key.run_id), hash(&command.command_id));
        let receipt = self.transaction(&key.run_id, None, |tx| {
            if let Some((record, _)) = get::<RecordedCommand>(&self.state, &name)? {
                ensure!(record.digest == sum, "idempotency_conflict");
                return Ok(record.receipt);
            }
            let current = tx.current_record().context("attempt missing")?;
            let status = if current.key != *key {
                ControlStatus::StaleFence
            } else if current.control_revision != command.control_revision {
                ControlStatus::ScopeChanged
            } else if matches!(command.action, ControlAction::Handoff { .. }) {
                match &handoff {
                    Some((cursor, _)) if *cursor != tx.head.last_cursor => ControlStatus::ScopeChanged,
                    Some((_, Some(revision))) => self.apply_control(tx, key, &command.action, Some(revision))?,
                    _ => ControlStatus::Blocked,
                }
            } else {
                self.apply_control(tx, key, &command.action, None)?
            };
            if status == ControlStatus::Accepted {
                let a = tx.current_mut(key)?;
                a.control_revision = a.control_revision.checked_add(1).context("control revision exhausted")?;
                tx.save_attempt()?;
            }
            let a = tx.current_record().context("attempt missing")?;
            let receipt = ControlReceipt {
                command_id: command.command_id.clone(),
                key: key.clone(),
                status,
                control_revision: a.control_revision,
                phase: a.phase,
            };
            tx.writes.push(put(name.clone(), &RecordedCommand { digest: sum.clone(), receipt: receipt.clone() }, 0)?);
            tx.event(Some(key), "control_receipt", None, json!({ "action": command.action, "receipt": receipt }))?;
            Ok(receipt)
        })?;
        if receipt.status == ControlStatus::Accepted {
            self.notify.notify_waiters();
        }
        Ok(receipt)
    }

    fn apply_control(
        &self,
        tx: &mut Transaction<'_>,
        key: &AttemptKey,
        action: &ControlAction,
        target_revision: Option<&str>,
    ) -> Result<ControlStatus> {
        let a = tx.current_mut(key)?;
        match action {
            ControlAction::Cancel => {
                if a.phase.is_terminal() && a.handoff.take().is_some() {
                    tx.release_lease(key)?;
                    return Ok(ControlStatus::Accepted);
                }
                if (a.phase.is_terminal() || a.phase == AttemptPhase::Stopping) && a.handoff.is_none() {
                    return Ok(ControlStatus::AlreadyResolved);
                }
                a.request_stop();
            }
            ControlAction::Handoff { profile_id, reason } => {
                bounded_id(profile_id)?;
                ensure!(!reason.trim().is_empty() && reason.len() <= 4096, "handoff reason missing or too long");
                if !matches!(a.phase, AttemptPhase::Dispatching | AttemptPhase::Running) || !a.pending_actions.is_empty() {
                    return Ok(ControlStatus::Blocked);
                }
                a.handoff = Some(Handoff {
                    profile_revision: target_revision.map(str::to_owned),
                    profile_id: profile_id.clone(),
                    reason: reason.clone(),
                });
                if !a.phase.is_terminal() {
                    a.phase = AttemptPhase::Stopping;
                    a.stop_requested = true;
                    a.invalidate_approvals();
                }
            }
            ControlAction::Decide { approval_id, action_digest, decision } => {
                if a.phase != AttemptPhase::Running {
                    return Ok(ControlStatus::Blocked);
                }
                let Some(g) = a.approvals.iter_mut().find(|g| g.approval_id == *approval_id) else {
                    return Ok(ControlStatus::ScopeChanged);
                };
                if g.action_digest != *action_digest || now() >= g.expires_at_ms {
                    return Ok(ControlStatus::ScopeChanged);
                }
                if g.phase != ApprovalPhase::Pending {
                    return Ok(ControlStatus::AlreadyResolved);
                }
                g.decision = Some(*decision);
                g.phase = match decision {
                    ApprovalDecision::Accept | ApprovalDecision::AcceptForSession => ApprovalPhase::Approved,
                    ApprovalDecision::Decline | ApprovalDecision::Cancel => ApprovalPhase::Denied,
                };
                let subject = g.subject.clone();
                match decision {
                    ApprovalDecision::AcceptForSession => {
                        let grant = SessionGrant { subject, attempt: key.clone(), approval_id: approval_id.clone(), at_ms: now() };
                        let name = session_grant(a.root_session(), &grant.subject);
                        let revision = self.state.get(NS, &name)?.map_or(0, |row| row.revision);
                        tx.writes.push(put(name, &grant, revision)?);
                    }
                    ApprovalDecision::Cancel => a.request_stop(),
                    ApprovalDecision::Accept | ApprovalDecision::Decline => {}
                }
            }
            ControlAction::Reconcile { outcome, evidence, actor } => {
                bounded_id(actor)?;
                ensure!(
                    !evidence.trim().is_empty() && evidence.len() <= MAX_EVIDENCE_BYTES,
                    "missing or oversized reconciliation evidence"
                );
                ensure!(outcome.is_terminal(), "reconciliation must attest a terminal outcome");
                if a.phase != AttemptPhase::NeedsReconciliation {
                    return Ok(ControlStatus::Blocked);
                }
                let mut report = a.report.clone().unwrap_or_default();
                if *outcome == AttemptPhase::Settled {
                    let Some(pin) = report.artifact.clone().or_else(|| a.artifacts.iter().find(|p| p.id == "answer").cloned()) else {
                        return Ok(ControlStatus::Blocked);
                    };
                    if pin.key != *key
                        || self.read_artifact(&pin)?.trim().is_empty()
                        || (a.work.is_some() && report.owner_report.is_none())
                    {
                        return Ok(ControlStatus::Blocked);
                    }
                    report.artifact = Some(pin);
                    report.projection = Some(OutcomeProjection::Answer);
                }
                let action_ids = std::mem::take(&mut a.pending_actions);
                for id in &action_ids {
                    a.note_effect(id, "reconciled")?;
                }
                report.reconciliation = Some(ReconciliationNote {
                    actor: actor.clone(),
                    evidence: evidence.clone(),
                    resolved_actions: action_ids.clone(),
                });
                for id in &action_ids {
                    let name = action_key(key, id);
                    let (mut entry, revision) = get::<Action>(&self.state, &name)?.context("pending action disappeared")?;
                    entry.result = Some(json!({ "reconciliation_evidence": evidence, "actor": actor }));
                    tx.writes.push(put(name, &entry, revision)?);
                }
                Self::transition_finish(tx, key, *outcome, report)?;
            }
        }
        Ok(ControlStatus::Accepted)
    }

    /// Records the intent of the action `id` of `key`, an effect about to
    /// run, and `child`, the agent call it makes, if any.
    pub fn action_started(&self, key: &AttemptKey, id: &str, digest: &str, child: Option<&ChildCall>) -> Result<()> {
        bounded_id(id)?;
        bounded_id(digest)?;
        self.transaction(&key.run_id, None, |tx| Self::start_action(tx, key, id, digest, child))
    }

    /// Whether the attempt `key` recorded the intent of its action `id`:
    /// the effect passed its gate and may have run.
    pub(crate) fn action_intended(&self, key: &AttemptKey, id: &str) -> Result<bool> {
        Ok(self.state.get(NS, &action_key(key, id))?.is_some())
    }

    /// The agent call the action `id` of `key` makes, as its intent recorded
    /// it; none for an action that makes none or was never started.
    pub fn action_child(&self, key: &AttemptKey, id: &str) -> Result<Option<ChildCall>> {
        Ok(get::<Action>(&self.state, &action_key(key, id))?.and_then(|(action, _)| action.child))
    }

    /// What the action `id` of `key` was charged for its agent call
    /// (`record_child_spend`); none before its call returned, or for an
    /// action that makes no call.
    pub(crate) fn child_charge(&self, key: &AttemptKey, id: &str) -> Result<Option<Spend>> {
        Ok(get::<Action>(&self.state, &action_key(key, id))?.and_then(|(action, _)| action.child_spend))
    }

    /// Charges the attempt `key` with `spend`, what the agent call of its
    /// action `id` spent, once the call returned: the attempt's spend counts
    /// it from now on, so a handoff's successor inherits it. The same charge
    /// made again changes nothing.
    pub fn record_child_spend(&self, key: &AttemptKey, id: &str, spend: Spend) -> Result<()> {
        self.transaction(&key.run_id, None, |tx| {
            let name = action_key(key, id);
            let (mut action, revision) = get::<Action>(&self.state, &name)?.context("action was not dispatched")?;
            ensure!(action.child.is_some(), "the action makes no agent call");
            if let Some(charged) = action.child_spend {
                ensure!(charged == spend, "child spend conflict");
                return Ok(());
            }
            let a = tx.current_mut(key)?;
            ensure!(!a.phase.is_terminal(), "attempt closed");
            a.child_spend.add(spend.calls, spend.tokens);
            action.child_spend = Some(spend);
            tx.writes.push(put(name, &action, revision)?);
            tx.save_attempt()?;
            tx.event(Some(key), "child_spend", None, json!({ "id": id, "spend": spend }))?;
            Ok(())
        })
    }

    fn start_action(tx: &mut Transaction<'_>, key: &AttemptKey, id: &str, digest: &str, child: Option<&ChildCall>) -> Result<()> {
        let name = action_key(key, id);
        ensure!(tx.ledger.state.get(NS, &name)?.is_none(), "action already dispatched");
        if let Some(binding) = tx.current(key)?.work {
            tx.writes.push(tx.ledger.guards()?.dispatch_guard(&tx.ledger.state, binding, &key.run_id)?);
        }
        let a = tx.current_mut(key)?;
        ensure!(a.phase == AttemptPhase::Running, "action admission closed");
        ensure!(a.pending_actions.len() < 256, "too many outstanding actions");
        a.pending_actions.push(id.into());
        tx.writes.push(put(name, &Action { digest: digest.into(), result: None, child: child.cloned(), child_spend: None }, 0)?);
        tx.save_attempt()?;
        tx.event(Some(key), "action_intent", None, json!({ "id": id, "digest": digest }))?;
        Ok(())
    }

    /// Records that the tool effect `id` of `key` ended with `outcome`, as
    /// shown by `source` if anything shows it: the one shape a tool's
    /// receipt has (`action_finished`).
    pub(crate) fn record_tool_receipt(
        &self,
        key: &AttemptKey,
        id: &str,
        outcome: crate::tools::types::ToolOutcome,
        source: Option<mmdb::context::RecordPin>,
    ) -> Result<()> {
        self.action_finished(key, id, json!({ "outcome": outcome, "source": source }))
    }

    pub fn action_finished(&self, key: &AttemptKey, id: &str, receipt: Value) -> Result<()> {
        ensure!(!receipt.is_null(), "missing action receipt");
        digest(&receipt)?;
        self.transaction(&key.run_id, None, |tx| {
            let name = action_key(key, id);
            let (mut action, rev) = get::<Action>(&self.state, &name)?.context("action was not dispatched")?;
            if let Some(result) = &action.result {
                ensure!(*result == receipt, "action receipt conflict");
                return Ok(());
            }
            let a = tx.current_mut(key)?;
            ensure!(a.pending_actions.iter().any(|p| p == id), "action is not pending");
            a.pending_actions.retain(|p| p != id);
            a.note_effect(id, receipt.get("outcome").and_then(Value::as_str).unwrap_or("confirmed"))?;
            action.result = Some(receipt.clone());
            tx.writes.push(put(name, &action, rev)?);
            tx.save_attempt()?;
            tx.event(Some(key), "action_receipt", None, json!({ "id": id, "receipt": receipt }))?;
            Ok(())
        })
    }

    pub fn artifact(&self, key: &AttemptKey, id: &str, content: &str) -> Result<ArtifactRef> {
        bounded_id(id)?;
        ensure!(content.len() <= MAX_FACT_BYTES, "artifact exceeds size limit");
        let pin = ArtifactRef {
            key: key.clone(),
            id: id.into(),
            revision: 1,
            digest: hash(content),
            bytes: content.len(),
        };
        self.transaction(&key.run_id, None, |tx| {
            let a = tx.current(key)?;
            if let Some(existing) = a.artifacts.iter().find(|f| f.id == id) {
                ensure!(existing == &pin, "artifact revision conflict");
                return Ok(existing.clone());
            }
            ensure!(!a.phase.is_terminal() && a.artifacts.len() < 64, "artifact admission closed");
            let name = format!("blob/{}", pin.digest);
            if self.state.get(NS, &name)?.is_none() {
                tx.writes.push(put(name, &content, 0)?);
            }
            tx.current_mut(key)?.artifacts.push(pin.clone());
            tx.save_attempt()?;
            tx.event(Some(key), "artifact_committed", None, serde_json::to_value(&pin)?)?;
            Ok(pin.clone())
        })
    }

    pub fn read_artifact(&self, pin: &ArtifactRef) -> Result<String> {
        let a = self.attempt(&pin.key)?.context("artifact attempt missing")?;
        ensure!(a.artifacts.contains(pin), "artifact revision unavailable");
        let (text, _) = get::<String>(&self.state, &format!("blob/{}", pin.digest))?.context("artifact content unavailable")?;
        ensure!(text.len() == pin.bytes && hash(&text) == pin.digest, "artifact content digest mismatch");
        Ok(text)
    }

    pub fn finish(&self, key: &AttemptKey, phase: AttemptPhase, report: AttemptReport) -> Result<AttemptRecord> {
        ensure!(phase.is_terminal() || phase == AttemptPhase::NeedsReconciliation, "invalid finish phase");
        digest(&report)?;
        let result = self.transaction(&key.run_id, None, |tx| {
            let Ok(prior) = tx.current(key) else {
                return Ok(None);
            };
            let is_same = ((prior.phase == phase || (prior.phase == AttemptPhase::NeedsReconciliation && !prior.pending_actions.is_empty()))
                && prior.report.as_ref().is_some_and(|r| same_json(r, &report)))
                || (phase == AttemptPhase::Settled
                    && prior.phase == AttemptPhase::Cancelled
                    && prior.report.as_ref().and_then(|r| r.observed_result.as_deref()).is_some_and(|r| same_json(r, &report)));
            if is_same {
                return Ok(Some(prior.clone()));
            }
            if prior.phase.is_terminal() {
                return Ok(None);
            }
            let next_phase = if !prior.pending_actions.is_empty() {
                AttemptPhase::NeedsReconciliation
            } else {
                phase
            };
            if next_phase == AttemptPhase::Settled {
                ensure!(
                    prior.acknowledged || prior.phase == AttemptPhase::Running || prior.native.is_some(),
                    "missing driver acknowledgement"
                );
            }
            let (final_phase, outcome) = if next_phase == AttemptPhase::Settled && prior.stop_requested && prior.handoff.is_none() {
                let error = "execution completed after cancellation";
                (
                    AttemptPhase::Cancelled,
                    AttemptReport {
                        error: Some(error.into()),
                        usage: report.usage.clone(),
                        model_calls: report.model_calls,
                        projection: report.projection,
                        terminal: Some(crate::agent::types::AgentEvent::Error { message: error.into() }),
                        observed_result: Some(Box::new(report.clone())),
                        ..Default::default()
                    },
                )
            } else {
                (next_phase, report.clone())
            };
            Self::transition_finish(tx, key, final_phase, outcome)?;
            tx.save_attempt()?;
            Ok(Some(tx.current(key)?.clone()))
        })?;
        result.context("stale_fence")
    }

    fn transition_finish(
        tx: &mut Transaction<'_>,
        key: &AttemptKey,
        phase: AttemptPhase,
        report: AttemptReport,
    ) -> Result<()> {
        let mut applicable = None;
        if phase.is_terminal() {
            let (work, unmetered) = {
                let cur = tx.current(key)?;
                (cur.work, cur.scope.unmetered)
            };
            if let Some(binding) = work {
                let (writes, current) =
                    tx.ledger.guards()?.settle(&tx.ledger.state, binding, &key.run_id, &report, unmetered)?;
                tx.writes.extend(writes);
                applicable = Some(current);
            }
        }
        let handoff_none = tx.current(key)?.handoff.is_none();
        {
            let a = tx.current_mut(key)?;
            a.work_report_applicable = applicable;
            a.phase = phase;
            a.report = Some(report);
            a.invalidate_approvals();
        }
        if phase.is_terminal() {
            if handoff_none {
                tx.release_lease(key)?;
            }
            if phase == AttemptPhase::Settled {
                let name = format!("last_success/{}", hash(&tx.head.session_id));
                let rev = tx.ledger.state.get(NS, &name)?.map_or(0, |r| r.revision);
                tx.writes.push(put(name, key, rev)?);
            }
        }
        let summary = {
            let cur = tx.current(key)?;
            json!({ "phase": phase, "artifacts": cur.artifacts, "pending_actions": cur.pending_actions })
        };
        let event = tx.event(Some(key), "attempt_outcome", None, summary)?;
        if phase.is_terminal() {
            let pending = PendingProjection { key: key.clone(), cursor: event.cursor, failed: 0 };
            tx.writes.push(put(format!("projection/{}", key.attempt_id), &pending, 0)?);
        }
        Ok(())
    }

    pub fn recent_success(&self, session_id: &str) -> Result<Option<AttemptRecord>> {
        match get::<AttemptKey>(&self.state, &format!("last_success/{}", hash(session_id)))? {
            Some((key, _)) => {
                let record = self.attempt(&key)?.context("successful attempt missing")?;
                ensure!(record.session_id == session_id && record.phase == AttemptPhase::Settled, "invalid success index");
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }
}

#[cfg(test)]
impl AttemptLedger {
    /// Leaves an open lease under `id` that no reader decodes, as a store
    /// another version wrote might hold (`true`), or removes it (`false`).
    pub(crate) fn plant_undecodable_lease(&self, id: &str, present: bool) -> Result<()> {
        let key = format!("open/{id}");
        let mutation = if present {
            StateMutation::Put { key: key.into_bytes(), value: json!("not a lease"), expected_revision: None }
        } else {
            StateMutation::Delete { key: key.into_bytes(), expected_revision: None }
        };
        self.state.apply(NS, vec![mutation])?;
        Ok(())
    }

    /// Puts `head` where the head of run `run_id` is kept, as a store
    /// holding something else there would, and returns what was there.
    pub(crate) fn plant_run_head(&self, run_id: &str, head: Value) -> Result<Value> {
        let key = head_key(run_id);
        let held = self.state.get(NS, &key)?.context("the run has a head")?.value;
        self.state.put(NS, &key, head)?;
        Ok(held)
    }

    /// Loses the stored text of the artifact `pin`, as a store that lost it
    /// would: reading it fails from now on.
    pub(crate) fn plant_lost_artifact(&self, pin: &ArtifactRef) -> Result<()> {
        let key = format!("blob/{}", pin.digest).into_bytes();
        self.state.apply(NS, vec![StateMutation::Delete { key, expected_revision: None }])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pending projection written as the pair `[key, cursor]`, before the
    /// ledger counted failed tries, still reads, with none failed.
    #[test]
    fn a_pending_projection_written_as_a_pair_still_reads() {
        let key = AttemptKey { run_id: "run".into(), attempt_id: "attempt".into(), fence: 1 };
        let read: PendingProjection = serde_json::from_value(json!([key, 7])).unwrap();
        assert_eq!((read.key, read.cursor, read.failed), (key, 7, 0));
    }
}
