use super::drivers::NativeBinding;
use super::inbox::{self, Claim, Delivery, InputKind, StepBatch};
use super::ledger::{
    ApprovalPhase, ApprovalRequest, ArtifactRef, AttemptLedger, AttemptPhase, AttemptReport, AttemptScope, ControlAction, ControlCommand,
    ControlStatus, LeaseConflict, OutcomeProjection,
};
use super::round::{RoundGuards, RoundOwner, Rounds};
use super::{HarnessSelection, RoutingDecision};
use crate::daemon::HumanMessageOrigin;
use crate::llm::types::ChatContentPart;
use crate::runtime::chat_requests::{self, ChatRequestReceipt};
use crate::runtime::run::{RunContext, RunKind};
use crate::runtime::store::RuntimeStore;
use miumiu_contracts::permission::{ApprovalDecision, EffectiveMode, InteractionMode, RequestKind, RuntimeMode};
use miumiu_core::{FeatureSnapshot, WorkBinding};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

struct HarnessEnv {
    _dir: TempDir,
    _store: Arc<RuntimeStore>,
    state: Arc<mmdb::StateStore>,
}

impl HarnessEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(RuntimeStore::open(dir.path().join("state")).unwrap());
        let state = store.shared_state();
        Self { _dir: dir, _store: store, state }
    }

    fn ws(&self, name: &str) -> std::path::PathBuf {
        let p = self._dir.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

fn run_ctx(run_id: &str, session: &str) -> RunContext {
    let mut ctx = RunContext::root(session, RunKind::Chat, &FeatureSnapshot::default());
    ctx.run_id = run_id.into();
    ctx.profile_revision = 1;
    ctx
}

fn decision_builtin() -> RoutingDecision {
    RoutingDecision {
        policy_version: 1,
        host: "local".into(),
        advice: None,
        selected: Some("builtin".into()),
        reason: "builtin_default".into(),
        candidates: vec![],
        workspace: None,
        profile_rev: None,
    }
}

fn scope_ws(ws: Option<&Path>, read_only: bool) -> AttemptScope {
    let interaction = if read_only { InteractionMode::Plan } else { InteractionMode::Default };
    AttemptScope {
        mode: EffectiveMode { interaction, ..Default::default() },
        workspace: ws.map(Path::to_path_buf),
        ..Default::default()
    }
}

fn native_binding(native_thread_id: &str) -> NativeBinding {
    NativeBinding {
        native_thread_id: native_thread_id.into(),
        turn_id: "turn-1".into(),
        profile_rev: "rev".into(),
        storage_id: "0".repeat(64),
    }
}

fn receipt(run_id: &str, session: &str, msg: &str, req: &str, text: &str) -> ChatRequestReceipt {
    let parts = vec![ChatContentPart::text(text)];
    let digest = chat_requests::content_digest(&parts, &parts).unwrap();
    ChatRequestReceipt {
        schema_version: 1,
        session_id: session.into(),
        message_id: msg.into(),
        request_id: req.into(),
        run: run_ctx(run_id, session),
        content_digest: digest,
    }
}

#[test]
fn ledger_fencing_approvals_actions_reconciliation_and_leases() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let ws1 = env.ws("ws1");
    let ws2 = env.ws("ws2");

    let run1 = run_ctx("run-1", "sess-1");
    let a1 = ledger
        .dispatch(&run1, None, decision_builtin(), scope_ws(Some(&ws1), false))
        .unwrap();
    assert_eq!(a1.key.fence, 1);
    assert!(ledger
        .dispatch(&run1, None, decision_builtin(), scope_ws(Some(&ws1), false))
        .unwrap_err()
        .to_string()
        .contains("stale_fence"));

    let a1 = ledger.accepted(&a1.key, Some(native_binding("t1"))).unwrap();
    assert_eq!(a1.phase, AttemptPhase::Running);
    assert!(ledger.accepted(&a1.key, Some(native_binding("t2"))).is_err());

    let err = ledger
        .dispatch(&run_ctx("run-1b", "sess-1"), None, decision_builtin(), scope_ws(Some(&ws2), false))
        .unwrap_err();
    assert_eq!(err.downcast_ref::<LeaseConflict>().unwrap().reason, "session_busy");

    let err = ledger
        .dispatch(&run_ctx("run-2", "sess-2"), None, decision_builtin(), scope_ws(Some(&ws1), false))
        .unwrap_err();
    assert_eq!(err.downcast_ref::<LeaseConflict>().unwrap().reason, "workspace_busy");

    let future = chrono::Utc::now().timestamp_millis() + 60_000;
    let write = ApprovalRequest { id: "ap-1", digest: "dig-1", kind: RequestKind::FileChange, subject: "write:abc", description: "write file", expires_at_ms: future };
    ledger.request_approval(&a1.key, &write).unwrap();
    let rec = ledger
        .control(
            &a1.key,
            &ControlCommand {
                command_id: "cmd-app".into(),
                control_revision: a1.control_revision,
                action: ControlAction::Decide { approval_id: "ap-1".into(), action_digest: "dig-1".into(), decision: ApprovalDecision::Accept },
            },
        )
        .unwrap();
    assert_eq!(rec.status, ControlStatus::Accepted);
    ledger.release_approval(&a1.key, "ap-1", "dig-1", None).unwrap();
    assert!(ledger.release_approval(&a1.key, "ap-1", "dig-1", None).is_err());

    let ext = AttemptReport { projection: Some(OutcomeProjection::Answer), ..Default::default() };
    let recon = ledger.finish(&a1.key, AttemptPhase::Settled, ext).unwrap();
    assert_eq!(recon.phase, AttemptPhase::NeedsReconciliation);
    assert_eq!(
        ledger
            .control(
                &a1.key,
                &ControlCommand {
                    command_id: "cmd-bad-rec".into(),
                    control_revision: recon.control_revision,
                    action: ControlAction::Reconcile {
                        outcome: AttemptPhase::Settled,
                        evidence: "missing answer".into(),
                        actor: "op".into(),
                    },
                },
            )
            .unwrap()
            .status,
        ControlStatus::Blocked
    );

    let run3 = run_ctx("run-3", "sess-3");
    let a3 = ledger.dispatch(&run3, None, decision_builtin(), scope_ws(Some(&ws2), true)).unwrap();
    let a3 = ledger.accepted(&a3.key, None).unwrap();
    ledger.action_started(&a3.key, "act-1", "d-1", None).unwrap();
    assert!(ledger.action_started(&a3.key, "act-1", "d-1", None).is_err());
    let pin = ledger.artifact(&a3.key, "answer", "final answer").unwrap();
    let a3 = ledger
        .finish(
            &a3.key,
            AttemptPhase::Settled,
            AttemptReport { projection: Some(OutcomeProjection::Answer), artifact: Some(pin), ..Default::default() },
        )
        .unwrap();
    assert_eq!(a3.phase, AttemptPhase::NeedsReconciliation);

    let ctrl = ledger
        .control(
            &a3.key,
            &ControlCommand {
                command_id: "cmd-rec".into(),
                control_revision: a3.control_revision,
                action: ControlAction::Reconcile { outcome: AttemptPhase::Settled, evidence: "ok".into(), actor: "op".into() },
            },
        )
        .unwrap();
    assert_eq!(ctrl.status, ControlStatus::Accepted);
    assert_eq!(ledger.pending_projections().unwrap().len(), 1);
    ledger.ack_projection(&a3.key).unwrap();
    assert!(ledger.pending_projections().unwrap().is_empty());

    // A builtin attempt cannot survive a daemon restart: with no tool effect in doubt it
    // ends Interrupted and frees its leases; an unreceipted tool effect still needs
    // reconciliation.
    let run4 = run_ctx("run-4", "sess-4");
    let a4 = ledger.dispatch(&run4, None, decision_builtin(), scope_ws(Some(&ws2), false)).unwrap();
    let ws3 = tempfile::tempdir().unwrap();
    let run6 = run_ctx("run-6", "sess-6");
    let a6 = ledger.dispatch(&run6, None, decision_builtin(), scope_ws(Some(ws3.path()), false)).unwrap();
    let a6 = ledger.accepted(&a6.key, None).unwrap();
    ledger.action_started(&a6.key, "act-6", "d-6", None).unwrap();
    let recovered = ledger.recover().unwrap();
    assert!(recovered.iter().any(|r| r.key == a4.key && r.phase == AttemptPhase::Interrupted));
    assert!(recovered.iter().any(|r| r.key == a6.key && r.phase == AttemptPhase::NeedsReconciliation));
    assert!(ledger.pending_projections().unwrap().iter().any(|a| a.key == a4.key));
    assert!(ledger.dispatch(&run_ctx("run-5", "sess-4"), None, decision_builtin(), scope_ws(Some(&ws2), false)).is_ok());
}

/// After a restart, an attempt outside the daemon whose driver cannot tell
/// what became of it (an ACP agent's) ends interrupted if it ran in plan,
/// having changed nothing, and otherwise awaits the owner, however far it
/// got; one whose driver can tell awaits that driver's observation (§5.8).
/// One cut off in dispatch is not marked as never begun.
#[test]
fn a_restart_ends_an_unobservable_attempt_by_what_it_may_have_changed() {
    use super::ledger::{AttemptEffects, RestartPolicy};
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let dispatched = |run: &str, observable: bool, effects: AttemptEffects, accepted: bool| {
        let restart = RestartPolicy { in_process: false, observable, effects };
        let scope = AttemptScope { restart, ..scope_ws(Some(&env.ws(run)), effects == AttemptEffects::ReadOnly) };
        let attempt = ledger.dispatch(&run_ctx(run, run), None, decision_builtin(), scope).unwrap();
        if accepted {
            ledger.accepted(&attempt.key, Some(native_binding(run))).unwrap();
        }
        attempt.key
    };
    let read_only = dispatched("read-only", false, AttemptEffects::ReadOnly, true);
    let unaccepted = dispatched("unaccepted", false, AttemptEffects::ReadOnly, false);
    let may_write = dispatched("may-write", false, AttemptEffects::MayWrite, true);
    let observable = dispatched("observable", true, AttemptEffects::ReadOnly, true);
    let recovered = ledger.recover().unwrap();
    let phase = |key: &super::ledger::AttemptKey| recovered.iter().find(|r| r.key == *key).map(|r| r.phase);
    assert_eq!(phase(&read_only), Some(AttemptPhase::Interrupted));
    assert_eq!(phase(&unaccepted), Some(AttemptPhase::Interrupted));
    // Its process may have taken the prompt, so it is not taken as never begun.
    let cut_off = recovered.iter().find(|r| r.key == unaccepted).and_then(|r| r.report.clone()).unwrap();
    assert!(!cut_off.not_started && !cut_off.never_started(), "{cut_off:?}");
    assert_eq!(phase(&may_write), Some(AttemptPhase::NeedsReconciliation));
    assert_eq!(phase(&observable), Some(AttemptPhase::NeedsReconciliation));
}

/// An attempt works beside the leases of the attempts whose agent calls it
/// runs for, up the chain: each waits for its call. Every other lease in
/// the workspace still refuses it: another session's, and a sibling call
/// of the same parent left in doubt.
#[test]
fn a_child_attempt_works_beside_its_callers_leases_only() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let ws = env.ws("shared");
    let writes = || scope_ws(Some(&ws), false);
    let called_by = |parent: &super::ledger::AttemptKey| AttemptScope { parent: Some(parent.clone()), ..writes() };
    let refused = |run: &str, scope: AttemptScope| {
        let error = ledger.dispatch(&run_ctx(run, run), None, decision_builtin(), scope).unwrap_err();
        let conflict = error.downcast_ref::<LeaseConflict>().expect("a lease refuses it");
        (conflict.reason, conflict.owner.clone())
    };

    let parent = ledger.dispatch(&run_ctx("parent", "parent"), None, decision_builtin(), writes()).unwrap();
    assert_eq!(refused("elsewhere", writes()), ("workspace_busy", parent.key.clone()));
    let child = ledger.dispatch(&run_ctx("child", "child"), None, decision_builtin(), called_by(&parent.key)).unwrap();
    let grandchild = ledger.dispatch(&run_ctx("grandchild", "grandchild"), None, decision_builtin(), called_by(&child.key)).unwrap();
    ledger.finish(&grandchild.key, AttemptPhase::Failed, AttemptReport::error("done")).unwrap();

    let doubt = ledger.finish(&child.key, AttemptPhase::NeedsReconciliation, AttemptReport::error("lost")).unwrap();
    assert_eq!(doubt.phase, AttemptPhase::NeedsReconciliation);
    assert_eq!(refused("sibling", called_by(&parent.key)), ("workspace_busy", child.key.clone()));
}

/// The effects a run's attempts completed add up across a handoff: the
/// successor's and those of the attempt it took over from, whatever their
/// receipts said; none before the run dispatched an attempt.
#[test]
fn a_runs_completed_effects_add_up_across_a_handoff() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let run = run_ctx("handed", "handed");
    assert_eq!(ledger.run_completed_effects("handed").unwrap(), 0);
    let effect = |key: &super::ledger::AttemptKey, id: &str, outcome: &str| {
        ledger.action_started(key, id, &format!("digest-{id}"), None).unwrap();
        ledger.action_finished(key, id, serde_json::json!({"outcome": outcome})).unwrap();
    };
    let first = ledger.dispatch(&run, None, decision_builtin(), scope_ws(None, false)).unwrap();
    let first = ledger.accepted(&first.key, None).unwrap();
    effect(&first.key, "write", "succeeded");
    let action = ControlAction::Handoff { profile_id: "builtin".into(), reason: "the owner moved it".into() };
    let command = ControlCommand { command_id: "hand-over".into(), control_revision: first.control_revision, action };
    // What the coordinator's preflight found: the run's cursor and the target profile's revision.
    let preflight = (ledger.snapshot("handed").unwrap().unwrap().last_cursor, Some("revision-1".to_string()));
    assert_eq!(ledger.control_preflight(&first.key, &command, Some(preflight)).unwrap().status, ControlStatus::Accepted);
    ledger.finish(&first.key, AttemptPhase::Cancelled, AttemptReport::error("handed over")).unwrap();
    let second = ledger.dispatch(&run, Some(&first.key), decision_builtin(), scope_ws(None, false)).unwrap();
    let second = ledger.accepted(&second.key, None).unwrap();
    effect(&second.key, "retry", "failed_no_effect");
    ledger.finish(&second.key, AttemptPhase::Failed, AttemptReport::error("failed")).unwrap();

    assert_eq!(ledger.current("handed").unwrap().unwrap().completed_effects, 1);
    assert_eq!(ledger.run_completed_effects("handed").unwrap(), 2);
}

/// What an agent call spent is charged to the attempt whose action made
/// it, once: the same charge made again changes nothing, another for the
/// same action is refused, and an action that makes no call takes none.
/// The run's spend counts the charges with the attempt's own; an unknown
/// charge leaves its count unknown.
#[test]
fn a_childs_spend_is_charged_to_its_parents_action_once() {
    use super::ledger::Spend;
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    // As a turn's first attempt inherits: nothing spent before it.
    let scope = AttemptScope { prior: Spend::zero(), ..scope_ws(None, false) };
    let a = ledger.dispatch(&run_ctx("charged", "charged"), None, decision_builtin(), scope).unwrap();
    let a = ledger.accepted(&a.key, None).unwrap();
    for (id, child) in [("call-1", true), ("call-2", true), ("write-1", false)] {
        let call = child.then(|| miumiu_contracts::harness::ChildCall::of("charged", id));
        ledger.action_started(&a.key, id, "digest", call.as_ref()).unwrap();
    }
    let spend = Spend { calls: Some(3), tokens: Some(400) };
    ledger.record_child_spend(&a.key, "call-1", spend).unwrap();
    ledger.record_child_spend(&a.key, "call-1", spend).unwrap();
    assert!(ledger.record_child_spend(&a.key, "call-1", Spend { calls: Some(1), tokens: Some(1) }).is_err());
    assert!(ledger.record_child_spend(&a.key, "write-1", spend).is_err());
    assert_eq!(ledger.current("charged").unwrap().unwrap().child_spend, spend);
    assert_eq!(ledger.run_spend("charged").unwrap(), spend);

    ledger.record_child_spend(&a.key, "call-2", Spend { calls: Some(1), tokens: None }).unwrap();
    assert_eq!(ledger.run_spend("charged").unwrap(), Spend { calls: Some(4), tokens: None });
}

/// The owner's acceptance for the session of a request a child call's
/// attempt made is kept under the root session its scope names, the session
/// the owner answered in, not under the child's own session; an attempt in
/// no child session keeps it under its own.
#[test]
fn a_childs_acceptance_for_the_session_is_kept_under_its_root_session() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let parent = ledger.dispatch(&run_ctx("root-run", "root"), None, decision_builtin(), scope_ws(None, false)).unwrap();
    assert_eq!(parent.root_session(), "root");
    let scope = AttemptScope { root_session: Some("root".into()), ..scope_ws(None, false) };
    let child = ledger.dispatch(&run_ctx("child-run", "child"), None, decision_builtin(), scope).unwrap();
    let child = ledger.accepted(&child.key, None).unwrap();
    let expires_at_ms = chrono::Utc::now().timestamp_millis() + 60_000;
    let request = ApprovalRequest { id: "ap-1", digest: "dig", kind: RequestKind::FileChange, subject: "write:abc", description: "write a file", expires_at_ms };
    ledger.request_approval(&child.key, &request).unwrap();
    let action = ControlAction::Decide { approval_id: "ap-1".into(), action_digest: "dig".into(), decision: ApprovalDecision::AcceptForSession };
    let command = ControlCommand { command_id: "for-session".into(), control_revision: ledger.current("child-run").unwrap().unwrap().control_revision, action };
    assert_eq!(ledger.control(&child.key, &command).unwrap().status, ControlStatus::Accepted);
    assert!(ledger.session_consents("root", "write:abc").unwrap());
    assert!(!ledger.session_consents("child", "write:abc").unwrap());
}

/// The owner answers an approval with a decision, and the attempt keeps the
/// answer with what was asked. Accepting for the session also keeps the
/// owner's consent to the subject for the session; cancelling declines and
/// stops the attempt. Forgetting the session drops its consents.
#[test]
fn an_approval_takes_each_decision() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let run = run_ctx("run-decide", "sess-decide");
    let a = ledger.dispatch(&run, None, decision_builtin(), scope_ws(None, false)).unwrap();
    let a = ledger.accepted(&a.key, None).unwrap();
    let expires_at_ms = chrono::Utc::now().timestamp_millis() + 60_000;
    for (id, subject) in [("ap-1", "shell:abc"), ("ap-2", "shell:abc"), ("ap-3", "write:def"), ("ap-4", "shell:ghi")] {
        let request = ApprovalRequest { id, digest: "dig", kind: RequestKind::Command, subject, description: "run a command", expires_at_ms };
        ledger.request_approval(&a.key, &request).unwrap();
    }
    let decide = |command: &str, id: &str, decision| {
        let control_revision = ledger.current(&run.run_id).unwrap().unwrap().control_revision;
        let action = ControlAction::Decide { approval_id: id.into(), action_digest: "dig".into(), decision };
        ledger.control(&a.key, &ControlCommand { command_id: command.into(), control_revision, action })
    };
    let approval = |id: &str| ledger.current(&run.run_id).unwrap().unwrap().approvals.into_iter().find(|g| g.approval_id == id).unwrap();

    assert_eq!(decide("decline", "ap-1", ApprovalDecision::Decline).unwrap().status, ControlStatus::Accepted);
    assert_eq!(decide("accept", "ap-2", ApprovalDecision::Accept).unwrap().status, ControlStatus::Accepted);
    let (declined, accepted) = (approval("ap-1"), approval("ap-2"));
    assert_eq!((declined.phase, declined.decision), (ApprovalPhase::Denied, Some(ApprovalDecision::Decline)));
    assert_eq!((accepted.phase, accepted.decision), (ApprovalPhase::Approved, Some(ApprovalDecision::Accept)));
    assert_eq!((accepted.kind, accepted.subject.as_str()), (RequestKind::Command, "shell:abc"));
    assert!(!ledger.session_consents("sess-decide", "shell:abc").unwrap(), "a single accept is no consent for the session");

    assert_eq!(decide("for-session", "ap-3", ApprovalDecision::AcceptForSession).unwrap().status, ControlStatus::Accepted);
    let for_session = approval("ap-3");
    assert_eq!((for_session.phase, for_session.decision), (ApprovalPhase::Approved, Some(ApprovalDecision::AcceptForSession)));
    assert!(ledger.session_consents("sess-decide", "write:def").unwrap());
    assert!(!ledger.session_consents("sess-decide", "shell:abc").unwrap() && !ledger.session_consents("another", "write:def").unwrap());

    let receipt = decide("cancel", "ap-4", ApprovalDecision::Cancel).unwrap();
    assert_eq!((receipt.status, receipt.phase), (ControlStatus::Accepted, AttemptPhase::Stopping));
    let cancelled = approval("ap-4");
    assert_eq!((cancelled.phase, cancelled.decision), (ApprovalPhase::Denied, Some(ApprovalDecision::Cancel)));
    let stopping = ledger.current(&run.run_id).unwrap().unwrap();
    assert!(stopping.stop_requested);
    assert_eq!(approval("ap-3").phase, ApprovalPhase::Invalidated, "a stopping attempt leaves no approval open");

    ledger.forget_session("sess-decide").unwrap();
    assert!(!ledger.session_consents("sess-decide", "write:def").unwrap(), "forgetting the session drops its consents");

    // On the wire a decision is one control; approve and deny are gone.
    let decided = serde_json::json!({"kind": "decide", "approval_id": "ap-1", "action_digest": "dig", "decision": "acceptForSession"});
    assert!(matches!(serde_json::from_value(decided).unwrap(), ControlAction::Decide { decision: ApprovalDecision::AcceptForSession, .. }));
    for old in ["approve", "deny"] {
        let action = serde_json::json!({"kind": old, "approval_id": "ap-1", "action_digest": "dig"});
        assert!(serde_json::from_value::<ControlAction>(action).is_err(), "{old}");
    }
}

/// The ledger announces what starts and stops waiting for the owner once it
/// is committed: a request (asked again with the same parameters, it is no
/// new request), the owner's answer, an approval that expired, and one left
/// open when its attempt stopped.
#[test]
fn the_ledger_announces_what_starts_and_stops_waiting() {
    use super::ledger::{ApprovalNotice, PendingApproval};
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let mut notices = ledger.subscribe_approvals();
    let run = run_ctx("run-notices", "sess-notices");
    let a = ledger.dispatch(&run, None, decision_builtin(), scope_ws(None, false)).unwrap();
    let a = ledger.accepted(&a.key, None).unwrap();
    let expires_at_ms = chrono::Utc::now().timestamp_millis() + 60_000;
    let request = |id| ApprovalRequest { id, digest: "dig", kind: RequestKind::Command, subject: "shell:abc", description: "run a command", expires_at_ms };
    for id in ["ap-1", "ap-2", "ap-3", "ap-1"] {
        ledger.request_approval(&a.key, &request(id)).unwrap();
    }
    let resolved = |id: &str, decision| ApprovalNotice::Resolved {
        key: a.key.clone(),
        session_id: "sess-notices".into(),
        approval_id: id.into(),
        decision,
    };
    let mut announced = Vec::new();
    while let Ok(notice) = notices.try_recv() {
        announced.push(notice);
    }
    let asked: Vec<_> = announced
        .iter()
        .map(|notice| match notice {
            ApprovalNotice::Requested(PendingApproval { key, session_id, approval, .. }) => {
                assert_eq!((key, session_id.as_str(), approval.phase), (&a.key, "sess-notices", ApprovalPhase::Pending));
                approval.approval_id.as_str()
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(asked, ["ap-1", "ap-2", "ap-3"]);

    let control_revision = ledger.current(&run.run_id).unwrap().unwrap().control_revision;
    let action = ControlAction::Decide { approval_id: "ap-1".into(), action_digest: "dig".into(), decision: ApprovalDecision::Decline };
    ledger.control(&a.key, &ControlCommand { command_id: "decline".into(), control_revision, action }).unwrap();
    assert_eq!(notices.try_recv().unwrap(), resolved("ap-1", Some(ApprovalDecision::Decline)));
    ledger.invalidate_approval(&a.key, "ap-2", "dig", "expired").unwrap();
    assert_eq!(notices.try_recv().unwrap(), resolved("ap-2", None));
    let control_revision = ledger.current(&run.run_id).unwrap().unwrap().control_revision;
    ledger.control(&a.key, &ControlCommand { command_id: "stop".into(), control_revision, action: ControlAction::Cancel }).unwrap();
    assert_eq!(notices.try_recv().unwrap(), resolved("ap-3", None));
    assert!(notices.try_recv().is_err(), "nothing else changed");
}

/// A report's projection keeps the names it was persisted under when it was
/// a string.
#[test]
fn an_outcome_projection_keeps_its_persisted_names() {
    for (projection, name) in [(OutcomeProjection::Live, "builtin"), (OutcomeProjection::Answer, "external")] {
        let report = AttemptReport { projection: Some(projection), ..Default::default() };
        assert_eq!(serde_json::to_value(&report).unwrap()["projection"], name);
        let read: AttemptReport = serde_json::from_value(serde_json::json!({ "projection": name })).unwrap();
        assert_eq!(read.projection, Some(projection));
    }
    assert!(serde_json::to_value(AttemptReport::default()).unwrap()["projection"].is_null());
}

const ROUND_NS: &str = "test.round_v1";

/// A round owner's guards, scripted: the round authorizes its runs until the
/// test revokes it, and every write lands in one namespace the test reads.
#[derive(Default)]
struct FakeGuards {
    revoked: std::sync::atomic::AtomicBool,
}

impl FakeGuards {
    fn revoke(&self, revoked: bool) {
        self.revoked.store(revoked, std::sync::atomic::Ordering::SeqCst);
    }

    fn authorizes(&self) -> bool {
        !self.revoked.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn write(state: &mmdb::StateStore, key: &str, value: serde_json::Value) -> anyhow::Result<mmdb::NamespacedStateMutation> {
        let revision = state.get(ROUND_NS, key)?.map_or(0, |row| row.revision);
        Ok(mmdb::NamespacedStateMutation::new(
            ROUND_NS,
            mmdb::StateMutation::Put { key: key.as_bytes().to_vec(), value, expected_revision: Some(revision) },
        ))
    }
}

impl RoundGuards for FakeGuards {
    fn dispatch_guard(&self, state: &mmdb::StateStore, _: WorkBinding, run: &str) -> anyhow::Result<mmdb::NamespacedStateMutation> {
        anyhow::ensure!(self.authorizes(), "round no longer authorizes {run}");
        Self::write(state, "fence", serde_json::json!(run))
    }

    fn reserve_unmetered(&self, state: &mmdb::StateStore, round: WorkBinding) -> anyhow::Result<mmdb::NamespacedStateMutation> {
        Self::write(state, "reserved", serde_json::json!(round.work_id))
    }

    fn settle(
        &self,
        state: &mmdb::StateStore,
        _: WorkBinding,
        run: &str,
        report: &AttemptReport,
        unmetered: bool,
    ) -> anyhow::Result<(Vec<mmdb::NamespacedStateMutation>, bool)> {
        let mut writes = vec![Self::write(state, "fence", serde_json::json!(run))?];
        if unmetered {
            writes.push(Self::write(state, "usage", serde_json::to_value(&report.usage)?)?);
        }
        Ok((writes, self.authorizes()))
    }
}

fn round_binding() -> WorkBinding {
    WorkBinding {
        work_id: miumiu_core::WorkId::new(),
        cycle_no: 1,
        assignment_id: miumiu_core::AssignmentId::new(),
        assignment_generation: 1,
    }
}

fn round_run(run_id: &str, binding: WorkBinding) -> RunContext {
    let mut run = run_ctx(run_id, &format!("worker-{run_id}"));
    run.work = Some(binding);
    run
}

fn round_row(env: &HarnessEnv, key: &str) -> Option<(serde_json::Value, u64)> {
    env.state.get(ROUND_NS, key).unwrap().map(|row| (row.value, row.revision))
}

/// What waits for the owner is each pending approval of a running attempt,
/// a Work round's with the round it runs and in the round's session; an
/// answered approval no longer waits.
#[test]
fn a_rounds_approval_waits_with_its_round() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), Some(Arc::new(FakeGuards::default())));
    let expires_at_ms = chrono::Utc::now().timestamp_millis() + 60_000;
    let ask = |run: &RunContext, ids: &[&str]| {
        let a = ledger.dispatch(run, None, decision_builtin(), scope_ws(None, false)).unwrap();
        let a = ledger.accepted(&a.key, None).unwrap();
        for id in ids {
            let request = ApprovalRequest { id, digest: "dig", kind: RequestKind::Command, subject: "shell:abc", description: "run a command", expires_at_ms };
            ledger.request_approval(&a.key, &request).unwrap();
        }
        a.key
    };
    let binding = round_binding();
    ask(&run_ctx("run-chat", "sess-chat"), &["ap-chat"]);
    let round = ask(&round_run("run-round", binding), &["ap-round", "ap-answered"]);
    let control_revision = ledger.current("run-round").unwrap().unwrap().control_revision;
    let action = ControlAction::Decide { approval_id: "ap-answered".into(), action_digest: "dig".into(), decision: ApprovalDecision::Accept };
    ledger.control(&round, &ControlCommand { command_id: "accept".into(), control_revision, action }).unwrap();

    let mut waiting: Vec<_> = ledger
        .pending_approvals()
        .unwrap()
        .into_iter()
        .map(|pending| (pending.approval.approval_id, pending.session_id, pending.work))
        .collect();
    waiting.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        waiting,
        [("ap-chat".to_owned(), "sess-chat".to_owned(), None), ("ap-round".to_owned(), "worker-run-round".to_owned(), Some(binding))]
    );
}

/// The ledger commits a round's guard with every write that lets an attempt
/// act, so a round that no longer authorizes its run refuses the dispatch, the
/// model call and the tool effect; a terminal attempt records its unmetered
/// usage and whether the round takes its report in the same commit.
#[test]
fn round_guards_refuse_a_revoked_round_and_settle_usage_with_the_outcome() {
    let env = HarnessEnv::new();
    let guards = Arc::new(FakeGuards::default());
    let ledger = AttemptLedger::new(env.state.clone(), Some(guards.clone()));
    let binding = round_binding();
    // An attempt nobody meters in process: its dispatch reserves the round's meter.
    let unmetered = AttemptScope { unmetered: true, ..scope_ws(None, true) };
    let a = ledger.dispatch(&round_run("round-1", binding), None, decision_builtin(), unmetered).unwrap();
    assert_eq!(round_row(&env, "fence").unwrap().0, "round-1");
    assert!(round_row(&env, "reserved").is_some());
    let a = ledger.accepted(&a.key, Some(native_binding("t1"))).unwrap();

    guards.revoke(true);
    for refused in [
        ledger.model_intent(&a.key, "model-1", serde_json::json!({}), vec![]),
        ledger.action_started(&a.key, "act-1", "digest-1", None),
        ledger.dispatch(&round_run("round-2", binding), None, decision_builtin(), scope_ws(None, true)).map(drop),
    ] {
        assert!(refused.unwrap_err().to_string().contains("no longer authorizes"));
    }
    let current = ledger.attempt(&a.key).unwrap().unwrap();
    assert!(current.pending_actions.is_empty() && current.model_calls == 0);
    assert!(ledger.snapshot("round-2").unwrap().is_none(), "a refused dispatch leaves no attempt");
    let open: Vec<_> = ledger.unresolved().unwrap().into_iter().map(|a| a.key).collect();
    assert_eq!(open, [a.key.clone()], "nor a lease");

    guards.revoke(false);
    let usage = crate::agent::types::TokenUsage { input_tokens: 30, output_tokens: 12, total_tokens: 42, ..Default::default() };
    let settled = ledger
        .finish(&a.key, AttemptPhase::Settled, AttemptReport { usage: Some(usage.clone()), ..Default::default() })
        .unwrap();
    assert_eq!((settled.phase, settled.work_report_applicable), (AttemptPhase::Settled, Some(true)));
    assert_eq!(round_row(&env, "usage").unwrap().0, serde_json::to_value(&usage).unwrap());

    // A metered attempt reserves nothing and leaves its usage to its meter;
    // after a revocation the round no longer takes its report.
    let reserved = round_row(&env, "reserved").unwrap().1;
    let metered = ledger.dispatch(&round_run("round-3", binding), None, decision_builtin(), scope_ws(None, true)).unwrap();
    ledger.accepted(&metered.key, None).unwrap();
    guards.revoke(true);
    let failed = ledger.finish(&metered.key, AttemptPhase::Failed, AttemptReport::error("stopped")).unwrap();
    assert_eq!(failed.work_report_applicable, Some(false));
    assert_eq!(round_row(&env, "fence").unwrap().0, "round-3");
    assert_eq!(round_row(&env, "reserved").unwrap().1, reserved);
    assert_eq!(round_row(&env, "usage").unwrap().0, serde_json::to_value(&usage).unwrap());
}

/// Without a round owner (a bundle that compiles no Work), a write bound to a
/// round fails instead of skipping the owner's guard.
#[test]
fn a_ledger_without_round_guards_refuses_round_attempts() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let error = ledger.dispatch(&round_run("round-1", round_binding()), None, decision_builtin(), scope_ws(None, true)).unwrap_err();
    assert!(error.to_string().contains("Work owner unavailable"));
    assert!(ledger.snapshot("round-1").unwrap().is_none());
    assert!(ledger.dispatch(&run_ctx("chat-1", "chat"), None, decision_builtin(), scope_ws(None, true)).is_ok());
}

/// A round owner that records what it was asked to reconcile and, like Work,
/// acknowledges the attempt's projection once the round took the outcome.
#[derive(Default)]
struct FakeRounds {
    reconciled: std::sync::Mutex<Vec<super::ledger::AttemptKey>>,
}

#[async_trait::async_trait]
impl Rounds for FakeRounds {
    fn meter(&self, _: WorkBinding, _: &miumiu_contracts::work::WorkBudget) -> anyhow::Result<super::round::RoundMeter> {
        Ok(super::round::RoundMeter { settled: super::ledger::Spend::zero(), in_flight: false, exhausted: false })
    }

    fn reopen(self: Arc<Self>, _: &super::ledger::AttemptRecord) -> anyhow::Result<Arc<dyn RoundOwner>> {
        anyhow::bail!("this owner runs no live round")
    }

    async fn reconcile(&self, ledger: &AttemptLedger, attempt: &super::ledger::AttemptRecord) -> anyhow::Result<()> {
        self.reconciled.lock().unwrap().push(attempt.key.clone());
        ledger.ack_projection(&attempt.key)
    }
}

/// A round's attempt on fresh stores whose effect was in doubt, decided
/// by the owner's reconciliation in the ledger: its projection is pending,
/// for the round's owner to take.
struct ReconciledRound {
    _dir: TempDir,
    store: Arc<RuntimeStore>,
    context: Arc<crate::runtime::context::ContextCoordinator>,
    ledger: AttemptLedger,
    runs: crate::runtime::run::RunEngine,
    run: RunContext,
    attempt: super::ledger::AttemptRecord,
}

async fn reconciled_round() -> ReconciledRound {
    let dir = tempfile::tempdir().unwrap();
    let database = Arc::new(mmdb::Database::create(dir.path().join("context")).unwrap());
    let store = Arc::new(RuntimeStore::open(dir.path().join("runtime")).unwrap());
    let context = crate::runtime::context::ContextCoordinator::new(database, store.clone()).unwrap();
    let ledger = AttemptLedger::new(store.shared_state(), Some(Arc::new(FakeGuards::default())));
    let runs = crate::runtime::run::RunEngine::new(store.clone());
    // The round's run is reserved the way Work reserves it, authorized by a chat message.
    let chat = RunContext::chat("front", &crate::features::standard_snapshot());
    let record = crate::runtime::conversation::ConversationTurnRecord::new("front", &chat.run_id, RunKind::Chat, "start the round");
    let authorization = context.begin_turn(chat, vec![ChatContentPart::text("start the round")], record, None).await.unwrap();
    let mut run = RunContext::root("worker-round", RunKind::Work, &FeatureSnapshot::default());
    run.work = Some(round_binding());
    let input = crate::runtime::execution::ExecutionInput {
        predecessor_run: None, plan_grant: None, continuation_sources: vec![], resume_child: None, environment_id: None,
        schema_version: 1, run: run.clone(), spec_revision: 1, control_revision: 1,
        authorization_source: authorization.user.pin.clone(), goal: "settle the round".into(),
        constraints: vec![], requirements: Default::default(), inputs: vec![],
    };
    runs.reserve_work(&input).unwrap().apply_with(&store.shared_state(), vec![]).unwrap();
    // Its attempt ended with an effect in doubt, then a reconciliation decided it.
    let a = ledger.dispatch(&run, None, decision_builtin(), scope_ws(None, false)).unwrap();
    ledger.accepted(&a.key, None).unwrap();
    ledger.action_started(&a.key, "act-1", "digest-1", None).unwrap();
    let a = ledger.finish(&a.key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
    assert_eq!(a.phase, AttemptPhase::NeedsReconciliation);
    let receipt = ledger
        .control(&a.key, &ControlCommand {
            command_id: "reconcile-1".into(),
            control_revision: a.control_revision,
            action: ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "the write did not land".into(), actor: "owner".into() },
        })
        .unwrap();
    assert_eq!(receipt.status, ControlStatus::Accepted);
    ReconciledRound { _dir: dir, store, context, ledger, runs, run, attempt: a }
}

/// When a reconciliation decides a round's attempt, the ledger projects the
/// outcome into the run record and hands the round to its owner before the
/// attempt's turn may end; with no owner the projection stays pending for the
/// owner to pick up at startup.
#[tokio::test]
async fn a_reconciled_round_attempt_is_handed_to_the_round_owner() {
    let ReconciledRound { _dir, context, ledger, runs, run, attempt: a, .. } = reconciled_round().await;
    let error = ledger.project_control(&runs, &context, None, &a.key).await.unwrap_err();
    assert!(error.to_string().contains("Work owner unavailable"));
    assert!(ledger.pending_projections().unwrap().iter().any(|p| p.key == a.key));

    let rounds = FakeRounds::default();
    ledger.project_control(&runs, &context, Some(&rounds), &a.key).await.unwrap();
    assert_eq!(*rounds.reconciled.lock().unwrap(), [a.key.clone()]);
    assert!(ledger.pending_projections().unwrap().is_empty());
    let projected = runs.get_run(&run.run_id).unwrap().unwrap();
    assert_eq!(projected.status, crate::runtime::run::RunStatus::Failed);
}

/// An observation projects a round's decided outcome itself though the
/// projection retry holds it (as a projection of it that failed hands it
/// over): the retry projects only the harness's outcomes, and lets a
/// round's go at its first try, so leaving it to the retry would project
/// nothing. The round's owner takes the outcome and the projection is
/// done. Only an outcome the retry holds and projects is left to it.
#[tokio::test]
async fn an_observation_projects_a_held_rounds_outcome_itself() {
    let ReconciledRound { _dir, store, context, ledger, runs, run, attempt } = reconciled_round().await;
    let router = capture_router(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())));
    let workspace = _dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let features = crate::features::standard_snapshot();
    let drivers = test_drivers(&ledger, router, &features, Vec::new());
    let harness = super::AttemptCoordinator::new(store.clone(), ledger.clone(), drivers, workspace, &features, false, RuntimeMode::FullAccess, String::new());
    let rounds = Arc::new(FakeRounds::default());
    harness.restore(&context, Some(rounds.clone() as Arc<dyn Rounds>)).await.unwrap();
    harness.hold_projection(&attempt.key, None);

    assert_eq!(harness.refresh_observation(&attempt.key).await.unwrap(), AttemptPhase::Failed);
    assert_eq!(*rounds.reconciled.lock().unwrap(), [attempt.key.clone()], "the round's owner took the outcome");
    assert!(ledger.pending_projections().unwrap().is_empty());
    assert_eq!(runs.get_run(&run.run_id).unwrap().unwrap().status, crate::runtime::run::RunStatus::Failed);
}

#[test]
fn inbox_enqueue_replay_claim_withdraw_steps_and_recovery() {
    let env = HarnessEnv::new();
    let default_sel = HarnessSelection::default();

    let inj = receipt("r-inj", "s1", "m-inj", "req-inj", "steer text");
    let mut non_default = default_sel.clone();
    non_default.interaction_mode = Some(InteractionMode::Plan);
    assert!(inbox::enqueue(
        HumanMessageOrigin::for_test(),
        &env.state,
        InputKind::Inject,
        inj.clone(),
        vec![ChatContentPart::text("steer text")],
        vec![ChatContentPart::text("steer text")],
        non_default,
    )
    .is_err());

    let adm_inj = inbox::enqueue(
        HumanMessageOrigin::for_test(),
        &env.state,
        InputKind::Inject,
        inj,
        vec![ChatContentPart::text("steer text")],
        vec![ChatContentPart::text("steer text")],
        default_sel.clone(),
    )
    .unwrap();
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm_inj.record, true).unwrap(), Claim::Wait));

    let r1 = receipt("r1", "s1", "m1", "req-1", "hello");
    let r2 = receipt("r2", "s1", "m2", "req-2", "second");
    let p1 = vec![ChatContentPart::text("hello")];
    let p2 = vec![ChatContentPart::text("second")];
    let adm1 = inbox::enqueue(HumanMessageOrigin::for_test(), &env.state, InputKind::Followup, r1.clone(), p1.clone(), p1, default_sel.clone()).unwrap();
    assert!(adm1.fresh);
    assert!(inbox::replay(&env.state, "s1", "m1", &r1.content_digest).unwrap().is_some());
    assert!(inbox::replay(&env.state, "s1", "m1", "wrong-digest").is_err());

    let adm2 = inbox::enqueue(HumanMessageOrigin::for_test(), &env.state, InputKind::Followup, r2, p2.clone(), p2, default_sel).unwrap();
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm2.record, true).unwrap(), Claim::Wait));

    // The head waits while its caller may not start a turn (one is open in
    // its session, or no turn slot is free), and stays pending; a withdrawal
    // still reads as one.
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm1.record, false).unwrap(), Claim::Wait));
    assert_eq!(inbox::receipt(&env.state, "s1", "m1").unwrap().unwrap().delivery, Delivery::Pending);
    assert!(inbox::withdraw(&env.state, "s1", "req-1").unwrap());
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm1.record, false).unwrap(), Claim::Withdrawn));
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm2.record, false).unwrap(), Claim::Wait));
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm2.record, true).unwrap(), Claim::Start(_)));
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm2.record, false).unwrap(), Claim::Delivered));
    assert!(!inbox::withdraw(&env.state, "s1", "req-2").unwrap());

    let batch = StepBatch::select(&env.state, "s1", None, 1).unwrap();
    assert_eq!(batch.rows().count(), 1);
    env.state.apply_namespaced(batch.mutations(&run_ctx("r2", "s1")).unwrap()).unwrap();
    let (projs, _) = inbox::projection_page(&env.state, None).unwrap();
    assert_eq!(projs.len(), 1);
    inbox::projected(&env.state, &projs[0].input).unwrap();
    assert!(inbox::projection_page(&env.state, None).unwrap().0.is_empty());

    let claimed_m2 = inbox::pending_page(&env.state, None)
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.receipt.message_id == "m2")
        .unwrap();
    assert!(matches!(claimed_m2.receipt.delivery, Delivery::Turn { .. }));
    inbox::recover_claim(&env.state, &claimed_m2, false).unwrap();
    assert_eq!(inbox::receipt(&env.state, "s1", "m2").unwrap().unwrap().delivery, Delivery::Pending);

    // An input of a purged session is gone, and its claim reads so.
    inbox::forget_session(&env.state, "s1").unwrap();
    assert!(matches!(inbox::claim_turn(env.state.clone(), &adm2.record, true).unwrap(), Claim::Lost));
}

#[test]
fn cross_topic_steer_is_demoted_to_followup_while_same_topic_steer_injects() {
    let env = HarnessEnv::new();
    let default_sel = HarnessSelection::default();
    let topic_a = miumiu_core::TopicId::new();
    let topic_b = miumiu_core::TopicId::new();

    // Enqueue a same-topic steer (topic_a) and a cross-topic steer (topic_b).
    let mut r_same = receipt("r-same", "s1", "m-same", "req-same", "refine topic A");
    r_same.run.topic_id = Some(topic_a);
    let mut r_cross = receipt("r-cross", "s1", "m-cross", "req-cross", "meanwhile in topic B");
    r_cross.run.topic_id = Some(topic_b);

    let adm_same = inbox::enqueue_with_anchors(
        HumanMessageOrigin::for_test(),
        &env.state,
        InputKind::Steer,
        r_same,
        vec![ChatContentPart::text("refine topic A")],
        vec![ChatContentPart::text("refine topic A")],
        default_sel.clone(),
        Some(topic_a),
        None,
    )
    .unwrap();
    let adm_cross = inbox::enqueue_with_anchors(
        HumanMessageOrigin::for_test(),
        &env.state,
        InputKind::Steer,
        r_cross,
        vec![ChatContentPart::text("meanwhile in topic B")],
        vec![ChatContentPart::text("meanwhile in topic B")],
        default_sel,
        Some(topic_b),
        None,
    )
    .unwrap();
    assert_eq!(adm_same.record.receipt.kind, InputKind::Steer);
    assert_eq!(adm_cross.record.receipt.kind, InputKind::Steer);

    // Active turn is running on topic_a: only m-same is consumed in StepBatch;
    // m-cross is excluded and demoted to InputKind::Followup.
    let batch = StepBatch::select(&env.state, "s1", Some(topic_a), 1).unwrap();
    let selected_ids: Vec<&str> = batch
        .rows()
        .map(|row| row.receipt.message_id.as_str())
        .collect();
    assert_eq!(selected_ids, vec!["m-same"]);

    let cross_receipt = inbox::receipt(&env.state, "s1", "m-cross").unwrap().unwrap();
    assert_eq!(cross_receipt.kind, InputKind::Followup);
    assert_eq!(cross_receipt.delivery, Delivery::Pending);

    // Commit step mutations for active run on topic_a.
    let active_run = run_ctx("r-active", "s1").with_topic(Some(topic_a));
    env.state
        .apply_namespaced(batch.mutations(&active_run).unwrap())
        .unwrap();
    assert!(matches!(
        inbox::receipt(&env.state, "s1", "m-same").unwrap().unwrap().delivery,
        Delivery::Step { .. }
    ));

    // After the active turn finishes, the demoted cross-topic steer is claimed as a standalone turn.
    assert!(matches!(
        inbox::claim_turn(env.state.clone(), &adm_cross.record, true).unwrap(),
        Claim::Start(_)
    ));
}

#[tokio::test]
async fn harness_router_evaluates_topic_workspace_cascade_without_mutating_shared_registry() {
    let dir = tempfile::tempdir().unwrap();
    let default_ws = dir.path().join("default_ws");
    let topic_ws = dir.path().join("topic_ws");
    std::fs::create_dir_all(&default_ws).unwrap();
    std::fs::create_dir_all(&topic_ws).unwrap();

    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let model = Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new()));
    let features = crate::features::standard_snapshot();
    let coord = crate::harness::AttemptCoordinator::new(
        env._store.clone(),
        ledger.clone(),
        test_drivers(&ledger, capture_router(model), &features, Vec::new()),
        default_ws.clone(),
        &features,
        false,
        RuntimeMode::FullAccess,
        String::new(),
    );
    let decision = coord
        .registry
        .evaluate(
            &HarnessSelection::default(),
            crate::harness::routing::Requirements {
                work_root: None,
                chat_workspace_root: Some(topic_ws.as_path()),
                is_work: false,
                needs_work_mutation: false,
                hard_model_budget: false,
                external_exclusion: None,
                recent_success: None,
                parent_mode: None,
                reach: EVERY_REACH,
            },
        )
        .await;
    assert_eq!(decision.selected.as_deref(), Some(super::routing::BUILTIN));
    assert_eq!(
        decision.workspace.as_deref(),
        Some(topic_ws.canonicalize().unwrap().as_path())
    );
}

/// An external agent sees the standing orders only when they are disclosed,
/// and never a memory.
#[tokio::test]
async fn external_package_discloses_standing_orders_only_when_granted_and_never_memories() {
    use mmdb::context::{MemoryBody, MemoryClass, MemoryInput, MemoryOrigin};
    let dir = tempfile::tempdir().unwrap();
    let database = Arc::new(mmdb::Database::create(dir.path().join("context")).unwrap());
    let store = Arc::new(RuntimeStore::open(dir.path().join("runtime")).unwrap());
    let context = crate::runtime::context::ContextCoordinator::new(database, store).unwrap();
    let body = MemoryBody { class: MemoryClass::Personal, text: "the owner lives in Lyon".into(), origin: MemoryOrigin::Owner };
    context.database.context(context.access(None, mmdb::Actor::User)).unwrap()
        .save_memory(mmdb::OperationId::new(), MemoryInput { body, sources: Vec::new() }).unwrap();
    let run = RunContext::chat("external-disclosure", &crate::features::standard_snapshot());
    let record = crate::runtime::conversation::ConversationTurnRecord::new(&run.session_id, &run.run_id, RunKind::Chat, "review this");
    let canonical = vec![ChatContentPart::text("review this")];
    let turn = context.begin_turn(run, canonical.clone(), record, None).await.unwrap();
    const ORDERS: &str = "Standing orders: answer in French";
    for disclose in [false, true] {
        let selection = HarnessSelection { disclose_standing_orders: disclose, ..Default::default() };
        let (package, _) = super::disclosure::Package::chat(&turn, &selection, ORDERS, &canonical, None).await.unwrap();
        let prompt: serde_json::Value = serde_json::from_str(&package.prompt).unwrap();
        assert_eq!(prompt["standing_instructions"].as_str(), disclose.then_some(ORDERS));
        assert!(prompt.get("personal_preferences").is_none() && !package.prompt.contains("Lyon"));
    }
}

/// A settled attempt of `session` in run `run` that committed `answers`:
/// the first as its answer, the rest as evidence.
fn settled(ledger: &AttemptLedger, run: &str, session: &str, answers: &[&str]) -> Vec<ArtifactRef> {
    let attempt = ledger.dispatch(&run_ctx(run, session), None, decision_builtin(), scope_ws(None, false)).unwrap();
    ledger.accepted(&attempt.key, None).unwrap();
    let artifacts = answers
        .iter()
        .enumerate()
        .map(|(i, text)| ledger.artifact(&attempt.key, if i == 0 { "answer" } else { "evidence" }, text).unwrap())
        .collect();
    ledger.finish(&attempt.key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
    artifacts
}

/// Whether the text `pin` names is gone from the ledger; its attempt's
/// record stays.
fn answer_gone(ledger: &AttemptLedger, pin: &ArtifactRef) -> bool {
    match ledger.read_artifact(pin) {
        Ok(_) => false,
        Err(error) if error.to_string().contains("artifact content unavailable") => true,
        Err(error) => panic!("{error:#}"),
    }
}

/// Purging a session drops its answers from the ledger, except a blob a
/// session not purged still names, and its projections still to replay.
/// Once that session is purged too, the blob they shared goes.
#[test]
fn forgetting_a_session_drops_its_answers_and_projections_but_not_shared_blobs() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    let purged = settled(&ledger, "run-purged", "purged", &["only the purged session said this"]);
    let shared = settled(&ledger, "run-purged-2", "purged", &["both sessions answered this"]);
    let kept = settled(&ledger, "run-kept", "kept", &["both sessions answered this"]);
    assert_eq!(ledger.pending_projections().unwrap().len(), 3);

    ledger.forget_session("purged").unwrap();
    assert!(answer_gone(&ledger, &purged[0]), "the purged session's own answer is gone");
    assert_eq!(ledger.read_artifact(&kept[0]).unwrap(), "both sessions answered this");
    assert_eq!(shared[0].digest, kept[0].digest);
    let pending: Vec<_> = ledger.pending_projections().unwrap().into_iter().map(|a| a.session_id).collect();
    assert_eq!(pending, ["kept"]);
    assert!(ledger.recent_success("purged").unwrap().is_none());
    // Forgetting again changes nothing.
    ledger.forget_session("purged").unwrap();
    assert_eq!(ledger.read_artifact(&kept[0]).unwrap(), "both sessions answered this");

    // The attempt record of the session forgotten first still names the
    // blob; it no longer keeps it.
    ledger.forget_session("kept").unwrap();
    assert!(answer_gone(&ledger, &kept[0]) && answer_gone(&ledger, &shared[0]));
}

/// A parent and its child sessions that answered alike lose that answer
/// once the last of them is forgotten, in whichever order: every one
/// forgotten before keeps it only for those still to go.
#[test]
fn an_answer_sessions_shared_goes_with_the_last_of_them() {
    let env = HarnessEnv::new();
    let ledger = AttemptLedger::new(env.state.clone(), None);
    const SAID: &str = "No matches found.";
    let parent = settled(&ledger, "run-parent", "parent", &[SAID]);
    let first = settled(&ledger, "run-call-1", "parent/call-1", &[SAID]);
    let second = settled(&ledger, "run-call-2", "parent/call-2", &[SAID]);

    ledger.forget_session("parent/call-1").unwrap();
    assert_eq!(ledger.read_artifact(&first[0]).unwrap(), SAID);
    ledger.forget_session("parent/call-2").unwrap();
    assert_eq!(ledger.read_artifact(&parent[0]).unwrap(), SAID);
    ledger.forget_session("parent").unwrap();
    for pin in [&parent[0], &first[0], &second[0]] {
        assert!(answer_gone(&ledger, pin));
    }

    // The parent forgotten first, its child after.
    let other = settled(&ledger, "run-other", "other", &["the child said it too"]);
    let other_child = settled(&ledger, "run-other-call", "other/call-1", &["the child said it too"]);
    ledger.forget_session("other").unwrap();
    assert_eq!(ledger.read_artifact(&other_child[0]).unwrap(), "the child said it too");
    ledger.forget_session("other/call-1").unwrap();
    assert!(answer_gone(&ledger, &other[0]) && answer_gone(&ledger, &other_child[0]));
}

const PERSONAL: &str = "the owner lives in Lyon";

/// Chat sessions whose turns all reach one model: the chat route runs it on
/// `openai`, and a profile may pin it on `anthropic`, a provider nobody
/// trusted. The owner has one personal memory, `PERSONAL`.
struct ChatSessions {
    _dir: TempDir,
    /// The workspace's file tools (and shell, where compiled), registered
    /// as the daemon registers them.
    _tools: Vec<crate::tools::registry::ToolRegistration>,
    /// Where a test registers a tool of its own.
    tools: Arc<crate::tools::registry::ToolRegistry>,
    context: Arc<crate::runtime::context::ContextCoordinator>,
    harness: Arc<super::AttemptCoordinator>,
    runs: Arc<crate::runtime::run::RunEngine>,
    topics: Arc<crate::runtime::topic::TopicRegistry>,
    sessions: Arc<crate::runtime::chat_runtime::SessionRuntime>,
    /// The router the builtin answers through, for a coordinator a restart builds.
    router: Arc<crate::llm::router::LlmRouter>,
}

/// A router that sends every request to `model`: the chat and general routes
/// run it on `openai`, and a profile may pin it on `anthropic`, a provider
/// nobody trusted.
fn capture_router(model: Arc<dyn miumiu_contracts::model::ModelClient>) -> Arc<crate::llm::router::LlmRouter> {
    let config: miumiu_contracts::llm::LlmConfig = serde_json::from_value(serde_json::json!({
        "providers": {"openai": {"apiKey": "test-only"}, "anthropic": {"apiKey": "test-only"}},
        "routing": {"chat": {"provider": "openai", "model": "capture"}, "general": {"provider": "openai", "model": "capture"}}
    })).unwrap();
    let catalog = ["openai", "anthropic"].map(|provider| serde_json::from_value(serde_json::json!({
        "id": "capture", "provider": provider, "name": "Capture", "limit": {"context": 100000, "output": 4096},
        "capabilities": {"tools": true, "reasoning": false, "attachment": false, "modalities": {"input": ["text"], "output": ["text"]}}
    })).unwrap());
    let registry = Arc::new(crate::llm::registry::Registry::build(catalog.to_vec(), &config).unwrap());
    let connect = || -> crate::llm::providers::ConnectModel {
        let model = model.clone();
        Arc::new(move |_: &crate::llm::registry::RoutedModel, _: &str| Ok(model.clone()))
    };
    let providers = [crate::llm::types::ProviderId::OpenAi, crate::llm::types::ProviderId::Anthropic].map(|id| (id, connect()));
    Arc::new(crate::llm::router::LlmRouter::new(registry, providers))
}

async fn chat_sessions(model: Arc<dyn miumiu_contracts::model::ModelClient>) -> ChatSessions {
    chat_sessions_over(model, Vec::new()).await
}

/// `chat_sessions` routing over `others` besides the builtin.
async fn chat_sessions_over(model: Arc<dyn miumiu_contracts::model::ModelClient>, others: Vec<Arc<dyn super::HarnessDriver>>) -> ChatSessions {
    chat_sessions_with(model, others, Default::default(), crate::features::standard_snapshot()).await
}

/// `chat_sessions_over` with the agents' run budget and default feature grants.
async fn chat_sessions_with(
    model: Arc<dyn miumiu_contracts::model::ModelClient>,
    others: Vec<Arc<dyn super::HarnessDriver>>,
    budget: crate::agent::types::AgentRunBudget,
    features: FeatureSnapshot,
) -> ChatSessions {
    use mmdb::context::{MemoryBody, MemoryClass, MemoryInput, MemoryOrigin};
    let dir = tempfile::tempdir().unwrap();
    let database = Arc::new(mmdb::Database::create(dir.path().join("context")).unwrap());
    let store = Arc::new(RuntimeStore::open(dir.path().join("runtime")).unwrap());
    let context = crate::runtime::context::ContextCoordinator::new(database, store.clone()).unwrap();
    let body = MemoryBody { class: MemoryClass::Personal, text: PERSONAL.into(), origin: MemoryOrigin::Owner };
    context.database.context(context.access(None, mmdb::Actor::User)).unwrap()
        .save_memory(mmdb::OperationId::new(), MemoryInput { body, sources: Vec::new() }).unwrap();

    let router = capture_router(model);
    let tools = Arc::new(crate::tools::registry::ToolRegistry::new());
    let prompts = Arc::new(crate::agent::prompt::PromptRuntime::new());
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let sandbox = crate::tools::sandbox::Sandbox::new(workspace.clone(), Default::default()).unwrap();
    let mut registered = crate::tools::implementations::file_tools::file_tools(sandbox.clone());
    #[cfg(feature = "feature-shell")]
    registered.push(crate::tools::implementations::shell_tools::shell_tool(sandbox.clone()));
    let registered = registered
        .into_iter()
        .map(|tool| tools.register_scoped(crate::features::FeatureScopeId::GLOBAL, tool).unwrap())
        .collect();
    let agents = Arc::new(crate::agent::factory::AgentFactory::new(router.clone(), tools.clone(), prompts.clone(), Arc::new(features.clone()), budget, sandbox));
    let ledger = AttemptLedger::new(store.shared_state(), None);
    let drivers = test_drivers(&ledger, router.clone(), &features, others);
    let harness = super::AttemptCoordinator::new(store.clone(), ledger, drivers, workspace, &features, false, RuntimeMode::FullAccess, String::new());
    let runs = Arc::new(crate::runtime::run::RunEngine::new(store.clone()));
    harness.configure(router.clone(), tools.clone(), features, false);
    harness.restore(&context, None).await.unwrap();
    let topics = crate::runtime::topic::TopicRegistry::new(store.shared_state());
    let topic_router = crate::runtime::topic::TopicRouter::new(topics.clone(), None);
    let sessions = crate::runtime::chat_runtime::SessionRuntime::new(
        agents,
        crate::runtime::chat_runtime::SessionRuntimeDependencies {
            harness: harness.clone(), store, context: context.clone(), topics: topics.clone(), topic_router,
            run_engine: runs.clone(), prompts, metrics: Arc::new(crate::runtime::metrics::Metrics::new()),
        },
        4,
    );
    ChatSessions { _dir: dir, _tools: registered, tools, context, harness, runs, topics, sessions, router }
}

/// The daemon starting again over `f`'s stores, with `others` beside the
/// builtin: the executions the last process left are recovered as the
/// composition root recovers them, then a new coordinator over the same
/// ledger state is restored. `f`'s sessions stay as they were.
async fn restart(f: &ChatSessions, others: Vec<Arc<dyn super::HarnessDriver>>) -> Arc<super::AttemptCoordinator> {
    let store = f.context.runtime.clone();
    let ledger = AttemptLedger::new(store.shared_state(), None);
    crate::composition::bundle::recover_executions(&ledger, &f.runs, &f.context).await.unwrap();
    let features = f.sessions.default_features();
    let drivers = test_drivers(&ledger, f.router.clone(), features, others);
    let workspace = f._dir.path().join("workspace");
    let harness = super::AttemptCoordinator::new(store, ledger, drivers, workspace, features, false, RuntimeMode::FullAccess, String::new());
    harness.restore(&f.context, None).await.unwrap();
    harness
}

/// How the turn of the one run in `session` ended, or `None` while it is open.
async fn turn_end(f: &ChatSessions, session: &str) -> Option<mmdb::context::TurnStatus> {
    let run = f.runs.list_runs(16).unwrap().into_iter().find(|r| r.session_id == session).expect("the session ran a turn");
    turn_end_of(&f.context, session, &run.run_id).await
}

/// How the turn of `run` in `session` ended, or `None` while it is open.
async fn turn_end_of(context: &crate::runtime::context::ContextCoordinator, session: &str, run: &str) -> Option<mmdb::context::TurnStatus> {
    match context.turn_state(session, run).await.unwrap() {
        Some(mmdb::context::TurnState::Closed(summary)) => Some(summary.outcome.status),
        Some(mmdb::context::TurnState::Open(_)) => None,
        None => panic!("{session} has no turn of {run}"),
    }
}

/// Where run records are kept.
const RUN_RECORDS: &str = "runtime.runs";

/// Takes the record of run `run_id` away, as a store that cannot read it
/// would, and returns it for `put_back_run_record`.
fn take_run_record(f: &ChatSessions, run_id: &str) -> serde_json::Value {
    let state = f.context.runtime.shared_state();
    let row = state.get(RUN_RECORDS, run_id).unwrap().expect("the run has a record");
    state.apply(RUN_RECORDS, vec![mmdb::StateMutation::Delete { key: run_id.as_bytes().to_vec(), expected_revision: None }]).unwrap();
    row.value
}

fn put_back_run_record(f: &ChatSessions, run_id: &str, record: serde_json::Value) {
    f.context.runtime.shared_state().put(RUN_RECORDS, run_id, record).unwrap();
}

/// A review on the fake in `session` left for reconciliation, then a restart
/// whose observation settles it on the fake's answer while the run's record
/// cannot be read: the start cannot project the answer, so the attempt is
/// settled, its projection pending and its turn open. Returns the fake, the
/// sessions, the attempt and the run's record to put back.
async fn unprojected_review(session: &str) -> (Arc<super::fake::FakeDriver>, ChatSessions, super::ledger::AttemptRecord, serde_json::Value) {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let lost = Script { steps: vec![Step::Accept], ending: Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() }) };
    let fake = Arc::new(FakeDriver::new("fake", [lost]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, session, "review this change").await.unwrap_err();
    fake.observes(super::fake::Ending::Answer("the recovered review".into()));
    let key = attempt_in(&f, session).key;
    let record = take_run_record(&f, &key.run_id);
    let restarted = restart(&f, vec![fake.clone()]).await;
    let attempt = restarted.ledger().current(&key.run_id).unwrap().unwrap();
    assert_eq!((attempt.key.clone(), attempt.phase), (key.clone(), AttemptPhase::Settled));
    assert!(restarted.ledger().pending_projections().unwrap().iter().any(|a| a.key == key));
    assert_eq!(turn_end_of(&f.context, session, &key.run_id).await, None);
    (fake, f, attempt, record)
}

/// The `TurnCompleted` the session's watchers were told of `run`, with its
/// status and error.
fn told_completed(watched: &mut tokio::sync::broadcast::Receiver<crate::runtime::conversation::ConversationEvent>, run: &str) -> (crate::runtime::conversation::ConversationStatus, Option<String>) {
    use crate::runtime::conversation::ConversationEvent;
    loop {
        match watched.try_recv().expect("the watchers were told the turn ended") {
            ConversationEvent::TurnCompleted { run_id, status, error, .. } if run_id == run => return (status, error),
            _ => {}
        }
    }
}

/// The run record of `run`, and its error.
fn run_record(f: &ChatSessions, run: &str) -> (crate::runtime::run::RunStatus, Option<String>) {
    let record = f.runs.get_run(run).unwrap().expect("the run has a record");
    (record.status, record.error)
}

/// A native chat turn carries the personal memories only when the model it
/// runs on may take session content: a profile pinning a model on a provider
/// nobody trusted gets none, the chat route's provider gets them.
#[tokio::test]
async fn native_chat_sends_personal_memories_only_to_the_provider_it_trusts() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let answer = || vec![MockStreamEvent::text("noted"), MockStreamEvent::final_response_with_default_usage()];
    let model = MockModel::from_stream_turns([answer(), answer()]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let pinned = serde_json::from_value(serde_json::json!({
        "id": "elsewhere", "revision": 0, "model": {"provider": "anthropic", "model": "capture"}
    })).unwrap();
    f.harness.save_profile(pinned).unwrap();

    let prefer = miumiu_contracts::harness::SessionHarnessUpdate { preference: Some(Some("elsewhere".into())), ..Default::default() };
    f.harness.update_session_harness("pinned-elsewhere", prefer).unwrap();
    f.sessions.try_create_session("pinned-elsewhere").await.unwrap().run_test_turn("where do I live?").await.unwrap();
    f.sessions.try_create_session("chat-route").await.unwrap().run_test_turn("where do I live?").await.unwrap();
    let sent: Vec<String> = model.requests().iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    assert_eq!(sent.len(), 2);
    assert!(!sent[0].contains(PERSONAL), "an untrusted pinned provider gets no personal memory");
    assert!(sent[1].contains(PERSONAL), "the chat route's provider gets them");
}

/// Answers from `script`, except that the first request never answers: its
/// attempt waits on it until something stops the attempt.
struct HoldsFirstRequest {
    script: crate::llm::providers::mock::MockModel,
    held: std::sync::atomic::AtomicBool,
    reached: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl miumiu_contracts::model::ModelClient for HoldsFirstRequest {
    fn model_id(&self) -> &str {
        self.script.model_id()
    }

    async fn complete(&self, request: miumiu_contracts::model::ModelRequest) -> Result<miumiu_contracts::model::ModelResponse, miumiu_contracts::model::ModelError> {
        self.script.complete(request).await
    }

    async fn stream(&self, request: miumiu_contracts::model::ModelRequest) -> Result<miumiu_contracts::model::ModelStream, miumiu_contracts::model::ModelError> {
        let answer = self.script.stream(request).await?;
        if self.held.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.reached.notify_one();
            return Ok(Box::pin(futures::stream::pending()));
        }
        Ok(answer)
    }
}

/// When the owner hands a chat turn from one builtin attempt to another, each
/// attempt's model request carries the session's prefixes once and the
/// recalled memories once. The second attempt reuses the board rendered before
/// routing (the design's §2.4): a topic opened while the first attempt ran is
/// not on it. The successor asks for no wider a mode than its predecessor ran
/// at, and its profile's ceiling lowers that rather than refusing it.
#[tokio::test]
async fn a_builtin_handoff_sends_the_turns_prefixes_and_memories_once_per_attempt() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use miumiu_contracts::topic::TopicRouteSource;
    const BOARD: &str = "[Active Topics Board";
    const ASKED: &str = "where do I live?";
    let answer = vec![MockStreamEvent::text("noted"), MockStreamEvent::final_response_with_default_usage()];
    // The held first request takes the empty turn and never streams it.
    let script = MockModel::from_stream_turns([Vec::new(), answer]);
    let model = Arc::new(HoldsFirstRequest { script, held: true.into(), reached: Default::default() });
    let f = chat_sessions(model.clone()).await;
    f.context.attach_topics(f.topics.clone());
    let open = |title: &str| f.topics.create_topic("handoff", title.into(), None, None, TopicRouteSource::ModelRouter).unwrap();
    let focus = open("Research A");
    open("Research B");
    let second = serde_json::from_value(serde_json::json!({"id": "second", "revision": 0, "runtime_mode": "auto-accept-edits"})).unwrap();
    f.harness.save_profile(second).unwrap();

    let session = f.sessions.try_create_session("handoff").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_topic_id(Some(focus.topic_id), None);
    let hand_off = async {
        model.reached.notified().await;
        open("Research C");
        let run_id = f.runs.list_runs(1).unwrap().remove(0).run_id;
        let attempt = f.harness.ledger().current(&run_id).unwrap().unwrap();
        let command = ControlCommand {
            command_id: "hand-to-second".into(),
            control_revision: attempt.control_revision,
            action: ControlAction::Handoff { profile_id: "second".into(), reason: "the owner moved the turn".into() },
        };
        (run_id, f.harness.control(&attempt.key, &command).await.unwrap())
    };
    let both = async { tokio::join!(session.run_test_prepared(prepared, parts), hand_off) };
    let (turn, (run_id, receipt)) = tokio::time::timeout(std::time::Duration::from_secs(30), both)
        .await
        .expect("the handoff stops the held attempt");
    assert_eq!(receipt.status, ControlStatus::Accepted);
    turn.unwrap();
    let last = f.harness.ledger().current(&run_id).unwrap().unwrap();
    assert_eq!((last.key.fence, last.decision.selected.as_deref(), last.phase), (2, Some("second"), AttemptPhase::Settled));
    // A chat turn that names no mode runs the builtin at full access, free
    // to change things; its successor asks for that, capped by its profile.
    let restart = super::ledger::RestartPolicy { in_process: true, observable: false, effects: super::ledger::AttemptEffects::MayWrite };
    let first = f.harness.ledger().attempt(last.previous.as_ref().unwrap()).unwrap().unwrap();
    assert_eq!((first.scope.restart, first.scope.unmetered, first.scope.mode), (restart, false, EffectiveMode::default()));
    let capped = EffectiveMode { runtime: RuntimeMode::AutoAcceptEdits, interaction: InteractionMode::Default, requested: Some(RuntimeMode::FullAccess), fallback: false };
    assert_eq!((last.scope.restart, last.scope.unmetered, last.scope.mode), (restart, false, capped));

    let sent: Vec<String> = model.script.requests().iter().map(|r| serde_json::to_string(r).unwrap()).collect();
    assert_eq!(sent.len(), 2);
    for request in &sent {
        assert_eq!((request.matches(BOARD).count(), request.matches(PERSONAL).count()), (1, 1), "{request}");
        assert!(request.contains("Research B") && !request.contains("Research C"), "{request}");
    }
}

/// The latest run's attempt once it waits for the owner, and the approval it
/// waits on.
async fn pending_approval(f: &ChatSessions) -> (super::ledger::AttemptRecord, super::ledger::Approval) {
    loop {
        let current = f.runs.list_runs(1).unwrap().first().and_then(|run| f.harness.ledger().current(&run.run_id).unwrap());
        if let Some(attempt) = current {
            if let Some(pending) = attempt.approvals.iter().find(|a| a.phase == ApprovalPhase::Pending).cloned() {
                return (attempt, pending);
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// The owner's `decision` on the `pending` approval of `attempt`.
async fn decide(f: &ChatSessions, attempt: &super::ledger::AttemptRecord, pending: &super::ledger::Approval, decision: ApprovalDecision) -> ControlStatus {
    let action = ControlAction::Decide { approval_id: pending.approval_id.clone(), action_digest: pending.action_digest.clone(), decision };
    let id = format!("decide-{}", pending.approval_id);
    f.harness.control(&attempt.key, &control(attempt, &id, action)).await.unwrap().status
}

/// A builtin chat turn at approval-required asks before its write and writes
/// once the owner accepts. The request is a file change about the write's
/// subject (the tool and a digest of what it would write, not bound to the
/// attempt as the action digest is), it waits 15 minutes for the owner, and
/// the attempt keeps the answer.
#[tokio::test]
async fn an_approval_required_turn_writes_once_the_owner_accepts() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const ASKED: &str = "write the note";
    let write = serde_json::json!({"path": "note.txt", "content": "approved"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("write-note", "write", write), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("written"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model)).await;
    let note = f._dir.path().join("workspace").join("note.txt");
    let session = f.sessions.try_create_session("approving").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_harness(HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() });
    let asked_from = chrono::Utc::now().timestamp_millis();
    let accept = async {
        let (attempt, pending) = pending_approval(&f).await;
        let asked_by = chrono::Utc::now().timestamp_millis();
        let wait = 15 * 60 * 1000;
        assert!((asked_from + wait..=asked_by + wait).contains(&pending.expires_at_ms), "{} not 15 minutes on", pending.expires_at_ms);
        assert!(!note.exists(), "nothing is written before the owner answers");
        let action = ControlAction::Decide {
            approval_id: pending.approval_id.clone(),
            action_digest: pending.action_digest.clone(),
            decision: ApprovalDecision::Accept,
        };
        let receipt = f.harness.control(&attempt.key, &control(&attempt, "accept-note", action)).await.unwrap();
        assert_eq!(receipt.status, ControlStatus::Accepted);
        (attempt.key, pending)
    };
    let both = async { tokio::join!(Box::pin(session.run_test_prepared(prepared, parts)), accept) };
    let (turn, (key, pending)) = tokio::time::timeout(std::time::Duration::from_secs(30), both)
        .await
        .expect("the write runs once accepted");
    turn.unwrap();

    assert_eq!(pending.kind, RequestKind::FileChange);
    let digest = pending.subject.strip_prefix("write:").expect("the subject names the tool");
    assert!(digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()), "{}", pending.subject);
    assert_ne!(digest, pending.action_digest);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "approved");
    let attempt = f.harness.ledger().attempt(&key).unwrap().unwrap();
    assert_eq!((attempt.phase, attempt.scope.mode.runtime), (AttemptPhase::Settled, RuntimeMode::ApprovalRequired));
    let answered = attempt.approvals.iter().find(|a| a.approval_id == pending.approval_id).unwrap();
    assert_eq!(
        (answered.phase, answered.decision, answered.kind, answered.subject.as_str()),
        (ApprovalPhase::Released, Some(ApprovalDecision::Accept), RequestKind::FileChange, pending.subject.as_str())
    );
}

/// The owner's acceptance for the session covers the same request in later
/// turns of the session: the same command in the same workspace runs
/// without asking, while the same command in another workspace is another
/// subject and asks again.
#[cfg(feature = "feature-shell")]
#[tokio::test]
async fn a_command_accepted_for_the_session_runs_again_without_asking() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const ASKED: &str = "append to the log";
    let append = || serde_json::json!({"command": "printf x >> log.txt"});
    let turn = |id: &str| vec![
        vec![MockStreamEvent::tool_call(id, "shell", append()), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("appended"), MockStreamEvent::final_response_with_default_usage()],
    ];
    let model = MockModel::from_stream_turns(["first", "again", "elsewhere"].into_iter().flat_map(turn));
    let f = chat_sessions(Arc::new(model)).await;
    let workspace = f._dir.path().join("workspace");
    std::fs::create_dir_all(workspace.join("sub")).unwrap();
    let session = f.sessions.try_create_session("consenting").await.unwrap();
    let run_turn = |selection: HarnessSelection| {
        let parts = vec![ChatContentPart::text(ASKED)];
        let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
        prepared.bind_harness(selection);
        Box::pin(session.run_test_prepared(prepared, parts))
    };
    let asking = HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
    let within = std::time::Duration::from_secs(30);

    let answer = async {
        let (attempt, pending) = pending_approval(&f).await;
        assert_eq!(decide(&f, &attempt, &pending, ApprovalDecision::AcceptForSession).await, ControlStatus::Accepted);
        pending
    };
    let (first, accepted) = tokio::time::timeout(within, async { tokio::join!(run_turn(asking.clone()), answer) }).await.expect("the first command runs once accepted");
    first.unwrap();
    tokio::time::timeout(within, run_turn(asking.clone())).await.expect("the same command no longer waits").unwrap();
    assert_eq!(std::fs::read_to_string(workspace.join("log.txt")).unwrap(), "xx");
    let again = f.harness.ledger().current(&f.runs.list_runs(1).unwrap()[0].run_id).unwrap().unwrap();
    assert!(again.approvals.is_empty(), "{:?}", again.approvals);

    let elsewhere = HarnessSelection { workspace: Some("sub".into()), ..asking };
    let decline = async {
        let (attempt, pending) = pending_approval(&f).await;
        assert_eq!(decide(&f, &attempt, &pending, ApprovalDecision::Decline).await, ControlStatus::Accepted);
        pending
    };
    let (third, asked) = tokio::time::timeout(within, async { tokio::join!(run_turn(elsewhere), decline) }).await.expect("the command elsewhere asks again");
    third.unwrap();
    assert_ne!(asked.subject, accepted.subject);
    assert!(!workspace.join("sub/log.txt").exists());
}

/// Cancelling an approval declines it and stops the turn that asked: the
/// write never runs and the attempt ends cancelled.
#[tokio::test]
async fn cancelling_an_approval_stops_its_turn() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const ASKED: &str = "write the note";
    let write = serde_json::json!({"path": "note.txt", "content": "never"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("write-note", "write", write), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("written"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model)).await;
    let session = f.sessions.try_create_session("cancelling").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_harness(HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() });
    let cancel = async {
        let (attempt, pending) = pending_approval(&f).await;
        assert_eq!(decide(&f, &attempt, &pending, ApprovalDecision::Cancel).await, ControlStatus::Accepted);
        (attempt.key, pending)
    };
    let both = async { tokio::join!(Box::pin(session.run_test_prepared(prepared, parts)), cancel) };
    let (turn, (key, pending)) = tokio::time::timeout(std::time::Duration::from_secs(30), both).await.expect("the cancel stops the turn");
    assert!(turn.is_err(), "a cancelled turn ends in error");

    assert!(!f._dir.path().join("workspace/note.txt").exists());
    let attempt = f.harness.ledger().attempt(&key).unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::Cancelled);
    let answered = attempt.approvals.iter().find(|a| a.approval_id == pending.approval_id).unwrap();
    assert_eq!((answered.phase, answered.decision), (ApprovalPhase::Denied, Some(ApprovalDecision::Cancel)));
}

/// A builtin chat turn at auto-accept-edits writes in its workspace at once
/// and asks before a command: the shell's request is a command about the
/// shell's subject, and a declined command does not run while the turn goes
/// on.
#[cfg(feature = "feature-shell")]
#[tokio::test]
async fn an_auto_accept_edits_turn_edits_at_once_and_asks_before_a_command() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const ASKED: &str = "note it, then run it";
    let write = serde_json::json!({"path": "note.txt", "content": "edited"});
    let shell = serde_json::json!({"command": "printf ran > ran.txt"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("write-note", "write", write), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::tool_call("run-it", "shell", shell), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("declined"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model)).await;
    let workspace = f._dir.path().join("workspace");
    let session = f.sessions.try_create_session("editing").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_harness(HarnessSelection { runtime_mode: Some(RuntimeMode::AutoAcceptEdits), ..Default::default() });
    let decline = async {
        let (attempt, pending) = pending_approval(&f).await;
        assert_eq!(std::fs::read_to_string(workspace.join("note.txt")).unwrap(), "edited", "the edit ran without asking");
        assert!(!workspace.join("ran.txt").exists(), "the command waits for the owner");
        assert_eq!(decide(&f, &attempt, &pending, ApprovalDecision::Decline).await, ControlStatus::Accepted);
        (attempt.key, pending)
    };
    let both = async { tokio::join!(Box::pin(session.run_test_prepared(prepared, parts)), decline) };
    let (turn, (key, pending)) = tokio::time::timeout(std::time::Duration::from_secs(30), both)
        .await
        .expect("the turn goes on once the owner declines");
    turn.unwrap();

    assert!(!workspace.join("ran.txt").exists(), "a declined command never runs");
    assert_eq!(pending.kind, RequestKind::Command);
    assert!(pending.subject.starts_with("shell:"), "{}", pending.subject);
    let attempt = f.harness.ledger().attempt(&key).unwrap().unwrap();
    assert_eq!((attempt.phase, attempt.scope.mode.runtime), (AttemptPhase::Settled, RuntimeMode::AutoAcceptEdits));
    let asked: Vec<_> = attempt.approvals.iter().map(|a| (a.approval_id.as_str(), a.phase, a.decision)).collect();
    assert_eq!(asked, [(pending.approval_id.as_str(), ApprovalPhase::Denied, Some(ApprovalDecision::Decline))], "only the command asked");
}

/// A plan chat turn shows its model only the tools that never ask: it reads
/// the workspace through the jail's own read tools, and sees no tool that
/// writes or runs a command.
#[tokio::test]
async fn a_plan_turn_sees_no_tool_that_would_ask() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const ASKED: &str = "look around";
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("looked"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let session = f.sessions.try_create_session("planning").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_harness(HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() });
    session.run_test_prepared(prepared, parts).await.unwrap();

    let requests = model.requests();
    let seen: std::collections::BTreeSet<&str> = requests[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(seen, ["glob", "grep", "read"].into_iter().collect());
}

/// The drivers a test daemon routes over: the builtin running attempts of
/// `ledger` on `models`, then `others`.
fn test_drivers(
    ledger: &AttemptLedger,
    models: Arc<crate::llm::router::LlmRouter>,
    features: &FeatureSnapshot,
    others: Vec<Arc<dyn super::HarnessDriver>>,
) -> super::Drivers {
    let builtin = super::BuiltinDriver::new(ledger.clone(), models, features);
    super::Drivers::new(Arc::new(builtin), others).unwrap()
}

/// A coordinator routing over the builtin, resolving models on
/// `capture_router`, and `others`. Chat turns run under a
/// hard model budget when `budget`. Its workspace, `dir/workspace` with a
/// `review` directory, is no Git checkout.
fn routed_over(dir: &Path, budget: bool, others: Vec<Arc<dyn super::HarnessDriver>>) -> Arc<super::AttemptCoordinator> {
    routed_capped(dir, budget, others, RuntimeMode::FullAccess)
}

/// `routed_over` a daemon whose `maxRuntimeMode` is `ceiling`.
fn routed_capped(dir: &Path, budget: bool, others: Vec<Arc<dyn super::HarnessDriver>>, ceiling: RuntimeMode) -> Arc<super::AttemptCoordinator> {
    routed_with(dir, budget, others, ceiling, None)
}

/// `routed_capped` whose `harnessAdvisor` is on and answers with `advisor`'s
/// replies, when it is given.
fn routed_with(
    dir: &Path,
    budget: bool,
    others: Vec<Arc<dyn super::HarnessDriver>>,
    ceiling: RuntimeMode,
    advisor: Option<crate::llm::providers::mock::MockModel>,
) -> Arc<super::AttemptCoordinator> {
    let store = Arc::new(RuntimeStore::open(dir.join("runtime")).unwrap());
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(workspace.join("review")).unwrap();
    let features = crate::features::standard_snapshot();
    let advise = advisor.is_some();
    let model = Arc::new(advisor.unwrap_or_else(|| crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())));
    let router = capture_router(model);
    let ledger = AttemptLedger::new(store.shared_state(), None);
    let drivers = test_drivers(&ledger, router.clone(), &features, others);
    let harness = super::AttemptCoordinator::new(store, ledger, drivers, workspace, &features, budget, ceiling, String::new());
    harness.configure(router, Arc::new(crate::tools::registry::ToolRegistry::new()), features, advise);
    harness
}

/// Resolve both launch-held drivers to missing executables. Routing never
/// probes the owner's installed CLIs.
fn external_drivers(dir: &Path) -> Vec<Arc<dyn super::HarnessDriver>> {
    use plugin_config::{HarnessEntry, LaunchHeld};
    let config = |id: &str| LaunchHeld { command: Some(dir.join(format!("no-{id}")).display().to_string()), ..Default::default() };
    let sandbox = crate::tools::sandbox::Sandbox::new(dir.to_owned(), Default::default()).unwrap();
    let env = super::drivers::Env { vars: vec![], home: None };
    [("codex", HarnessEntry::Codex(config("codex"))), ("claude", HarnessEntry::Claude(config("claude")))]
        .into_iter().map(|(id, entry)| super::drivers::driver_for(id, &entry, &env, &sandbox)).collect()
}

fn routed(dir: &Path, budget: bool) -> Arc<super::AttemptCoordinator> {
    routed_over(dir, budget, external_drivers(dir))
}

/// Each candidate as the decision records it, without the time it was probed.
fn recorded(decision: &RoutingDecision) -> Vec<serde_json::Value> {
    let candidate = |c| {
        let mut value = serde_json::to_value(c).unwrap();
        value.as_object_mut().unwrap().remove("probed_at_ms");
        value
    };
    decision.candidates.iter().map(candidate).collect()
}

/// The traits of the built-in driver `id`.
fn traits_of(id: &str) -> super::driver::DriverTraits {
    match id {
        "builtin" => super::builtin::TRAITS,
        "codex" => super::driver::DriverTraits { needs_shell: true, ..OUTSIDE_AGENT },
        "claude" => OUTSIDE_AGENT,
        _ => panic!("{id} is no built-in driver"),
    }
}

/// Who a turn runs for, and whether it asked to only read, as far as the mode
/// a candidate records depends on them; the turn names no runtime mode.
#[derive(Clone, Copy)]
struct Asks {
    plan: bool,
    work: bool,
}
/// A call whose features let a driver outside the daemon do everything.
const EVERY_REACH: super::permission::Reach = super::permission::Reach { write: true, shell: true, web: true };
const CHAT: Asks = Asks { plan: false, work: false };
const CHAT_PLAN: Asks = Asks { plan: true, work: false };
const ROUND: Asks = Asks { plan: false, work: true };
const ROUND_PLAN: Asks = Asks { plan: true, work: true };

/// The mode a candidate of a driver of `traits` records for a turn that
/// `asks`: in a chat the builtin's default is full access, any other
/// driver's and every driver's in a round auto-accept-edits; a driver that
/// only plans, and in a round any driver outside the daemon, runs the turn
/// in plan and records the fallback when the turn did not ask for it.
fn mode_for(traits: &super::driver::DriverTraits, asks: Asks) -> EffectiveMode {
    let runtime = if traits.in_process && !asks.work { RuntimeMode::FullAccess } else { RuntimeMode::AutoAcceptEdits };
    let plan_only = traits.modes == super::driver::DriverModes::PlanOnly || !traits.in_process && asks.work;
    let interaction = if asks.plan || plan_only { InteractionMode::Plan } else { InteractionMode::Default };
    EffectiveMode { runtime, interaction, requested: None, fallback: plan_only && !asks.plan }
}

/// A candidate of the built-in driver `id` excluded before any probe ran.
fn excluded(id: &str, asks: Asks, reason: &str, detail: &str) -> serde_json::Value {
    excluded_as(id, traits_of(id), asks, reason, detail)
}

/// A candidate of a driver of `traits` excluded before any probe ran.
fn excluded_as(id: &str, traits: super::driver::DriverTraits, asks: Asks, reason: &str, detail: &str) -> serde_json::Value {
    let mode = mode_for(&traits, asks);
    serde_json::json!({
        "driver": id, "traits": traits, "mode": mode,
        "checkout_revision": null, "model": null, "profile": null, "profile_id": id,
        "version": env!("CARGO_PKG_VERSION"), "profile_rev": super::builtin::unprobed_revision(mode.interaction == InteractionMode::Plan),
        "available": false, "reason": reason, "detail": detail,
    })
}

/// What a chat turn asks of routing: a hard model budget when `hard`, and
/// why external drivers are excluded, if they are.
fn chat_asks(hard: bool, exclusion: Option<&str>) -> super::routing::Requirements<'_> {
    super::routing::Requirements {
        work_root: None,
        chat_workspace_root: None,
        is_work: false,
        needs_work_mutation: false,
        hard_model_budget: hard,
        external_exclusion: exclusion,
        recent_success: None,
        parent_mode: None,
        reach: EVERY_REACH,
    }
}

/// What a Work round authorized under `root` asks of routing; `mutation` when
/// it must change code.
fn round_asks<'a>(root: Option<&'a Path>, mutation: bool, hard: bool, exclusion: Option<&'a str>) -> super::routing::Requirements<'a> {
    super::routing::Requirements {
        work_root: root,
        chat_workspace_root: None,
        is_work: true,
        needs_work_mutation: mutation,
        hard_model_budget: hard,
        external_exclusion: exclusion,
        recent_success: None,
        parent_mode: None,
        reach: EVERY_REACH,
    }
}

/// The builtin's candidate once its probe admitted it on `workspace` for a
/// turn that `asks`, at approval-required when it asked for it: every route
/// of `capture_router` names the same model, and no checkout is pinned.
fn builtin_admitted(asks: Asks, approve_writes: bool, workspace: &Path) -> serde_json::Value {
    let model = serde_json::json!({"provider": "openai", "model": "capture"});
    let requested = approve_writes.then_some(RuntimeMode::ApprovalRequired);
    let mut mode = mode_for(&super::builtin::TRAITS, asks);
    mode.runtime = requested.unwrap_or(mode.runtime);
    mode.requested = requested;
    let identity = serde_json::json!([crate::features::standard_snapshot().digest, null, model, mode.interaction, mode.runtime, workspace, null]);
    serde_json::json!({
        "driver": "builtin", "traits": super::builtin::TRAITS, "mode": mode,
        "checkout_revision": null, "model": model, "profile": null, "profile_id": "builtin",
        "version": env!("CARGO_PKG_VERSION"), "profile_rev": blake3::hash(identity.to_string().as_bytes()).to_hex().to_string(),
        "available": true, "reason": null, "detail": null,
    })
}

fn missing_cli(dir: &Path, id: &str, asks: Asks) -> serde_json::Value {
    let traits = traits_of(id);
    serde_json::json!({
        "driver": id, "traits": traits, "mode": mode_for(&traits, asks),
        "checkout_revision": null, "model": null, "profile": null, "profile_id": id,
        "version": "unknown", "profile_rev": "",
        "available": false, "reason": "unavailable", "detail": format!("{} is not an executable file", dir.join(format!("no-{id}")).display()),
    })
}

#[tokio::test]
async fn routing_admits_each_driver_by_the_scope_it_enforces() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    let chat = routed(dir.path(), false).candidates(&HarnessSelection::default()).await;
    let root = workspace.canonicalize().unwrap();
    assert_eq!((chat.selected.as_deref(), chat.workspace.as_deref()), (Some("builtin"), Some(root.as_path())));
    assert_eq!(recorded(&chat), [
        builtin_admitted(CHAT, false, &root),
        missing_cli(dir.path(), "claude", CHAT),
        missing_cli(dir.path(), "codex", CHAT),
    ]);

    // A read-only review of a directory that is no Git checkout: the builtin
    // reads it as it is now, and the reviewer's probe finds no checkout.
    let review = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), workspace: Some("review".into()), ..Default::default() };
    let decision = routed(dir.path(), false).candidates(&review).await;
    assert_eq!((decision.selected.as_deref(), decision.reason.as_str()), (Some("builtin"), "builtin_default"));
    assert_eq!(decision.workspace, Some(root.join("review")));
    assert_eq!(recorded(&decision), [
        builtin_admitted(CHAT_PLAN, false, &root.join("review")),
        missing_cli(dir.path(), "claude", CHAT_PLAN),
        missing_cli(dir.path(), "codex", CHAT_PLAN),
    ]);

    // Under a hard model budget no reviewer is admitted, so none is probed.
    let unenforceable = "this adapter cannot enforce hard model limits";
    let decision = routed(dir.path(), true).candidates(&review).await;
    assert_eq!(recorded(&decision), [
        builtin_admitted(CHAT_PLAN, false, &root.join("review")),
        excluded("claude", CHAT_PLAN, "budget_unenforceable", unenforceable),
        excluded("codex", CHAT_PLAN, "budget_unenforceable", unenforceable),
    ]);
}

#[tokio::test]
async fn removing_a_driver_releases_its_id_for_saved_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let harness = routed_over(dir.path(), false, Vec::new());
    let profile = serde_json::from_value(serde_json::json!({"id": "codex", "revision": 0})).unwrap();
    harness.save_profile(profile).unwrap();
    let decision = harness.candidates(&HarnessSelection::default()).await;
    assert_eq!(decision.candidates[1].profile_id, "codex");
    assert_eq!(decision.candidates[1].driver, "builtin");
}

/// A session update checks only the profile it names: once the driver the
/// session prefers is disabled, the session's modes still change and the
/// preference stays, while naming that driver again is refused and changes
/// nothing.
#[tokio::test]
async fn a_session_update_checks_only_the_profile_it_names() {
    use miumiu_contracts::harness::{SessionHarness, SessionHarnessUpdate};
    let dir = tempfile::tempdir().unwrap();
    let prefer = SessionHarnessUpdate { preference: Some(Some("codex".into())), ..Default::default() };
    routed(dir.path(), false).update_session_harness("preferring", prefer.clone()).unwrap();

    let harness = routed_over(dir.path(), false, Vec::new());
    let modes = SessionHarnessUpdate { runtime_mode: Some(Some(RuntimeMode::ApprovalRequired)), ..Default::default() };
    let saved = harness.update_session_harness("preferring", modes).unwrap();
    assert_eq!(saved, SessionHarness { preference: Some("codex".into()), runtime_mode: Some(RuntimeMode::ApprovalRequired), interaction_mode: None });
    let refused = harness.update_session_harness("preferring", prefer).unwrap_err();
    assert_eq!(refused.to_string(), "unknown harness profile");
    assert_eq!(harness.session_harness("preferring").unwrap(), saved, "a refused update changes nothing");
}

#[tokio::test]
async fn routing_admits_each_driver_to_a_work_round_by_the_scope_it_enforces() {
    let dir = tempfile::tempdir().unwrap();
    let harness = routed(dir.path(), false);
    let root = dir.path().join("workspace").canonicalize().unwrap();

    let coding = "coding Work requires environment-specific evidence and scoped mutation tools";
    let checkout = HarnessSelection { workspace: Some(root.clone()), ..Default::default() };
    let decision = harness.registry.evaluate(&checkout, round_asks(Some(&root), true, false, Some(coding))).await;
    assert_eq!((decision.selected.as_deref(), decision.workspace.as_deref()), (Some("builtin"), Some(root.as_path())));
    let no_mutation = "a read-only reviewer cannot provide the required coding Work mutation and evidence";
    assert_eq!(recorded(&decision), [
        builtin_admitted(ROUND, false, &root),
        excluded("claude", ROUND, "scope_unavailable", no_mutation),
        excluded("codex", ROUND, "scope_unavailable", no_mutation),
    ]);
    let read_checkout = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..checkout };
    let decision = harness.registry.evaluate(&read_checkout, round_asks(Some(&root), true, false, Some(coding))).await;
    assert_eq!(recorded(&decision), ["builtin", "claude", "codex"].map(|id| excluded(id, ROUND_PLAN, "scope_unavailable", no_mutation)));

    let review = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() };
    let grants = "review and artifact grants are required";
    let decision = harness.registry.evaluate(&review, round_asks(Some(&root), false, false, Some(grants))).await;
    assert_eq!((decision.selected.as_deref(), decision.workspace.as_deref()), (Some("builtin"), Some(root.as_path())));
    assert_eq!(recorded(&decision), [
        builtin_admitted(ROUND_PLAN, false, &root),
        excluded("claude", ROUND_PLAN, "scope_unavailable", grants),
        excluded("codex", ROUND_PLAN, "scope_unavailable", grants),
    ]);
    let unenforceable = "this adapter cannot enforce hard model limits";
    let decision = harness.registry.evaluate(&review, round_asks(Some(&root), false, true, Some(grants))).await;
    assert_eq!(recorded(&decision), [
        builtin_admitted(ROUND_PLAN, false, &root),
        excluded("claude", ROUND_PLAN, "budget_unenforceable", unenforceable),
        excluded("codex", ROUND_PLAN, "budget_unenforceable", unenforceable),
    ]);
    let decision = harness.registry.evaluate(&review, round_asks(Some(&root), false, false, None)).await;
    assert_eq!(recorded(&decision), [
        builtin_admitted(ROUND_PLAN, false, &root),
        missing_cli(dir.path(), "claude", ROUND_PLAN),
        missing_cli(dir.path(), "codex", ROUND_PLAN),
    ]);

    let rootless = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), workspace: Some("review".into()), ..Default::default() };
    let unresolved = "checkout does not resolve inside the authorized root";
    let decision = harness.registry.evaluate(&rootless, round_asks(None, false, false, None)).await;
    assert_eq!((decision.selected.as_deref(), decision.workspace.as_deref()), (None, None));
    assert_eq!(recorded(&decision), ["builtin", "claude", "codex"].map(|id| excluded(id, ROUND_PLAN, "workspace_unavailable", unresolved)));
}

#[tokio::test]
async fn routing_admits_each_driver_to_a_chat_turn_by_the_scope_it_enforces() {
    let dir = tempfile::tempdir().unwrap();
    let harness = routed(dir.path(), false);
    let root = dir.path().join("workspace").canonicalize().unwrap();
    let ids = ["builtin", "claude", "codex"];

    let missing = HarnessSelection { workspace: Some("missing".into()), ..Default::default() };
    let unresolved = "checkout does not resolve inside the authorized root";
    let decision = harness.registry.evaluate(&missing, chat_asks(false, None)).await;
    assert_eq!((decision.selected.as_deref(), decision.workspace.as_deref()), (None, None));
    assert_eq!(recorded(&decision), ids.map(|id| excluded(id, CHAT, "workspace_unavailable", unresolved)));

    let read_only = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() };
    let decision = harness.registry.evaluate(&read_only, chat_asks(false, None)).await;
    assert_eq!(recorded(&decision), [
        builtin_admitted(CHAT_PLAN, false, &root),
        missing_cli(dir.path(), "claude", CHAT_PLAN),
        missing_cli(dir.path(), "codex", CHAT_PLAN),
    ]);

    // Codex runs the commands it trusts without asking, which nothing can
    // refuse, so a call that grants no shell keeps it out unprobed.
    let no_shell = super::routing::Requirements { reach: super::permission::Reach { shell: false, ..EVERY_REACH }, ..chat_asks(false, None) };
    let decision = harness.registry.evaluate(&HarnessSelection::default(), no_shell).await;
    let unrefusable = "this driver runs commands without asking, so the call must grant process/shell";
    assert_eq!(recorded(&decision)[2], excluded("codex", CHAT, "scope_unavailable", unrefusable));

    // A writable turn on a narrower checkout: at full access nothing asks
    // before a command that may act outside it, so the builtin needs a mode
    // that asks; the reviewers run it in plan, and their probes find no Git
    // checkout.
    let narrower = HarnessSelection { workspace: Some("review".into()), ..Default::default() };
    let unapproved = "a narrower chat checkout requires plan or a mode that asks before commands";
    let decision = harness.registry.evaluate(&narrower, chat_asks(false, None)).await;
    assert_eq!((decision.selected.as_deref(), decision.workspace.as_deref()), (None, Some(root.join("review").as_path())));
    assert_eq!(recorded(&decision), [
        excluded("builtin", CHAT, "insufficient_isolation", unapproved),
        missing_cli(dir.path(), "claude", CHAT),
        missing_cli(dir.path(), "codex", CHAT),
    ]);
    let approved = HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..narrower.clone() };
    let decision = harness.registry.evaluate(&approved, chat_asks(false, None)).await;
    assert_eq!(recorded(&decision)[0], builtin_admitted(CHAT, true, &root.join("review")));
    let edits = HarnessSelection { runtime_mode: Some(RuntimeMode::AutoAcceptEdits), ..narrower };
    let decision = harness.registry.evaluate(&edits, chat_asks(false, None)).await;
    assert_eq!(decision.selected.as_deref(), Some("builtin"));

    let unsupported = "unsupported input kind";
    let decision = harness.registry.evaluate(&HarnessSelection::default(), chat_asks(false, Some(unsupported))).await;
    assert_eq!(recorded(&decision), [
        builtin_admitted(CHAT, false, &root),
        excluded("claude", CHAT, "scope_unavailable", unsupported),
        excluded("codex", CHAT, "scope_unavailable", unsupported),
    ]);
    let review = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), workspace: Some("review".into()), ..Default::default() };
    let decision = harness.registry.evaluate(&review, chat_asks(false, Some(unsupported))).await;
    assert_eq!(recorded(&decision), [
        builtin_admitted(CHAT_PLAN, false, &root.join("review")),
        excluded("claude", CHAT_PLAN, "scope_unavailable", unsupported),
        excluded("codex", CHAT_PLAN, "scope_unavailable", unsupported),
    ]);
    let unenforceable = "this adapter cannot enforce hard model limits";
    let decision = harness.registry.evaluate(&review, chat_asks(true, Some(unsupported))).await;
    assert_eq!(recorded(&decision)[1..], [
        excluded("claude", CHAT_PLAN, "budget_unenforceable", unenforceable),
        excluded("codex", CHAT_PLAN, "budget_unenforceable", unenforceable),
    ]);

    // A bundle without workspace reads: the same daemon, minus the grant.
    let store = Arc::new(RuntimeStore::open(dir.path().join("unread")).unwrap());
    let ledger = AttemptLedger::new(store.shared_state(), None);
    let model = Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new()));
    let reviewers = external_drivers(dir.path());
    let drivers = test_drivers(&ledger, capture_router(model), &FeatureSnapshot::default(), reviewers);
    let unread = super::AttemptCoordinator::new(store, ledger, drivers, root.clone(), &FeatureSnapshot::default(), false, RuntimeMode::FullAccess, String::new());
    let no_reads = "this bundle has no workspace read grant";
    let decision = unread.registry.evaluate(&read_only, chat_asks(false, None)).await;
    assert_eq!(recorded(&decision), ids.map(|id| excluded(id, CHAT_PLAN, "insufficient_isolation", no_reads)));
}

/// A runtime mode the builtin does not run falls back rather than refusing
/// the turn: a turn that asks for `auto` runs the builtin at
/// approval-required and the candidate records the fallback; a profile may
/// take `auto` as its ceiling.
#[tokio::test]
async fn the_builtin_runs_auto_as_approval_required() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let harness = routed(dir.path(), false);
    let asked = HarnessSelection { runtime_mode: Some(RuntimeMode::Auto), ..Default::default() };
    let decision = harness.registry.evaluate(&asked, chat_asks(false, None)).await;
    assert_eq!(decision.selected.as_deref(), Some("builtin"));
    let fell_back = EffectiveMode { runtime: RuntimeMode::ApprovalRequired, interaction: InteractionMode::Default, requested: Some(RuntimeMode::Auto), fallback: true };
    assert_eq!(recorded(&decision)[0]["mode"], serde_json::to_value(fell_back).unwrap());
    let profile = serde_json::from_value(json!({"id": "careful", "revision": 0, "runtime_mode": "auto"})).unwrap();
    assert_eq!(harness.save_profile(profile).unwrap().runtime_mode, Some(RuntimeMode::Auto));
}

/// The daemon's `maxRuntimeMode` bounds every turn: a turn that asks for
/// nothing is lowered to it, one that asks for more is refused with the
/// reason, which the decision gives as every candidate's, and one that asks
/// within it runs as asked.
#[tokio::test]
async fn the_ceiling_lowers_a_default_and_refuses_a_wider_request() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let harness = routed_capped(dir.path(), false, Vec::new(), RuntimeMode::AutoAcceptEdits);
    let decision = harness.registry.evaluate(&HarnessSelection::default(), chat_asks(false, None)).await;
    assert_eq!(decision.selected.as_deref(), Some("builtin"));
    assert_eq!(recorded(&decision)[0]["mode"], serde_json::to_value(mode_for(&super::builtin::TRAITS, ROUND)).unwrap());

    let wider = HarnessSelection { runtime_mode: Some(RuntimeMode::FullAccess), ..Default::default() };
    let decision = harness.registry.evaluate(&wider, chat_asks(false, None)).await;
    let builtin = &recorded(&decision)[0];
    assert_eq!((decision.selected.as_deref(), decision.reason.as_str()), (None, "mode_refused"));
    assert_eq!(
        [&builtin["available"], &builtin["reason"], &builtin["detail"], &builtin["mode"]["runtime"]],
        [&json!(false), &json!("mode_refused"), &json!("runtime mode full-access is above the bound auto-accept-edits"), &json!("full-access")]
    );
    let within = HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() };
    let decision = harness.registry.evaluate(&within, chat_asks(false, None)).await;
    assert_eq!(recorded(&decision)[0]["mode"]["runtime"], json!("approval-required"));
}

/// A chat turn that names no mode asks what its session asks; a mode the
/// turn names itself wins.
#[tokio::test]
async fn a_chat_turn_asks_for_its_sessions_modes() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let answer = || vec![MockStreamEvent::text("noted"), MockStreamEvent::final_response_with_default_usage()];
    let f = chat_sessions(Arc::new(MockModel::from_stream_turns([answer(), answer()]))).await;
    let session = f.sessions.try_create_session("careful").await.unwrap();
    let settings = miumiu_contracts::harness::SessionHarnessUpdate {
        runtime_mode: Some(Some(RuntimeMode::ApprovalRequired)),
        interaction_mode: Some(Some(InteractionMode::Plan)),
        ..Default::default()
    };
    f.harness.update_session_harness("careful", settings).unwrap();
    let run_turn = |selection: HarnessSelection| {
        let parts = vec![ChatContentPart::text("hello")];
        let mut prepared = session.prepare_turn_with_attachments("hello", parts.clone(), Vec::new());
        prepared.bind_harness(selection);
        Box::pin(session.run_test_prepared(prepared, parts))
    };
    let mode = || f.harness.ledger().current(&f.runs.list_runs(1).unwrap()[0].run_id).unwrap().unwrap().scope.mode;

    run_turn(HarnessSelection::default()).await.unwrap();
    let asked = Some(RuntimeMode::ApprovalRequired);
    assert_eq!(mode(), EffectiveMode { runtime: RuntimeMode::ApprovalRequired, interaction: InteractionMode::Plan, requested: asked, fallback: false });
    run_turn(HarnessSelection { runtime_mode: Some(RuntimeMode::AutoAcceptEdits), ..Default::default() }).await.unwrap();
    let asked = Some(RuntimeMode::AutoAcceptEdits);
    assert_eq!(mode(), EffectiveMode { runtime: RuntimeMode::AutoAcceptEdits, interaction: InteractionMode::Plan, requested: asked, fallback: false });
}

/// A reviewer runs a turn that asked to change things only in plan, so it
/// takes such a turn over only when chosen: on a narrower checkout the
/// builtin at full access is excluded, and the reviewer, admitted with the
/// fallback recorded, is picked neither as the eligible profile nor as the
/// session's recent success; on the root the builtin default runs it. Fixed
/// on it, the turn runs there in plan. A turn that asks to plan is no
/// fallback for it, and its recent success still picks it.
#[tokio::test]
async fn a_reviewer_runs_a_writable_turn_only_when_chosen() {
    let reviewer = super::fake::TRAITS;
    let declared = || -> Vec<Arc<dyn super::HarnessDriver>> { vec![Arc::new(DeclaredDriver { id: "declared-review", traits: reviewer })] };
    let dir = tempfile::tempdir().unwrap();
    let harness = routed_over(dir.path(), false, declared());
    let recently = || super::routing::Requirements { recent_success: Some("declared-review"), ..chat_asks(false, None) };
    let picked = |decision: &RoutingDecision| (decision.selected.clone(), decision.reason.clone());
    let picks = |id: Option<&str>, reason: &str| (id.map(str::to_owned), reason.to_owned());
    let narrower = HarnessSelection { workspace: Some("review".into()), ..Default::default() };
    let decision = harness.candidates(&narrower).await;
    assert_eq!(picked(&decision), picks(None, "no_eligible_profile"));
    let candidate = &recorded(&decision)[1];
    assert_eq!((&candidate["available"], &candidate["mode"]), (&serde_json::json!(true), &serde_json::to_value(mode_for(&reviewer, CHAT)).unwrap()));
    assert_eq!(picked(&harness.registry.evaluate(&narrower, recently()).await), picks(None, "no_eligible_profile"));
    let root = HarnessSelection { workspace: Some(".".into()), ..Default::default() };
    let decision = harness.registry.evaluate(&root, recently()).await;
    assert_eq!(recorded(&decision)[1]["available"], serde_json::json!(true));
    assert_eq!(picked(&decision), picks(Some("builtin"), "builtin_default"));

    let fixed = HarnessSelection { fixed: Some("declared-review".into()), ..narrower.clone() };
    assert_eq!(picked(&harness.candidates(&fixed).await), picks(Some("declared-review"), "fixed"));
    let plan = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..narrower };
    let decision = harness.registry.evaluate(&plan, recently()).await;
    assert_eq!(recorded(&decision)[1]["mode"], serde_json::to_value(mode_for(&reviewer, CHAT_PLAN)).unwrap());
    assert_eq!(picked(&decision), picks(Some("declared-review"), "recent_success"));
}

/// An agent outside the daemon that runs every runtime mode and asks the
/// host before what its mode does not allow, as an ACP agent does.
const OUTSIDE_AGENT: super::driver::DriverTraits = super::driver::DriverTraits {
    in_process: false,
    observable: false,
    meters_model_calls: false,
    input: super::driver::DriverInputKind::DisclosedText,
    workspace: super::driver::WorkspaceNeed::Directory,
    resumes_native_thread: true,
    modes: super::driver::DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&RuntimeMode::ALL)),
    needs_shell: false,
};

/// A turn fixed on an agent outside the daemon at auto runs there when the
/// call's features reach everything; when they grant no commands and no
/// network (the minimal bundle), the agent, which at auto would run them
/// without asking, runs at auto-accept-edits with the fallback recorded,
/// still picked because the turn fixed it.
#[tokio::test]
async fn routing_holds_an_agent_outside_the_daemon_to_what_the_call_reaches() {
    let dir = tempfile::tempdir().unwrap();
    let harness = routed_over(dir.path(), false, vec![Arc::new(DeclaredDriver { id: "declared-agent", traits: OUTSIDE_AGENT })]);
    let auto = HarnessSelection { fixed: Some("declared-agent".into()), runtime_mode: Some(RuntimeMode::Auto), ..Default::default() };
    let picked = |decision: &RoutingDecision| {
        let candidate = decision.candidates.iter().find(|c| c.profile_id == "declared-agent").unwrap();
        (decision.selected.clone(), candidate.mode)
    };
    let ran = |runtime, fallback| EffectiveMode { runtime, interaction: InteractionMode::Default, requested: Some(RuntimeMode::Auto), fallback };
    let decision = harness.registry.evaluate(&auto, chat_asks(false, None)).await;
    assert_eq!(picked(&decision), (Some("declared-agent".into()), ran(RuntimeMode::Auto, false)));
    let minimal = super::routing::Requirements { reach: super::permission::Reach { write: true, shell: false, web: false }, ..chat_asks(false, None) };
    let decision = harness.registry.evaluate(&auto, minimal).await;
    assert_eq!(picked(&decision), (Some("declared-agent".into()), ran(RuntimeMode::AutoAcceptEdits, true)));
}

/// On a chat checkout narrower than the session's root, an agent outside
/// the daemon runs only where it asks before commands: at auto and full
/// access its commands may act outside the checkout unasked, so it is
/// excluded; at auto-accept-edits it is admitted, and so is auto on the
/// root itself.
#[tokio::test]
async fn an_agent_outside_the_daemon_runs_a_narrower_checkout_only_below_auto() {
    let dir = tempfile::tempdir().unwrap();
    let harness = routed_over(dir.path(), false, vec![Arc::new(DeclaredDriver { id: "declared-agent", traits: OUTSIDE_AGENT })]);
    let narrower = HarnessSelection { fixed: Some("declared-agent".into()), workspace: Some("review".into()), ..Default::default() };
    let at = |selection: &HarnessSelection, runtime| HarnessSelection { runtime_mode: Some(runtime), ..selection.clone() };
    let admitted = |decision: &RoutingDecision| {
        let candidate = decision.candidates.iter().find(|c| c.profile_id == "declared-agent").unwrap();
        (candidate.available, candidate.detail.clone())
    };
    let unapproved = "a narrower chat checkout requires plan or a mode that asks before commands";
    for runtime in [RuntimeMode::Auto, RuntimeMode::FullAccess] {
        let decision = harness.registry.evaluate(&at(&narrower, runtime), chat_asks(false, None)).await;
        assert_eq!((decision.selected.as_deref(), admitted(&decision)), (None, (false, Some(unapproved.into()))), "{runtime:?}");
    }
    let decision = harness.registry.evaluate(&at(&narrower, RuntimeMode::AutoAcceptEdits), chat_asks(false, None)).await;
    assert_eq!((decision.selected.as_deref(), admitted(&decision)), (Some("declared-agent"), (true, None)));
    let root = HarnessSelection { workspace: Some(".".into()), ..narrower };
    let decision = harness.registry.evaluate(&at(&root, RuntimeMode::Auto), chat_asks(false, None)).await;
    assert_eq!((decision.selected.as_deref(), admitted(&decision)), (Some("declared-agent"), (true, None)));
}

/// The harness advisor keeps routing's pick or names a candidate routing
/// could pick unchosen: a reviewer that would only plan a turn that asked to
/// change things is not offered, and naming it keeps the turn on the
/// builtin; on a turn that asks to plan the reviewer is no fallback, and the
/// advisor's pick runs.
#[tokio::test]
async fn the_advisor_hands_a_writable_turn_to_no_reviewer() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let reviewer = super::fake::TRAITS;
    let declared: Vec<Arc<dyn super::HarnessDriver>> = vec![Arc::new(DeclaredDriver { id: "declared-review", traits: reviewer })];
    let suggestion = r#"{"candidate_id": "declared-review", "reason": "it reviews"}"#;
    let advice = || vec![MockStreamEvent::text(suggestion), MockStreamEvent::final_response_with_default_usage()];
    let advisor = MockModel::from_stream_turns([advice(), advice()]);
    let dir = tempfile::tempdir().unwrap();
    let harness = routed_with(dir.path(), false, declared, RuntimeMode::FullAccess, Some(advisor.clone()));
    let advised = |selection: HarnessSelection| {
        let harness = harness.clone();
        async move {
            let mut decision = harness.registry.evaluate(&selection, chat_asks(false, None)).await;
            assert_eq!((decision.selected.as_deref(), decision.reason.as_str()), (Some("builtin"), "builtin_default"));
            harness.registry.advise("advised", &mut decision, None, false).await.unwrap();
            (decision.selected, decision.reason)
        }
    };
    let root = HarnessSelection { workspace: Some(".".into()), ..Default::default() };
    assert_eq!(advised(root.clone()).await, (Some("builtin".into()), "builtin_default".into()));
    assert!(advisor.requests().is_empty(), "the advisor was offered no choice");
    let plan = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..root.clone() };
    assert_eq!(advised(plan).await, (Some("declared-review".into()), "agent_suggestion".into()));
    assert_eq!(advisor.requests().len(), 1);
    // With a second local profile there is a choice to offer, but not the
    // reviewer, and naming it anyway keeps routing's pick.
    harness.save_profile(serde_json::from_value(serde_json::json!({"id": "local", "revision": 0})).unwrap()).unwrap();
    assert_eq!(advised(root).await, (Some("builtin".into()), "builtin_default".into()));
    let offered = serde_json::to_string(&advisor.requests()[1]).unwrap();
    assert!(offered.contains("local") && !offered.contains("declared-review"), "{offered}");
}

/// A driver that declares `traits` and finds every candidate it is asked
/// about available; it never runs an attempt.
struct DeclaredDriver {
    id: &'static str,
    traits: super::driver::DriverTraits,
}

#[async_trait::async_trait]
impl super::HarnessDriver for DeclaredDriver {
    fn id(&self) -> &str {
        self.id
    }

    fn traits(&self) -> &super::driver::DriverTraits {
        &self.traits
    }

    async fn probe(&self, _: &super::driver::ProbeTarget<'_>) -> super::driver::Probe {
        super::driver::Probe {
            available: true,
            reason: None,
            version: "declared-1".into(),
            profile_rev: format!("{}-rev", self.id),
            checkout_rev: Some("declared-commit".into()),
            model: None,
        }
    }

    async fn run(&self, _: super::driver::DriverTurn<'_>) -> anyhow::Result<super::driver::DriverOutcome> {
        anyhow::bail!("a declared driver runs no attempt")
    }

    async fn observe(&self, _: &super::ledger::AttemptRecord) -> Option<super::driver::DriverOutcome> {
        None
    }
}

/// Routing reads what a driver declares, not its name: a driver registered
/// under a new id with the reviewers' traits is admitted, probed and
/// described like them, one with the builtin's traits like the builtin, and
/// both ids are kept from custom profiles.
#[tokio::test]
async fn routing_admits_and_describes_a_driver_by_its_declared_traits() {
    use super::driver::{DriverInputKind, DriverModes, DriverTraits, WorkspaceNeed};
    use serde_json::json;
    let reviewer = DriverTraits {
        in_process: false,
        observable: true,
        meters_model_calls: false,
        input: DriverInputKind::DisclosedText,
        workspace: WorkspaceNeed::Directory,
        resumes_native_thread: true,
        modes: DriverModes::PlanOnly,
        needs_shell: false,
    };
    let local = DriverTraits {
        in_process: true,
        observable: false,
        meters_model_calls: true,
        input: DriverInputKind::SessionWindow,
        workspace: WorkspaceNeed::Optional,
        resumes_native_thread: false,
        modes: super::builtin::TRAITS.modes,
        needs_shell: false,
    };
    let declared = || -> Vec<Arc<dyn super::HarnessDriver>> {
        vec![Arc::new(DeclaredDriver { id: "declared-local", traits: local }), Arc::new(DeclaredDriver { id: "declared-review", traits: reviewer })]
    };
    let probed = |id: &str, traits: DriverTraits, asks: Asks| json!({
        "driver": id, "traits": traits, "mode": mode_for(&traits, asks),
        "checkout_revision": "declared-commit", "model": null, "profile": null,
        "profile_id": id, "version": "declared-1", "profile_rev": format!("{id}-rev"),
        "available": true, "reason": null, "detail": null,
    });
    let dir = tempfile::tempdir().unwrap();

    let chat = routed_over(dir.path(), false, declared()).candidates(&HarnessSelection::default()).await;
    assert_eq!(recorded(&chat)[1..], [
        probed("declared-local", local, CHAT),
        probed("declared-review", reviewer, CHAT),
    ]);

    let review = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), workspace: Some("review".into()), ..Default::default() };
    let decision = routed_over(dir.path(), false, declared()).candidates(&review).await;
    assert_eq!((decision.selected.as_deref(), decision.reason.as_str()), (Some("builtin"), "builtin_default"));
    assert_eq!(recorded(&decision)[1..], [probed("declared-local", local, CHAT_PLAN), probed("declared-review", reviewer, CHAT_PLAN)]);

    let unenforceable = "this adapter cannot enforce hard model limits";
    let harness = routed_over(dir.path(), true, declared());
    let decision = harness.candidates(&review).await;
    assert_eq!(recorded(&decision)[2], excluded_as("declared-review", reviewer, CHAT_PLAN, "budget_unenforceable", unenforceable));
    for id in ["declared-local", "declared-review"] {
        let profile = serde_json::from_value(json!({"id": id, "revision": 0})).unwrap();
        assert_eq!(harness.save_profile(profile).unwrap_err().to_string(), "invalid custom profile id", "{id}");
    }
}

/// Each trait counts on its own, not as part of a builtin or reviewer
/// bundle: an in-process driver that meters no model call is admitted to a
/// chat turn with host-controlled writes but no hard budget, and excluded
/// under one. A plan-only driver outside the daemon
/// runs any turn in plan, since the host cannot gate its writes, and needs
/// no explicit checkout.
#[tokio::test]
async fn routing_reads_each_declared_trait_on_its_own() {
    use super::driver::{DriverInputKind, DriverModes, DriverTraits, WorkspaceNeed};
    use serde_json::json;
    let unmetered = DriverTraits {
        in_process: true,
        observable: false,
        meters_model_calls: false,
        input: DriverInputKind::SessionWindow,
        workspace: WorkspaceNeed::Optional,
        resumes_native_thread: false,
        modes: super::builtin::TRAITS.modes,
        needs_shell: false,
    };
    let open_review = DriverTraits {
        in_process: false,
        observable: true,
        meters_model_calls: false,
        input: DriverInputKind::DisclosedText,
        workspace: WorkspaceNeed::Optional,
        resumes_native_thread: true,
        modes: DriverModes::PlanOnly,
        needs_shell: false,
    };
    let declared = || -> Vec<Arc<dyn super::HarnessDriver>> {
        vec![Arc::new(DeclaredDriver { id: "declared-open-review", traits: open_review }), Arc::new(DeclaredDriver { id: "declared-unmetered", traits: unmetered })]
    };
    let probed = |id: &str, traits: DriverTraits, asks: Asks| json!({
        "driver": id, "traits": traits, "mode": mode_for(&traits, asks),
        "checkout_revision": "declared-commit", "model": null, "profile": null,
        "profile_id": id, "version": "declared-1", "profile_rev": format!("{id}-rev"),
        "available": true, "reason": null, "detail": null,
    });
    let dir = tempfile::tempdir().unwrap();
    let chat = routed_over(dir.path(), false, declared()).candidates(&HarnessSelection::default()).await;
    assert_eq!(recorded(&chat)[1..], [probed("declared-open-review", open_review, CHAT), probed("declared-unmetered", unmetered, CHAT)]);
    let read_only = HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() };
    let review = routed_over(dir.path(), false, declared()).candidates(&read_only).await;
    assert_eq!(recorded(&review)[1..], [probed("declared-open-review", open_review, CHAT_PLAN), probed("declared-unmetered", unmetered, CHAT_PLAN)]);

    let unenforceable = "this adapter cannot enforce hard model limits";
    let budgeted = routed_over(dir.path(), true, declared()).candidates(&HarnessSelection::default()).await;
    assert_eq!(recorded(&budgeted)[1..], [
        excluded_as("declared-open-review", open_review, CHAT, "budget_unenforceable", unenforceable),
        excluded_as("declared-unmetered", unmetered, CHAT, "budget_unenforceable", unenforceable),
    ]);
    let budgeted = routed_over(dir.path(), true, declared()).candidates(&read_only).await;
    assert_eq!(recorded(&budgeted)[1..], [
        excluded_as("declared-open-review", open_review, CHAT_PLAN, "budget_unenforceable", unenforceable),
        excluded_as("declared-unmetered", unmetered, CHAT_PLAN, "budget_unenforceable", unenforceable),
    ]);
}

/// The registry refuses a driver, including the builtin,
/// whose traits disagree on where it runs: in the daemon but given only
/// disclosed text or continuing a native thread; outside it but given the
/// session window or metered by the daemon. A driver outside the daemon may run beyond plan (an ACP
/// agent asks the host for what its mode does not allow).
#[test]
fn the_registry_refuses_a_driver_whose_traits_disagree() {
    use super::driver::{DriverInputKind, DriverTraits, WorkspaceNeed};
    let (local, remote) = (super::builtin::TRAITS, super::fake::TRAITS);
    let driver = |id: &'static str, traits: DriverTraits| -> Arc<dyn super::HarnessDriver> { Arc::new(DeclaredDriver { id, traits }) };
    let refused = |result: anyhow::Result<super::Drivers>| result.err().expect("contradictory traits were accepted").to_string();
    let contradictions = [
        (DriverTraits { input: DriverInputKind::DisclosedText, ..local }, "harness driver odd must read the session window exactly when it runs in the daemon"),
        (DriverTraits { resumes_native_thread: true, ..local }, "harness driver odd runs in the daemon, so it has no native thread to resume"),
        (DriverTraits { input: DriverInputKind::SessionWindow, ..remote }, "harness driver odd must read the session window exactly when it runs in the daemon"),
        (DriverTraits { meters_model_calls: true, ..remote }, "harness driver odd runs outside the daemon, so no daemon meter sees its model calls"),
    ];
    for (traits, reason) in contradictions {
        assert_eq!(refused(super::Drivers::new(driver("odd", traits), [])), reason);
        assert_eq!(refused(super::Drivers::new(driver("builtin", local), [driver("odd", traits)])), reason);
    }
    assert!(super::Drivers::new(driver("builtin", local), [driver("reviewer", remote)]).is_ok());
    let asking = DriverTraits { modes: local.modes, workspace: WorkspaceNeed::Optional, ..remote };
    assert!(super::Drivers::new(driver("builtin", local), [driver("agent", asking)]).is_ok());
}

/// A chat session whose turns may run on `fake`, beside the builtin answering
/// from `model`.
async fn sessions_with_fake(fake: &Arc<super::fake::FakeDriver>, model: crate::llm::providers::mock::MockModel) -> ChatSessions {
    chat_sessions_over(Arc::new(model), vec![fake.clone()]).await
}

/// Asks `asked` in a new session `session`, as a read-only turn fixed on the fake.
async fn ask_the_fake(f: &ChatSessions, session: &str, asked: &str) -> anyhow::Result<()> {
    let (session, prepared) = fake_turn(f, session, asked, None).await;
    Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text(asked)])).await
}

/// A read-only turn fixed on the fake that asks `asked` in a new session
/// `session`, on the checkout at `workspace` if one is given.
async fn fake_turn(
    f: &ChatSessions,
    session: &str,
    asked: &str,
    workspace: Option<&Path>,
) -> (Arc<crate::runtime::chat_runtime::SessionAgent>, crate::runtime::chat_runtime::PreparedChatTurn) {
    let session = f.sessions.try_create_session(session).await.unwrap();
    let mut prepared = session.prepare_turn_with_attachments(asked, vec![ChatContentPart::text(asked)], Vec::new());
    let selection = HarnessSelection { fixed: Some("fake".into()), interaction_mode: Some(InteractionMode::Plan), workspace: workspace.map(Path::to_owned), ..Default::default() };
    prepared.bind_harness(selection);
    (session, prepared)
}

/// The current attempt of the one run in `session`.
fn attempt_in(f: &ChatSessions, session: &str) -> super::ledger::AttemptRecord {
    let run = f.runs.list_runs(16).unwrap().into_iter().find(|r| r.session_id == session).expect("the session ran a turn");
    f.harness.ledger().current(&run.run_id).unwrap().expect("the run has an attempt")
}

/// The assistant messages of the one turn in `session`, and its status.
async fn answered_in(f: &ChatSessions, session: &str) -> (Vec<String>, crate::runtime::conversation::ConversationStatus) {
    use crate::runtime::conversation::ConversationItemContent;
    let run = f.runs.list_runs(16).unwrap().into_iter().find(|r| r.session_id == session).unwrap();
    let turn = f.context.runtime.get_conversation_turn(session, &run.run_id).await.unwrap().unwrap();
    let texts = turn.items.into_iter().filter_map(|item| match item.content {
        ConversationItemContent::AssistantMessage { text } => Some(text),
        _ => None,
    });
    (texts.collect(), turn.status)
}

/// What a test does while the fake waits at its `Pause`, before letting it go on.
async fn while_paused<T>(fake: &super::fake::FakeDriver, turn: impl std::future::Future<Output = T>, meanwhile: impl std::future::Future<Output = ()>) -> T {
    let pause = async {
        fake.reached.notified().await;
        meanwhile.await;
        fake.resume.notify_one();
    };
    // The turn's future is large; on the heap it leaves the test thread's stack alone.
    let (out, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), Box::pin(async { tokio::join!(Box::pin(turn), pause) }))
        .await
        .expect("the attempt ends once the fake goes on");
    out
}

fn control(attempt: &super::ledger::AttemptRecord, id: &str, action: ControlAction) -> ControlCommand {
    ControlCommand { command_id: id.into(), control_revision: attempt.control_revision, action }
}

/// An answer a driver outside the daemon gives is kept as the attempt's
/// answer and projected into the turn, with the usage it reported; the driver
/// was given the disclosed package, which carries the owner's words.
#[tokio::test]
async fn an_answer_from_a_driver_outside_the_daemon_is_projected_into_its_turn() {
    use super::fake::{Ending, FakeDriver, Script, Step};
    let script = Script { steps: vec![Step::Accept, Step::Usage { input_tokens: 3, output_tokens: 4 }], ending: Ending::Answer("the fake's review".into()) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, "answered", "review this change").await.unwrap();

    let attempt = attempt_in(&f, "answered");
    assert_eq!((attempt.decision.selected.as_deref(), attempt.phase), (Some("fake"), AttemptPhase::Settled));
    let report = attempt.report.unwrap();
    let usage = report.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (3, 4));
    assert_eq!(f.harness.ledger().read_artifact(&report.artifact.unwrap()).unwrap(), "the fake's review");
    let (answers, status) = answered_in(&f, "answered").await;
    assert_eq!((answers, status), (vec!["the fake's review".to_owned()], crate::runtime::conversation::ConversationStatus::Completed));
    let runs = fake.runs.lock().unwrap();
    assert!(runs[0].prompt.contains("review this change") && !runs[0].stopped, "{}", runs[0].prompt);
}

/// A fork shows the answer a driver outside the daemon gave, in order, as the
/// source shows it. The projection writes the answer's text only into the
/// message's fragments (here several), and its terminal is not a model
/// draft, so the session view reads the text from the fragments alone; the
/// model window reads it from the terminal, once.
#[tokio::test]
async fn a_fork_shows_the_answer_a_driver_outside_the_daemon_gave() {
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::runtime::conversation::{ConversationItemContent, ConversationStatus};
    let answer: String = (0..4000).map(|line| format!("line {line}\n")).collect();
    assert!(answer.len() > 2 * 16 * 1024, "the answer spans several fragments");
    let script = Script { steps: vec![Step::Accept], ending: Ending::Answer(answer.clone()) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, "answered", "review this change").await.unwrap();
    assert_eq!(answered_in(&f, "answered").await, (vec![answer.clone()], ConversationStatus::Completed));

    let forked = f.context.runtime.fork_session("answered", None, None).await.unwrap();
    let turns = f.context.conversation(&forked.session_id).await.unwrap();
    let [turn] = turns.as_slice() else { panic!("one copied turn: {turns:?}") };
    let texts: Vec<&str> = turn
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ConversationItemContent::AssistantMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        texts == [answer.as_str()] && turn.status == ConversationStatus::Completed,
        "the fork shows {:?} bytes of answer text, status {:?}",
        texts.iter().map(|text| text.len()).collect::<Vec<_>>(),
        turn.status
    );
    let window = serde_json::to_string(&f.context.restore_window(&forked.session_id).await.unwrap()).unwrap();
    assert_eq!(window.matches("line 3999").count(), 1, "{window}");
}

/// A driver that never started its turn fails the attempt as not started and
/// frees its leases.
#[tokio::test]
async fn a_driver_that_never_started_fails_its_attempt_as_not_started() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script};
    let ending = Ending::Outcome(DriverOutcome::NotStarted { reason: "the fake could not start".into() });
    let fake = Arc::new(FakeDriver::new("fake", [Script { steps: Vec::new(), ending }]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let error = ask_the_fake(&f, "unstarted", "review this change").await.unwrap_err();
    assert!(error.to_string().contains("the fake could not start"), "{error}");

    let attempt = attempt_in(&f, "unstarted");
    let report = attempt.report.unwrap();
    assert_eq!((attempt.phase, report.not_started, report.error.as_deref()), (AttemptPhase::Failed, true, Some("the fake could not start")));
    assert!(f.harness.ledger().unresolved().unwrap().is_empty());
}

/// An attempt whose driver cannot tell what became of its turn awaits
/// reconciliation and keeps its session's lease: no other attempt of the
/// session may dispatch.
#[tokio::test]
async fn an_attempt_left_for_reconciliation_keeps_its_lease() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let ending = Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() });
    let fake = Arc::new(FakeDriver::new("fake", [Script { steps: vec![Step::Accept], ending }]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, "unsettled", "review this change").await.unwrap_err();

    let attempt = attempt_in(&f, "unsettled");
    assert_eq!((attempt.phase, attempt.report.unwrap().error.as_deref()), (AttemptPhase::NeedsReconciliation, Some("the fake lost its process")));
    let open: Vec<_> = f.harness.ledger().unresolved().unwrap().into_iter().map(|a| a.key).collect();
    assert_eq!(open, [attempt.key.clone()]);
    let error = f.harness.ledger().dispatch(&run_ctx("next", "unsettled"), None, decision_builtin(), scope_ws(None, true)).unwrap_err();
    assert_eq!(error.downcast_ref::<LeaseConflict>().unwrap().reason, "session_busy");
}

/// The owner's message `text`, queued in `session` as `/chat` queues it.
fn queued_message(f: &ChatSessions, session: &str, id: &str, text: &str) -> inbox::InputEnvelope {
    let parts = vec![ChatContentPart::text(text)];
    let admission = ChatRequestReceipt {
        schema_version: 1,
        session_id: session.into(),
        message_id: format!("msg-{id}"),
        request_id: format!("req-{id}"),
        run: RunContext::chat(session, &crate::features::standard_snapshot()),
        content_digest: chat_requests::content_digest(&parts, &parts).unwrap(),
    };
    let state = f.context.runtime.shared_state();
    inbox::enqueue(HumanMessageOrigin::for_test(), &state, InputKind::Followup, admission, parts.clone(), parts, Default::default()).unwrap().record
}

/// A session holds one open turn at a time, and a turn left for
/// reconciliation holds it after its call returned: the session's queue
/// leaves the owner's next message pending, with no run, until the owner
/// reconciles; the turn's close then starts the message by itself. A
/// message withdrawn while it waits ends at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_message_waits_for_a_turn_left_for_reconciliation() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use std::time::Duration;
    let ending = Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() });
    let fake = Arc::new(FakeDriver::new("fake", [Script { steps: vec![Step::Accept], ending }]));
    let answer = vec![MockStreamEvent::text("the next answer"), MockStreamEvent::final_response_with_total_tokens(10)];
    let f = sessions_with_fake(&fake, MockModel::from_stream_turns([answer])).await;
    ask_the_fake(&f, "held", "review this change").await.unwrap_err();
    let held = attempt_in(&f, "held");
    assert_eq!(held.phase, AttemptPhase::NeedsReconciliation);
    let session = f.sessions.get_session("held").await.unwrap();
    let state = f.context.runtime.shared_state();
    let start = |input: inbox::InputEnvelope| {
        let session = session.clone();
        tokio::spawn(async move {
            let prepared = session.restore_queued(&input);
            let change = session.subscribe_queue();
            Box::pin(session.run_queued(prepared, input, tokio_util::sync::CancellationToken::new(), change)).await
        })
    };

    let withdrawn = start(queued_message(&f, "held", "gone", "never mind"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!withdrawn.is_finished(), "the message waits behind the open turn");
    assert_eq!(session.cancel_input_request("req-gone").unwrap(), "withdrawn");
    let ended = tokio::time::timeout(Duration::from_secs(5), withdrawn).await.expect("the withdrawal ends the wait at once");
    assert!(ended.unwrap().unwrap_err().to_string().contains("cancelled"));

    let next = queued_message(&f, "held", "next", "and now?");
    let next_run = next.admission.run.run_id.clone();
    let waiting = start(next);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "the message waits behind the open turn");
    assert_eq!(inbox::receipt(&state, "held", "msg-next").unwrap().unwrap().delivery, Delivery::Pending);
    assert!(f.runs.get_run(&next_run).unwrap().is_none(), "no run starts while the session's turn is open");
    assert_eq!(f.context.open_runs("held").await.unwrap(), [held.key.run_id.clone()]);

    let reconcile = ControlCommand {
        command_id: "reconcile-held".into(),
        control_revision: held.control_revision,
        action: ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "nothing was written".into(), actor: "owner".into() },
    };
    assert_eq!(f.harness.control(&held.key, &reconcile).await.unwrap().status, ControlStatus::Accepted);
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("the reconciliation's close starts the waiting message")
        .unwrap()
        .unwrap();
    assert_eq!(turn_end_of(&f.context, "held", &held.key.run_id).await, Some(mmdb::context::TurnStatus::Failed));
    assert_eq!(turn_end_of(&f.context, "held", &next_run).await, Some(mmdb::context::TurnStatus::Completed));
    let answered = f.context.runtime.get_conversation_turn("held", &next_run).await.unwrap().unwrap();
    assert!(answered.items.iter().any(|item| matches!(&item.content,
        crate::runtime::conversation::ConversationItemContent::AssistantMessage { text } if text == "the next answer")));
}

/// A queued message outlives a read of its session that fails while it
/// waits (the store failing for a while): it stays queued, and its waiter
/// reads the session again after a short wait. Once the turn it waits for
/// has closed and the store reads again, the message starts by itself,
/// though nothing else wakes its waiter. Here the message's own row cannot
/// be read when the held turn's close wakes the waiter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_message_outlives_a_failed_read_of_its_session() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use mmdb::context::TurnStatus;
    use std::time::Duration;
    let ending = Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() });
    let fake = Arc::new(FakeDriver::new("fake", [Script { steps: vec![Step::Accept], ending }]));
    let answer = vec![MockStreamEvent::text("the next answer"), MockStreamEvent::final_response_with_total_tokens(10)];
    let f = sessions_with_fake(&fake, MockModel::from_stream_turns([answer])).await;
    ask_the_fake(&f, "held", "review this change").await.unwrap_err();
    let held = attempt_in(&f, "held");
    let session = f.sessions.get_session("held").await.unwrap();
    let state = f.context.runtime.shared_state();
    let next = queued_message(&f, "held", "next", "and now?");
    let next_run = next.admission.run.run_id.clone();
    let waiting = tokio::spawn(async move {
        let prepared = session.restore_queued(&next);
        let change = session.subscribe_queue();
        Box::pin(session.run_queued(prepared, next, tokio_util::sync::CancellationToken::new(), change)).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "the message waits behind the open turn");

    // The message's row stops reading; the held turn's close wakes its waiter.
    let row = inbox::input_key("held", "msg-next");
    let stored = state.get(inbox::NS, &row).unwrap().expect("the message is queued").value;
    state.put(inbox::NS, &row, serde_json::json!("not an input")).unwrap();
    let reconcile = ControlCommand {
        command_id: "reconcile-held".into(),
        control_revision: held.control_revision,
        action: ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "nothing was written".into(), actor: "owner".into() },
    };
    assert_eq!(f.harness.control(&held.key, &reconcile).await.unwrap().status, ControlStatus::Accepted);
    assert_eq!(turn_end_of(&f.context, "held", &held.key.run_id).await, Some(TurnStatus::Failed));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "a failed read leaves the message its waiter");
    assert!(f.runs.get_run(&next_run).unwrap().is_none(), "nothing started it");

    // The row reads again; nothing but the waiter's own wait wakes it.
    state.put(inbox::NS, &row, stored).unwrap();
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("the waiter reads its session again and starts the message")
        .unwrap()
        .unwrap();
    assert_eq!(turn_end_of(&f.context, "held", &next_run).await, Some(TurnStatus::Completed));
    let answered = f.context.runtime.get_conversation_turn("held", &next_run).await.unwrap().unwrap();
    assert!(answered.items.iter().any(|item| matches!(&item.content,
        crate::runtime::conversation::ConversationItemContent::AssistantMessage { text } if text == "the next answer")));
}

/// A queued message withdrawn while its waiter cannot read its session's
/// turns (the context's store failing, the queue's store working) ends at
/// once, as one withdrawn while it waits behind the turn does: the claim
/// that would read the withdrawal comes only after that read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_message_withdrawn_while_its_session_cannot_be_read_ends_at_once() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use std::time::Duration;
    let ending = Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() });
    let fake = Arc::new(FakeDriver::new("fake", [Script { steps: vec![Step::Accept], ending }]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, "held", "review this change").await.unwrap_err();
    let session = f.sessions.get_session("held").await.unwrap();
    let next = queued_message(&f, "held", "next", "and now?");
    let waiting = tokio::spawn({
        let session = session.clone();
        async move {
            let prepared = session.restore_queued(&next);
            let change = session.subscribe_queue();
            Box::pin(session.run_queued(prepared, next, tokio_util::sync::CancellationToken::new(), change)).await
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "the message waits behind the open turn");

    // Its waiter reads the session again and fails, at least once, before
    // the withdrawal.
    const FAILING: usize = 100;
    f.context.fail_next_open_runs(FAILING);
    session.wake_input_waiters();
    let failed_read = async {
        while f.context.open_runs_failures_left() == FAILING {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), failed_read).await.expect("the waiter reads its session again");
    assert!(!waiting.is_finished(), "a failed read leaves the message its waiter");
    assert_eq!(session.cancel_input_request("req-next").unwrap(), "withdrawn");
    let ended = tokio::time::timeout(Duration::from_secs(5), waiting).await.expect("the withdrawal ends the wait at once");
    assert!(ended.unwrap().unwrap_err().to_string().contains("cancelled"));
    f.context.fail_next_open_runs(0);
}

/// The sessions' queues run a bounded number of turns at once: an input
/// that could start while every turn slot runs a turn waits, unclaimed and
/// with no run, and its withdrawal still ends it at once; the next input
/// takes a slot once one comes free. An input waiting for its session's
/// lock (a turn of the session runs) gives its slot back meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_message_waits_for_a_turn_slot() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use std::time::Duration;
    let fake = Arc::new(super::fake::FakeDriver::new("fake", []));
    let answer = vec![MockStreamEvent::text("a slot came free"), MockStreamEvent::final_response_with_total_tokens(10)];
    let f = sessions_with_fake(&fake, MockModel::from_stream_turns([answer])).await;
    let session = f.sessions.try_create_session("crowded").await.unwrap();
    let state = f.context.runtime.shared_state();
    let start = |input: inbox::InputEnvelope| {
        let session = session.clone();
        tokio::spawn(async move {
            let prepared = session.restore_queued(&input);
            let change = session.subscribe_queue();
            Box::pin(session.run_queued(prepared, input, tokio_util::sync::CancellationToken::new(), change)).await
        })
    };
    let slots = f.sessions.turn_slots.clone();
    let all = slots.available_permits();
    let every_slot = slots.clone().acquire_many_owned(all as u32).await.unwrap();

    let withdrawn = start(queued_message(&f, "crowded", "gone", "never mind"));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!withdrawn.is_finished(), "the message waits for a slot");
    assert_eq!(session.cancel_input_request("req-gone").unwrap(), "withdrawn");
    let ended = tokio::time::timeout(Duration::from_secs(5), withdrawn).await.expect("the withdrawal ends the wait at once");
    assert!(ended.unwrap().unwrap_err().to_string().contains("cancelled"));

    let next = queued_message(&f, "crowded", "next", "and now?");
    let next_run = next.admission.run.run_id.clone();
    let waiting = start(next);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "the message waits for a slot");
    assert_eq!(inbox::receipt(&state, "crowded", "msg-next").unwrap().unwrap().delivery, Delivery::Pending);
    assert!(f.runs.get_run(&next_run).unwrap().is_none(), "no run starts without a slot");

    // Slots come free while another holds the session's lock.
    let held = session.lock_operation().await;
    drop(every_slot);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished() && f.runs.get_run(&next_run).unwrap().is_none(), "the message waits for the session's lock");
    assert_eq!(slots.available_permits(), all, "a message waiting for its session's lock holds no slot");
    drop(held);
    tokio::time::timeout(Duration::from_secs(30), waiting)
        .await
        .expect("a freed slot and lock start the waiting message")
        .unwrap()
        .unwrap();
    assert_eq!(turn_end_of(&f.context, "crowded", &next_run).await, Some(mmdb::context::TurnStatus::Completed));
    assert_eq!(slots.available_permits(), all, "the turn gave its slot back");
}

/// Stopping an attempt cancels its driver's stop, and the attempt ends as
/// the driver reports.
#[tokio::test]
async fn stopping_an_attempt_cancels_its_drivers_stop() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let script = Script { steps: vec![Step::Accept, Step::Pause, Step::AwaitStop], ending: Ending::Outcome(DriverOutcome::Cancelled) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let cancel = async {
        let attempt = attempt_in(&f, "stopped");
        let receipt = f.harness.control(&attempt.key, &control(&attempt, "stop-the-fake", ControlAction::Cancel)).await.unwrap();
        assert_eq!(receipt.status, ControlStatus::Accepted);
    };
    while_paused(&fake, ask_the_fake(&f, "stopped", "review this change"), cancel).await.unwrap_err();

    let attempt = attempt_in(&f, "stopped");
    assert_eq!((attempt.phase, attempt.report.unwrap().error.as_deref()), (AttemptPhase::Cancelled, Some("cancelled by driver")));
    assert!(fake.runs.lock().unwrap()[0].stopped);
}

/// A deadline no longer keeps a driver outside the daemon out of a turn: only
/// a token or call limit needs the daemon's meter. The host stops the
/// driver once the deadline passes, and an answer it gives after that is
/// cancelled.
#[tokio::test]
async fn a_driver_outside_the_daemon_is_stopped_at_its_deadline() {
    use super::fake::{Ending, FakeDriver, Script, Step};
    let script = Script { steps: vec![Step::Accept, Step::AwaitStop], ending: Ending::Answer("too late".into()) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let budget = crate::agent::types::AgentRunBudget { max_duration: Some(std::time::Duration::from_millis(300)), ..Default::default() };
    let model = crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new());
    let f = chat_sessions_with(Arc::new(model), vec![fake.clone()], budget, crate::features::standard_snapshot()).await;
    let asked = tokio::time::timeout(std::time::Duration::from_secs(10), ask_the_fake(&f, "late", "take your time"));
    asked.await.expect("the deadline stops the driver").unwrap_err();

    let attempt = attempt_in(&f, "late");
    assert_eq!(attempt.decision.selected.as_deref(), Some("fake"));
    assert!(attempt.scope.deadline_ms.is_some() && attempt.stop_requested);
    assert_eq!((attempt.phase, attempt.report.unwrap().error.as_deref()), (AttemptPhase::Cancelled, Some("execution completed after cancellation")));
    assert!(fake.runs.lock().unwrap()[0].stopped);
}

/// An answer given after the disclosure it was made from lost its authority
/// (any source anywhere became unavailable) settles as cancelled, and nothing
/// of it reaches the turn.
#[tokio::test]
async fn an_answer_settles_as_cancelled_once_its_disclosure_changed() {
    use super::fake::{Ending, FakeDriver, Script, Step};
    let fake = Arc::new(FakeDriver::new("fake", []));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    // While the attempt runs, a message of another session is withdrawn.
    let unrelated = unrelated_turn(&f).await;
    let steps = vec![Step::Accept, Step::Act(Box::new(withdraw(&f.context, &unrelated)))];
    fake.push(Script { steps, ending: Ending::Answer("a stale review".into()) });
    ask_the_fake(&f, "stale", "review this change").await.unwrap_err();

    let attempt = attempt_in(&f, "stale");
    assert_eq!((attempt.phase, attempt.report.unwrap().error.as_deref()), (AttemptPhase::Cancelled, Some("disclosure changed before settlement")));
    assert!(answered_in(&f, "stale").await.0.is_empty());
}

/// A driver given disclosed text settles under the disclosure's authority
/// however it says it ended: a finished turn it reports once a source
/// elsewhere was withdrawn settles as cancelled, and its answer never
/// reaches the turn.
#[tokio::test]
async fn a_finished_turn_settles_as_cancelled_once_its_disclosure_changed() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let fake = Arc::new(FakeDriver::new("fake", []));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let unrelated = unrelated_turn(&f).await;
    let steps = vec![Step::Accept, Step::Act(Box::new(withdraw(&f.context, &unrelated)))];
    let report = AttemptReport { projection: Some(OutcomeProjection::Answer), answer: Some("a stale review".into()), ..Default::default() };
    fake.push(Script { steps, ending: Ending::Outcome(DriverOutcome::Finished { phase: AttemptPhase::Settled, report }) });
    ask_the_fake(&f, "finished", "review this change").await.unwrap_err();

    let attempt = attempt_in(&f, "finished");
    assert_eq!((attempt.phase, attempt.report.unwrap().error.as_deref()), (AttemptPhase::Cancelled, Some("authorization changed before settlement")));
    assert!(answered_in(&f, "finished").await.0.is_empty());
}

/// After a restart, an answer observed for an attempt left in reconciliation
/// settles only while the sources that authorized it are still available:
/// one whose owner's message was withdrawn meanwhile is cancelled.
#[tokio::test]
async fn an_observed_answer_settles_only_while_its_sources_authorize_it() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let lost = || Script { steps: vec![Step::Accept], ending: Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() }) };
    let fake = Arc::new(FakeDriver::new("fake", [lost(), lost()]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, "kept", "review this change").await.unwrap_err();
    ask_the_fake(&f, "withdrawn", "review that change").await.unwrap_err();
    let withdrawn = attempt_in(&f, "withdrawn");
    let store = f.context.database.context(f.context.access(None, mmdb::Actor::User)).unwrap();
    store.retract(mmdb::OperationId::new(), withdrawn.scope.sources[0].clone()).unwrap();
    fake.observes(Ending::Answer("the recovered review".into()));

    let kept = attempt_in(&f, "kept");
    assert_eq!(f.harness.refresh_observation(&kept.key).await.unwrap(), AttemptPhase::Settled);
    assert_eq!(answered_in(&f, "kept").await.0, ["the recovered review"]);
    let _ = f.harness.refresh_observation(&withdrawn.key).await;
    let withdrawn = attempt_in(&f, "withdrawn");
    let report = withdrawn.report.unwrap();
    assert_eq!((withdrawn.phase, report.observed, report.error.as_deref()), (AttemptPhase::Cancelled, true, Some("original source authorization expired")));
}

/// At startup, an attempt left for reconciliation that its driver now
/// reports answered ends its turn in that same start: the answer is in the
/// turn, the turn and the run closed completed, and nothing is left to
/// project. Before, the turn stayed open until the next start.
#[tokio::test]
async fn an_attempt_its_observation_decides_at_startup_ends_its_turn() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let lost = Script { steps: vec![Step::Accept], ending: Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() }) };
    let fake = Arc::new(FakeDriver::new("fake", [lost]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, "observed", "review this change").await.unwrap_err();
    assert_eq!(turn_end(&f, "observed").await, None);
    fake.observes(Ending::Answer("the recovered review".into()));

    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(attempt_in(&f, "observed").phase, AttemptPhase::Settled);
    assert_eq!(turn_end(&f, "observed").await, Some(mmdb::context::TurnStatus::Completed));
    let (answers, status) = answered_in(&f, "observed").await;
    assert_eq!((answers, status), (vec!["the recovered review".to_owned()], crate::runtime::conversation::ConversationStatus::Completed));
    let run = f.runs.list_runs(16).unwrap().into_iter().find(|r| r.session_id == "observed").unwrap();
    assert_eq!(run.status, crate::runtime::run::RunStatus::Completed);
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
}

/// At startup, an attempt outside the daemon whose driver can no longer tell
/// what became of it ends by the restart policy it was dispatched with
/// (§5.8, R11): one that ran in plan changed nothing, so it ends interrupted
/// and its turn closes in that same start; one at a mode that may write
/// stays for the owner to reconcile, its turn open. Asking to observe it
/// again leaves it so.
#[tokio::test]
async fn an_unobservable_attempt_ends_by_its_restart_policy() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use super::ledger::AttemptEffects;
    let lost = || Script { steps: vec![Step::Accept], ending: Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() }) };

    let fake = Arc::new(FakeDriver::new("fake", [lost()]).writes());
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    ask_the_fake(&f, "planned", "review this change").await.unwrap_err();
    assert_eq!(attempt_in(&f, "planned").scope.restart.effects, AttemptEffects::ReadOnly);
    restart(&f, vec![fake.clone()]).await;
    let planned = attempt_in(&f, "planned");
    assert_eq!(planned.phase, AttemptPhase::Interrupted);
    assert_eq!(planned.report.as_ref().and_then(|r| r.error.as_deref()), Some("its outcome can no longer be observed; it ran in plan"));
    assert_eq!(turn_end(&f, "planned").await, Some(mmdb::context::TurnStatus::Interrupted));

    let fake = Arc::new(FakeDriver::new("fake", [lost()]).writes());
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let session = f.sessions.try_create_session("writing").await.unwrap();
    let mut prepared = session.prepare_turn_with_attachments("change it", vec![ChatContentPart::text("change it")], Vec::new());
    prepared.bind_harness(HarnessSelection { fixed: Some("fake".into()), ..Default::default() });
    Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text("change it")])).await.unwrap_err();
    assert_eq!(attempt_in(&f, "writing").scope.restart.effects, AttemptEffects::MayWrite);
    let restarted = restart(&f, vec![fake.clone()]).await;
    let writing = attempt_in(&f, "writing");
    assert_eq!(writing.phase, AttemptPhase::NeedsReconciliation);
    assert_eq!(turn_end(&f, "writing").await, None);
    assert_eq!(restarted.refresh_observation(&writing.key).await.unwrap(), AttemptPhase::NeedsReconciliation);
    assert_eq!(turn_end(&f, "writing").await, None);
}

/// A decided attempt whose outcome the start could not project keeps its
/// turn open for the projection retry, and the next start's walk does not
/// end it either. The retry waits its first wait, then projects the answer,
/// closes the turn and the run completed, and tells the session's watchers.
#[tokio::test]
async fn a_projection_the_start_could_not_make_is_retried_into_its_turn() {
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("retried").await;
    let run = attempt.key.run_id.clone();
    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(turn_end_of(&f.context, "retried", &run).await, None);
    put_back_run_record(&f, &run, record);
    let mut watched = f.context.subscribe_presentations();

    restarted.retry_projections(Instant::now()).await;
    assert_eq!(turn_end_of(&f.context, "retried", &run).await, None, "the first retry waits");
    restarted.retry_projections(Instant::now() + Duration::from_secs(31)).await;
    assert_eq!(turn_end_of(&f.context, "retried", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "retried").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Completed, None));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
    assert_eq!(told_completed(&mut watched, &run), (ConversationStatus::Completed, None));
}

/// A held projection that an input waiting behind its turn hurries is tried
/// at once, and hurried again no sooner than five seconds after its last
/// try: here the second hurried try, once the run's record reads again,
/// projects the answer and closes the turn long before the schedule's 30 s.
/// A hurried try that fails counts for nothing: the ledger's count of
/// failed tries changes only at a try on schedule.
#[tokio::test]
async fn a_hurried_projection_is_tried_at_once_and_counts_only_on_schedule() {
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("hurried").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let restarted = restart(&f, vec![fake.clone()]).await;
    let failed = |harness: &super::AttemptCoordinator, key| harness.ledger().projection_failures(key).unwrap();
    let counted = failed(&restarted, &key).expect("the projection is pending");

    let at = Instant::now();
    assert!(restarted.hurry_projection(&run, at));
    restarted.retry_projections(at).await;
    assert_eq!(turn_end_of(&f.context, "hurried", &run).await, None, "the run's record is still missing");
    assert_eq!(failed(&restarted, &key), Some(counted), "a hurried try that fails does not count");
    put_back_run_record(&f, &run, record);
    let mut watched = f.context.subscribe_presentations();
    assert!(restarted.hurry_projection(&run, at + Duration::from_secs(1)));
    restarted.retry_projections(at + Duration::from_secs(1)).await;
    assert_eq!(turn_end_of(&f.context, "hurried", &run).await, None, "hurried again only five seconds after its last try");
    restarted.retry_projections(at + Duration::from_secs(5)).await;
    assert_eq!(turn_end_of(&f.context, "hurried", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "hurried").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert_eq!(told_completed(&mut watched, &run), (ConversationStatus::Completed, None));
    assert!(!restarted.hurry_projection(&run, at + Duration::from_secs(10)), "it is no longer held");

    // One that cannot be made: hurried tries leave the count, the scheduled one adds to it.
    let (fake, f, attempt, record) = unprojected_review("on-schedule").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    put_back_run_record(&f, &run, record);
    let answer = attempt.report.as_ref().and_then(|r| r.artifact.clone()).expect("the observed answer was kept");
    f.harness.ledger().plant_lost_artifact(&answer).unwrap();
    let restarted = restart(&f, vec![fake.clone()]).await;
    let before = failed(&restarted, &key).expect("the projection is pending");
    let at = Instant::now();
    for hurried in [at, at + Duration::from_secs(5), at + Duration::from_secs(10)] {
        assert!(restarted.hurry_projection(&run, hurried));
        restarted.retry_projections(hurried).await;
    }
    assert_eq!(failed(&restarted, &key), Some(before), "hurried tries that fail do not count");
    restarted.retry_projections(at + Duration::from_secs(31)).await;
    assert_eq!(failed(&restarted, &key), Some(before + 1), "the schedule's try counts");
    assert_eq!(turn_end_of(&f.context, "on-schedule", &run).await, None);
}

/// An answer whose projection was cut off after its message started is
/// finished by the projection retry: the next start's walk, whose replay
/// could not project it either, leaves that message running for the retry,
/// and the whole answer then shows once, completed, in a turn closed
/// completed.
#[tokio::test]
async fn an_answer_cut_off_mid_projection_is_finished_by_the_retry() {
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("cut-off").await;
    let run = attempt.key.run_id.clone();
    let writer = serde_json::from_value::<crate::runtime::run::RunRecord>(record.clone()).unwrap().context().clone();
    f.harness.ledger().plant_cut_off_answer(&f.context, &writer, &attempt, "the recovered review").await.unwrap();
    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(interrupted_in(&f, "cut-off").await, 0, "the walk leaves the answer's message to the retry");
    put_back_run_record(&f, &run, record);

    restarted.retry_projections(Instant::now() + Duration::from_secs(31)).await;
    assert_eq!(turn_end_of(&f.context, "cut-off", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "cut-off").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
}

/// How many assistant messages in `session`'s history ended interrupted.
async fn interrupted_in(f: &ChatSessions, session: &str) -> usize {
    use mmdb::context::{HistoryKind, MessageStatus};
    let (mut interrupted, mut cursor) = (0, 0);
    loop {
        let page = f.context.history(session, cursor, 100).await.unwrap();
        interrupted += page.entries.iter().filter(|h| matches!(
            h.history.as_ref().map(|h| &h.kind),
            Some(HistoryKind::AssistantTerminal { status: MessageStatus::Interrupted, .. })
        )).count();
        match page.next_sequence {
            Some(next) => cursor = next,
            None => return interrupted,
        }
    }
}

/// A projection that keeps failing is retried with a growing wait until 12
/// tries failed, the start's replay included, then given up: the answer's
/// message a projection cut off before ends interrupted, a notice in the
/// turn says the answer cannot be shown and why, the run record fails with
/// it before the projection is acknowledged, and the turn closes failed.
#[tokio::test]
async fn a_projection_that_keeps_failing_ends_its_run_after_its_last_retry() {
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("given-up").await;
    let run = attempt.key.run_id.clone();
    put_back_run_record(&f, &run, record);
    let writer = f.runs.get_run(&run).unwrap().unwrap().context().clone();
    f.harness.ledger().plant_cut_off_answer(&f.context, &writer, &attempt, "the recovered review").await.unwrap();
    let answer = attempt.report.as_ref().and_then(|r| r.artifact.clone()).expect("the observed answer was kept");
    f.harness.ledger().plant_lost_artifact(&answer).unwrap();
    let restarted = restart(&f, vec![fake.clone()]).await;
    let mut watched = f.context.subscribe_presentations();

    // The start's replay failed once; ten retries fail after it.
    let mut at = Instant::now();
    for _ in 0..10 {
        at += Duration::from_secs(11 * 60);
        restarted.retry_projections(at).await;
    }
    assert_eq!(turn_end_of(&f.context, "given-up", &run).await, None, "eleven failed tries leave the turn open");
    assert!(restarted.ledger().pending_projections().unwrap().iter().any(|a| a.key == attempt.key));
    at += Duration::from_secs(11 * 60);
    restarted.retry_projections(at).await;

    const SHOWN: &str = "the answer could not be shown: artifact content unavailable";
    assert_eq!(turn_end_of(&f.context, "given-up", &run).await, Some(TurnStatus::Failed));
    assert_eq!(interrupted_in(&f, "given-up").await, 1, "the cut-off answer's message ends interrupted");
    let turn = f.context.runtime.get_conversation_turn("given-up", &run).await.unwrap().unwrap();
    assert_eq!((turn.status, turn.error.as_deref()), (ConversationStatus::Failed, Some(SHOWN)));
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Failed, Some(SHOWN.to_owned())));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
    assert_eq!(told_completed(&mut watched, &run), (ConversationStatus::Failed, Some(SHOWN.to_owned())));
    // Given up, it is no longer the retry's: a later pass changes nothing.
    restarted.retry_projections(at + Duration::from_secs(3600)).await;
    assert_eq!(run_record(&f, &run).0, crate::runtime::run::RunStatus::Failed);
}

/// A projection's failed tries count across starts: one that fails at every
/// start is given up once 12 tries failed in all, though no process lives
/// through more than one retry of it.
#[tokio::test]
async fn a_projection_that_fails_at_every_start_is_still_given_up() {
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("restarted-often").await;
    let run = attempt.key.run_id.clone();
    put_back_run_record(&f, &run, record);
    let answer = attempt.report.as_ref().and_then(|r| r.artifact.clone()).expect("the observed answer was kept");
    f.harness.ledger().plant_lost_artifact(&answer).unwrap();
    // Each start's replay fails once, and its one retry once more.
    for _ in 0..5 {
        let restarted = restart(&f, vec![fake.clone()]).await;
        restarted.retry_projections(Instant::now() + Duration::from_secs(31)).await;
        assert_eq!(turn_end_of(&f.context, "restarted-often", &run).await, None);
    }
    let restarted = restart(&f, vec![fake.clone()]).await;
    restarted.retry_projections(Instant::now() + Duration::from_secs(31)).await;

    assert_eq!(turn_end_of(&f.context, "restarted-often", &run).await, Some(TurnStatus::Failed));
    let shown = "the answer could not be shown: artifact content unavailable";
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Failed, Some(shown.to_owned())));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
}

/// An answer whose turn the owner undid while it was being made can never
/// be shown there: the call hands its projection to the retry, which at its
/// first try ends the run without it, failed, with a notice saying why.
#[tokio::test]
async fn an_answer_for_a_turn_undone_meanwhile_ends_its_run_failed() {
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let script = Script { steps: vec![Step::Accept, Step::Pause], ending: Ending::Answer("a review nobody waits for".into()) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let undo = async {
        let attempt = attempt_in(&f, "undone");
        assert!(f.context.runtime.commit_session_undo("undone", &attempt.key.run_id).await.unwrap());
    };
    while_paused(&fake, ask_the_fake(&f, "undone", "review this change"), undo).await.unwrap_err();
    let attempt = attempt_in(&f, "undone");
    let run = attempt.key.run_id.clone();
    assert_eq!(attempt.phase, AttemptPhase::Settled);
    assert_eq!(turn_end_of(&f.context, "undone", &run).await, None);
    let mut watched = f.context.subscribe_presentations();

    f.harness.retry_projections(Instant::now() + Duration::from_secs(31)).await;
    const SHOWN: &str = "the answer could not be shown: original turn withdrawn";
    assert_eq!(turn_end_of(&f.context, "undone", &run).await, Some(TurnStatus::Failed));
    let (answers, status) = answered_in(&f, "undone").await;
    assert_eq!((answers.len(), status), (0, ConversationStatus::Failed));
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Failed, Some(SHOWN.to_owned())));
    assert!(f.harness.ledger().pending_projections().unwrap().is_empty());
    assert_eq!(told_completed(&mut watched, &run), (ConversationStatus::Failed, Some(SHOWN.to_owned())));
}

/// A run given up again after a restart keeps the notice of the first time:
/// the wrap-up of the first was cut off after its notice, and the next start
/// gives the run up for another reason. The second notice is not written,
/// so it cannot conflict with the first; the run record still fails with
/// the last reason, the projection is acknowledged and the turn closes.
#[tokio::test]
async fn a_run_given_up_again_after_a_restart_keeps_its_first_notice() {
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("given-up-twice").await;
    let run = attempt.key.run_id.clone();
    put_back_run_record(&f, &run, record);
    let writer = f.runs.get_run(&run).unwrap().unwrap().context().clone();
    f.harness.ledger().plant_unprojectable_notice(&f.context, &writer, &attempt, "an earlier error").await.unwrap();
    assert!(f.context.runtime.commit_session_undo("given-up-twice", &run).await.unwrap());
    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(turn_end_of(&f.context, "given-up-twice", &run).await, None);

    restarted.retry_projections(Instant::now() + Duration::from_secs(31)).await;
    assert_eq!(turn_end_of(&f.context, "given-up-twice", &run).await, Some(TurnStatus::Failed));
    let shown = "the answer could not be shown: original turn withdrawn";
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Failed, Some(shown.to_owned())));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
    let mut notices = 0;
    let mut cursor = 0;
    loop {
        let page = f.context.history("given-up-twice", cursor, 100).await.unwrap();
        notices += page.entries.iter().filter(|h| h.history.as_ref().is_some_and(|h| h.event_id.ends_with(":unprojectable"))).count();
        match page.next_sequence {
            Some(next) => cursor = next,
            None => break,
        }
    }
    assert_eq!(notices, 1);
}

/// A round's attempt is its round's owner's to project: the walk after a
/// restart still ends its turn with the attempt's outcome, and handed to the
/// projection retry it is left alone, its projection pending for the owner
/// and its run untouched. A chat attempt decided beside it keeps its turn
/// open for the retry, which projects it and ends the turn.
#[tokio::test]
async fn the_projection_retry_leaves_a_rounds_attempt_to_its_owner() {
    use mmdb::context::{TurnMark, TurnStatus};
    use tokio::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let database = Arc::new(mmdb::Database::create(dir.path().join("context")).unwrap());
    let store = Arc::new(RuntimeStore::open(dir.path().join("runtime")).unwrap());
    let context = crate::runtime::context::ContextCoordinator::new(database, store.clone()).unwrap();
    let ledger = AttemptLedger::new(store.shared_state(), Some(Arc::new(FakeGuards::default())));
    let runs = crate::runtime::run::RunEngine::new(store.clone());
    let router = capture_router(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())));
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let features = crate::features::standard_snapshot();
    let drivers = test_drivers(&ledger, router, &features, Vec::new());
    let harness = super::AttemptCoordinator::new(store.clone(), ledger.clone(), drivers, workspace, &features, false, RuntimeMode::FullAccess, String::new());
    harness.restore(&context, None).await.unwrap();
    let decide = |run: &RunContext| {
        let attempt = ledger.dispatch(run, None, decision_builtin(), scope_ws(None, true)).unwrap();
        ledger.accepted(&attempt.key, None).unwrap();
        ledger.finish(&attempt.key, AttemptPhase::Settled, AttemptReport::default()).unwrap().key
    };
    // A round's turn and a chat turn, each with a decided attempt not yet projected.
    let round = round_run("round-run", round_binding());
    let opening = TurnMark::Open { kind: crate::runtime::context::opening_kind(&round) };
    context.append_marked(&round, opening, "round-run:open".into(), mmdb::context::HistoryKind::Notice, serde_json::Value::Null, Vec::new()).await.unwrap();
    let round_key = decide(&round);
    let chat = RunContext::chat("chat-beside", &features);
    let started = runs.begin(chat.clone()).await.unwrap();
    let record = crate::runtime::conversation::ConversationTurnRecord::new("chat-beside", &chat.run_id, RunKind::Chat, "answer me");
    context.begin_turn(chat.clone(), vec![ChatContentPart::text("answer me")], record, None).await.unwrap();
    let chat_key = decide(&chat);
    drop(started);

    context.recover_interrupted(&ledger).await.unwrap();
    assert_eq!(turn_end_of(&context, &round.session_id, &round.run_id).await, Some(TurnStatus::Completed));
    assert_eq!(turn_end_of(&context, "chat-beside", &chat.run_id).await, None);
    harness.retry_projection(&round_key);
    harness.retry_projection(&chat_key);
    harness.retry_projections(Instant::now() + Duration::from_secs(31)).await;

    assert_eq!(turn_end_of(&context, "chat-beside", &chat.run_id).await, Some(TurnStatus::Completed));
    assert_eq!(runs.get_run(&chat.run_id).unwrap().unwrap().status, crate::runtime::run::RunStatus::Completed);
    let pending: Vec<_> = ledger.pending_projections().unwrap().into_iter().map(|a| a.key).collect();
    assert_eq!(pending, [round_key]);
}

/// A decided attempt's turn closes after its projection is acknowledged, so
/// a close that failed leaves the turn open with nothing left to project.
/// The next projection of the attempt still ends the turn and tells the
/// session's watchers, whether it is an observation the owner asks for or
/// the projection retry the failure was handed to.
#[tokio::test]
async fn a_turn_whose_close_failed_after_its_projection_still_ends() {
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let database = Arc::new(mmdb::Database::create(dir.path().join("context")).unwrap());
    let store = Arc::new(RuntimeStore::open(dir.path().join("runtime")).unwrap());
    let context = crate::runtime::context::ContextCoordinator::new(database, store.clone()).unwrap();
    let ledger = AttemptLedger::new(store.shared_state(), None);
    let runs = crate::runtime::run::RunEngine::new(store.clone());
    let router = capture_router(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())));
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let features = crate::features::standard_snapshot();
    let drivers = test_drivers(&ledger, router, &features, Vec::new());
    let harness = super::AttemptCoordinator::new(store.clone(), ledger.clone(), drivers, workspace, &features, false, RuntimeMode::FullAccess, String::new());
    harness.restore(&context, None).await.unwrap();
    for (session, retried) in [("observed-again", false), ("closed-by-retry", true)] {
        let chat = RunContext::chat(session, &features);
        let started = runs.begin(chat.clone()).await.unwrap();
        let record = crate::runtime::conversation::ConversationTurnRecord::new(session, &chat.run_id, RunKind::Chat, "answer me");
        context.begin_turn(chat.clone(), vec![ChatContentPart::text("answer me")], record, None).await.unwrap();
        let attempt = ledger.dispatch(&chat, None, decision_builtin(), scope_ws(None, true)).unwrap();
        ledger.accepted(&attempt.key, None).unwrap();
        let attempt = ledger.finish(&attempt.key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
        drop(started);
        // Projected and acknowledged; the close never came.
        ledger.replay_one(&runs, &context, &attempt).await.unwrap();
        assert!(ledger.pending_projections().unwrap().is_empty());
        assert_eq!(turn_end_of(&context, session, &chat.run_id).await, None);
        let mut watched = context.subscribe_presentations();

        if retried {
            harness.hold_projection(&attempt.key, Some(session));
            harness.retry_projections(Instant::now() + Duration::from_secs(31)).await;
        } else {
            assert_eq!(harness.refresh_observation(&attempt.key).await.unwrap(), AttemptPhase::Settled);
        }
        assert_eq!(turn_end_of(&context, session, &chat.run_id).await, Some(TurnStatus::Completed), "{session}");
        assert_eq!(told_completed(&mut watched, &chat.run_id), (ConversationStatus::Completed, None));
    }
}

/// A harness over fresh stores, restored, with no model to call and
/// nothing in flight.
struct Bare {
    _dir: TempDir,
    store: Arc<RuntimeStore>,
    context: Arc<crate::runtime::context::ContextCoordinator>,
    ledger: AttemptLedger,
    runs: crate::runtime::run::RunEngine,
    harness: Arc<super::AttemptCoordinator>,
    features: FeatureSnapshot,
}

async fn bare_harness() -> Bare {
    let dir = tempfile::tempdir().unwrap();
    let database = Arc::new(mmdb::Database::create(dir.path().join("context")).unwrap());
    let store = Arc::new(RuntimeStore::open(dir.path().join("runtime")).unwrap());
    let context = crate::runtime::context::ContextCoordinator::new(database, store.clone()).unwrap();
    let ledger = AttemptLedger::new(store.shared_state(), None);
    let runs = crate::runtime::run::RunEngine::new(store.clone());
    let router = capture_router(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())));
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let features = crate::features::standard_snapshot();
    let drivers = test_drivers(&ledger, router, &features, Vec::new());
    let harness = super::AttemptCoordinator::new(store.clone(), ledger.clone(), drivers, workspace, &features, false, RuntimeMode::FullAccess, String::new());
    harness.restore(&context, None).await.unwrap();
    Bare { _dir: dir, store, context, ledger, runs, harness, features }
}

/// A chat turn of `session` whose decided attempt its run and its turn
/// already show, completed, while the projection is still pending: the live
/// call completed the run and closed the turn, then the acknowledgement
/// failed. Returns the attempt.
async fn closed_before_its_ack(b: &Bare, session: &str) -> super::ledger::AttemptRecord {
    use crate::runtime::conversation::ConversationStatus;
    let chat = RunContext::chat(session, &b.features);
    let mut run = b.runs.begin(chat.clone()).await.unwrap();
    let record = crate::runtime::conversation::ConversationTurnRecord::new(session, &chat.run_id, RunKind::Chat, "answer me");
    b.context.begin_turn(chat.clone(), vec![ChatContentPart::text("answer me")], record, None).await.unwrap();
    let attempt = b.ledger.dispatch(&chat, None, decision_builtin(), scope_ws(None, true)).unwrap();
    b.ledger.accepted(&attempt.key, None).unwrap();
    let attempt = b.ledger.finish(&attempt.key, AttemptPhase::Settled, AttemptReport::default()).unwrap();
    run.complete().await.unwrap();
    let outcome = crate::runtime::context::turn_outcome(ConversationStatus::Completed, None, None, None).unwrap();
    b.context.close_turn(&chat, outcome, None).await.unwrap();
    assert!(b.ledger.pending_projections().unwrap().iter().any(|a| a.key == attempt.key), "the acknowledgement never came");
    assert_eq!(turn_end_of(&b.context, session, &chat.run_id).await, Some(mmdb::context::TurnStatus::Completed));
    attempt
}

/// A turn that closed with its decided outcome before the projection was
/// acknowledged is held by the projection retry all the same; once its
/// allowed tries failed, the run is not given up. The turn shows how the run
/// ended, so the retry finishes the projection as a replay would, and the
/// run record keeps the outcome rather than failing with "the answer could
/// not be shown". Here the run's record cannot be read through the last try
/// and the first try to give the run up, the next of which comes ten
/// minutes later.
#[tokio::test]
async fn a_run_whose_turn_closed_is_not_failed_when_its_projection_is_given_up() {
    use crate::runtime::run::RunStatus;
    use tokio::time::{Duration, Instant};
    let b = bare_harness().await;
    let attempt = closed_before_its_ack(&b, "closed-first").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let state = b.store.shared_state();
    let record = state.get(RUN_RECORDS, &run).unwrap().unwrap().value;
    let mut unreadable = record.clone();
    unreadable["startedAtTs"] = serde_json::json!("not a time");
    state.put(RUN_RECORDS, &run, unreadable).unwrap();
    for _ in 0..11 {
        b.ledger.projection_failed(&key).unwrap();
    }
    b.harness.retry_projection(&key);

    let at = Instant::now() + Duration::from_secs(31);
    b.harness.retry_projections(at).await;
    assert_eq!(b.ledger.projection_failures(&key).unwrap(), Some(12), "its last allowed try failed");
    assert!(b.ledger.pending_projections().unwrap().iter().any(|a| a.key == key), "and so did giving the run up");
    state.put(RUN_RECORDS, &run, record).unwrap();
    b.harness.retry_projections(at + Duration::from_secs(11 * 60)).await;
    let ended = b.runs.get_run(&run).unwrap().unwrap();
    assert_eq!((ended.status, ended.error), (RunStatus::Completed, None));
    assert!(b.ledger.pending_projections().unwrap().is_empty());
    assert_eq!(turn_end_of(&b.context, "closed-first", &run).await, Some(mmdb::context::TurnStatus::Completed));
}

/// How many notices that a run was given up without its answer `session`'s
/// history holds.
async fn unprojectable_notices(context: &crate::runtime::context::ContextCoordinator, session: &str) -> usize {
    let (mut notices, mut cursor) = (0, 0);
    loop {
        let page = context.history(session, cursor, 100).await.unwrap();
        notices += page.entries.iter().filter(|h| h.history.as_ref().is_some_and(|h| h.event_id.ends_with(":unprojectable"))).count();
        match page.next_sequence {
            Some(next) => cursor = next,
            None => return notices,
        }
    }
}

/// A held answer that can never be saved (its text is lost) holds the
/// session until the owner stops waiting for it: one more try, which does
/// not count, fails, so the turn ends failed without the answer, the reason
/// naming the owner and the error that try failed with, as the caller words
/// it for the owner. The run record fails with the same, nothing is left to
/// project, and the retry lets it go: stopping again, or trying it now,
/// finds nothing held, and a later pass changes nothing.
#[tokio::test]
async fn an_owner_who_stops_waiting_ends_the_turn_without_its_answer() {
    use super::StoppedWaiting;
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("stopped").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    put_back_run_record(&f, &run, record);
    let answer = attempt.report.as_ref().and_then(|r| r.artifact.clone()).expect("the observed answer was kept");
    f.harness.ledger().plant_lost_artifact(&answer).unwrap();
    let restarted = restart(&f, vec![fake.clone()]).await;
    let mut watched = f.context.subscribe_presentations();
    let shown = |error: &str| format!("<{error}>");

    assert_eq!(restarted.stop_waiting(&key, shown).await.unwrap(), Some(StoppedWaiting::GivenUp));
    const SHOWN: &str = "the answer could not be shown: the owner stopped waiting for it (last error: <artifact content unavailable>)";
    assert_eq!(turn_end_of(&f.context, "stopped", &run).await, Some(TurnStatus::Failed));
    let turn = f.context.runtime.get_conversation_turn("stopped", &run).await.unwrap().unwrap();
    assert_eq!((turn.status, turn.error.as_deref()), (ConversationStatus::Failed, Some(SHOWN)));
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Failed, Some(SHOWN.to_owned())));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
    assert_eq!(told_completed(&mut watched, &run), (ConversationStatus::Failed, Some(SHOWN.to_owned())));
    assert_eq!(unprojectable_notices(&f.context, "stopped").await, 1);

    assert_eq!(restarted.stop_waiting(&key, shown).await.unwrap(), None, "nothing is held for it any more");
    assert!(!restarted.hurry_held_projection(&key, Instant::now()));
    restarted.retry_projections(Instant::now() + Duration::from_secs(3600)).await;
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Failed, Some(SHOWN.to_owned())));
}

/// An owner who stops waiting for an answer that can be saved by now (the
/// run's record reads again) keeps it: the try made first saves it, the turn
/// closes completed with it, and nothing is given up.
#[tokio::test]
async fn an_owner_who_stops_waiting_keeps_an_answer_that_can_be_saved_now() {
    use super::StoppedWaiting;
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    let (fake, f, attempt, record) = unprojected_review("saved-after-all").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let restarted = restart(&f, vec![fake.clone()]).await;
    put_back_run_record(&f, &run, record);

    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), Some(StoppedWaiting::Saved));
    assert_eq!(turn_end_of(&f.context, "saved-after-all", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "saved-after-all").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert_eq!(run_record(&f, &run), (crate::runtime::run::RunStatus::Completed, None));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
    assert_eq!(unprojectable_notices(&f.context, "saved-after-all").await, 0);
    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), None);
}

/// The owner cannot give up an outcome whose turn already closed with it
/// (the live call closed the turn, then the acknowledgement failed): the
/// stop says so, finishes the projection, and the run stays completed.
#[tokio::test]
async fn stopping_the_wait_for_a_turn_that_closed_keeps_its_run_completed() {
    use super::StoppedWaiting;
    use crate::runtime::run::RunStatus;
    let b = bare_harness().await;
    let attempt = closed_before_its_ack(&b, "closed-first").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    b.harness.retry_projection(&key);

    assert_eq!(b.harness.stop_waiting(&key, str::to_owned).await.unwrap(), Some(StoppedWaiting::AlreadyShown));
    let ended = b.runs.get_run(&run).unwrap().unwrap();
    assert_eq!((ended.status, ended.error), (RunStatus::Completed, None));
    assert!(b.ledger.pending_projections().unwrap().is_empty());
    assert_eq!(turn_end_of(&b.context, "closed-first", &run).await, Some(mmdb::context::TurnStatus::Completed));
    assert_eq!(unprojectable_notices(&b.context, "closed-first").await, 0);
    assert_eq!(b.harness.stop_waiting(&key, str::to_owned).await.unwrap(), None);
}

/// The owner's stop never runs beside a pass of the projection retry: one
/// issued while a pass is under way waits for it, then gives the run up,
/// and the turn ends once, with one notice. Issued beside a real pass, the
/// same holds whichever goes first: the pass's try fails and leaves the
/// answer held, or the stop already let it go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_wait_during_a_pass_ends_the_turn_once() {
    use super::StoppedWaiting;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    for session in ["mid-pass", "beside-a-pass"] {
        let (fake, f, attempt, record) = unprojected_review(session).await;
        let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
        put_back_run_record(&f, &run, record);
        let answer = attempt.report.as_ref().and_then(|r| r.artifact.clone()).expect("the observed answer was kept");
        f.harness.ledger().plant_lost_artifact(&answer).unwrap();
        let restarted = restart(&f, vec![fake.clone()]).await;
        let stopped = if session == "mid-pass" {
            let pass = restarted.projections.pass().await;
            let stop = tokio::spawn({
                let (harness, key) = (restarted.clone(), key.clone());
                async move { harness.stop_waiting(&key, str::to_owned).await.unwrap() }
            });
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!stop.is_finished(), "the stop waits for the pass under way");
            assert_eq!(turn_end_of(&f.context, session, &run).await, None);
            drop(pass);
            stop.await.unwrap()
        } else {
            let (_, stopped) = tokio::join!(
                restarted.retry_projections(Instant::now() + Duration::from_secs(31)),
                restarted.stop_waiting(&key, str::to_owned),
            );
            stopped.unwrap()
        };
        assert_eq!(stopped, Some(StoppedWaiting::GivenUp), "{session}");
        assert_eq!(turn_end_of(&f.context, session, &run).await, Some(TurnStatus::Failed), "{session}");
        assert_eq!(unprojectable_notices(&f.context, session).await, 1, "{session}");
        let (status, error) = run_record(&f, &run);
        assert_eq!(status, crate::runtime::run::RunStatus::Failed, "{session}");
        assert!(error.is_some_and(|e| e.contains("the owner stopped waiting for it")), "{session}");
        assert!(restarted.ledger().pending_projections().unwrap().is_empty(), "{session}");
    }
}

/// An answer being given up stays given up when the owner stops waiting
/// for it: the stop finishes giving its run up, for the reason it was being
/// given up for, rather than trying the answer again, and the turn ends
/// failed without the answer. Here the owner's first stop could not finish:
/// its try failed (the answer's text is lost) and giving the run up then
/// failed at the turn's close; or neither its try nor giving the run up
/// could read the run's record, which reads again by the second stop, so
/// the answer could be saved by then.
#[tokio::test]
async fn stopping_the_wait_for_an_answer_being_given_up_finishes_giving_it_up() {
    use super::StoppedWaiting;
    use crate::runtime::conversation::ConversationStatus;
    use crate::runtime::run::RunStatus;
    use mmdb::context::TurnStatus;
    for session in ["close-failed", "record-unreadable"] {
        let (fake, f, attempt, record) = unprojected_review(session).await;
        let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
        let restarted = restart(&f, vec![fake.clone()]).await;
        if session == "close-failed" {
            put_back_run_record(&f, &run, record.clone());
            let answer = attempt.report.as_ref().and_then(|r| r.artifact.clone()).expect("the observed answer was kept");
            f.harness.ledger().plant_lost_artifact(&answer).unwrap();
            f.context.fail_next_closes(1);
        } else {
            let mut unreadable = record.clone();
            unreadable["startedAtTs"] = serde_json::json!("not a time");
            put_back_run_record(&f, &run, unreadable);
        }
        restarted.stop_waiting(&key, str::to_owned).await.expect_err("the run could not be given up");
        assert_eq!(turn_end_of(&f.context, session, &run).await, None, "{session}");
        if session == "record-unreadable" {
            put_back_run_record(&f, &run, record);
        }

        assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), Some(StoppedWaiting::GivenUp), "{session}");
        assert_eq!(turn_end_of(&f.context, session, &run).await, Some(TurnStatus::Failed), "{session}");
        assert_eq!(answered_in(&f, session).await, (Vec::new(), ConversationStatus::Failed), "{session}");
        let (status, error) = run_record(&f, &run);
        assert_eq!(status, RunStatus::Failed, "{session}");
        assert!(error.is_some_and(|e| e.contains("the owner stopped waiting for it")), "{session}");
        assert!(restarted.ledger().pending_projections().unwrap().is_empty(), "{session}");
        assert_eq!(unprojectable_notices(&f.context, session).await, 1, "{session}");
        assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), None, "{session}");
    }
}

/// An owner who stops waiting for an answer that the stop's own try saves
/// keeps it, though the turn's close then fails: nothing is given up, the
/// close is tried again, and the turn closes completed with the answer.
#[tokio::test]
async fn an_owner_who_stops_waiting_keeps_an_answer_whose_close_failed() {
    use super::StoppedWaiting;
    use crate::runtime::conversation::ConversationStatus;
    use crate::runtime::run::RunStatus;
    use mmdb::context::TurnStatus;
    let (fake, f, attempt, record) = unprojected_review("closed-late").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let restarted = restart(&f, vec![fake.clone()]).await;
    put_back_run_record(&f, &run, record);
    f.context.fail_next_closes(1);

    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), Some(StoppedWaiting::Saved));
    assert_eq!(turn_end_of(&f.context, "closed-late", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "closed-late").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert_eq!(run_record(&f, &run), (RunStatus::Completed, None));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
    assert_eq!(unprojectable_notices(&f.context, "closed-late").await, 0);
    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), None);
}

/// An owner who stops waiting for an answer that the stop's own try saves
/// gets the error when the turn's close then fails, and fails again when
/// tried once more: the turn stays open, nothing is given up, the run keeps
/// its answer, and the hold stays projecting, its close the retry's, which
/// the owner may still hurry. Stopping again closes the turn, saved.
#[tokio::test]
async fn an_owner_whose_stop_cannot_close_a_saved_answers_turn_may_stop_again() {
    use super::StoppedWaiting;
    use crate::runtime::conversation::ConversationStatus;
    use crate::runtime::run::RunStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::Instant;
    let (fake, f, attempt, record) = unprojected_review("closed-later").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let restarted = restart(&f, vec![fake.clone()]).await;
    put_back_run_record(&f, &run, record);
    // The try's own close fails, and so does the close tried again.
    f.context.fail_next_closes(2);

    restarted.stop_waiting(&key, str::to_owned).await.expect_err("the turn could not be closed");
    assert_eq!(turn_end_of(&f.context, "closed-later", &run).await, None, "the turn stays open");
    assert!(restarted.ledger().pending_projections().unwrap().is_empty(), "the answer was saved");
    assert_eq!(run_record(&f, &run), (RunStatus::Completed, None));
    assert!(restarted.hurry_held_projection(&key, Instant::now()), "its close is still held");
    assert!(!restarted.awaited_projection(&run).expect("named once hurried").abandoning, "nothing is being given up");

    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), Some(StoppedWaiting::Saved));
    assert_eq!(turn_end_of(&f.context, "closed-later", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "closed-later").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert_eq!(unprojectable_notices(&f.context, "closed-later").await, 0);
    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), None);
}

/// An answer that the last try the retry allows saves, though the turn's
/// close then fails, is not given up: only the close is left, which the
/// retry goes on trying, and the owner who stops waiting finds the answer
/// saved. The turn closes completed with it.
#[tokio::test]
async fn an_answer_saved_by_the_last_allowed_try_is_not_given_up() {
    use super::StoppedWaiting;
    use crate::runtime::conversation::ConversationStatus;
    use crate::runtime::run::RunStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("last-try").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    // The next start's replay fails too, leaving one allowed try.
    let ledger = f.harness.ledger();
    while ledger.projection_failures(&key).unwrap().expect("the projection is pending") < 10 {
        ledger.projection_failed(&key).unwrap();
    }
    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(restarted.ledger().projection_failures(&key).unwrap(), Some(11));
    put_back_run_record(&f, &run, record);
    // The last try's close fails, and so would a close that gave the run up.
    f.context.fail_next_closes(2);

    restarted.retry_projections(Instant::now() + Duration::from_secs(31)).await;
    assert_eq!(turn_end_of(&f.context, "last-try", &run).await, None, "the close failed");
    assert!(restarted.ledger().pending_projections().unwrap().is_empty(), "the answer was saved");
    assert!(restarted.hurry_projection(&run, Instant::now()), "its close is still held");
    assert!(!restarted.awaited_projection(&run).expect("named once hurried").abandoning, "nothing is being given up");
    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), Some(StoppedWaiting::Saved));
    assert_eq!(turn_end_of(&f.context, "last-try", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "last-try").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert_eq!(run_record(&f, &run), (RunStatus::Completed, None));
    assert_eq!(unprojectable_notices(&f.context, "last-try").await, 0);
}

/// A saved answer whose turn's close keeps failing counts no more failed
/// tries: once a try got past the acknowledgement, only the close is left,
/// which saves nothing, so the hold never reads as more tries failing than
/// are allowed (before, the card and `miumiu chat` said "13 of 12 tries
/// failed" of an answer already in the conversation). Here the last
/// allowed try saves the answer and its close fails, and so does the close
/// tried on schedule ten minutes later; the owner who stops waiting finds
/// the answer saved.
#[tokio::test]
async fn a_saved_answer_whose_close_keeps_failing_counts_no_more_tries() {
    use super::StoppedWaiting;
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("closing").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    // The next start's replay fails too, leaving one allowed try.
    let ledger = f.harness.ledger();
    while ledger.projection_failures(&key).unwrap().expect("the projection is pending") < 10 {
        ledger.projection_failed(&key).unwrap();
    }
    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(restarted.ledger().projection_failures(&key).unwrap(), Some(11));
    put_back_run_record(&f, &run, record);
    // The last try's close fails, the next close too, and the owner's try.
    f.context.fail_next_closes(3);

    let last = Instant::now() + Duration::from_secs(31);
    restarted.retry_projections(last).await;
    assert!(restarted.ledger().pending_projections().unwrap().is_empty(), "the answer was saved");
    assert!(restarted.hurry_projection(&run, last), "its close is still held");
    let held = restarted.awaited_projection(&run).expect("named once hurried");
    assert_eq!((held.failed, held.allowed, held.abandoning), (11, 12, false), "the try that saved it did not count");

    restarted.retry_projections(last + Duration::from_secs(10 * 60 + 1)).await;
    assert_eq!(turn_end_of(&f.context, "closing", &run).await, None, "the close failed again");
    let held = restarted.awaited_projection(&run).expect("its close is still held");
    assert_eq!((held.failed, held.abandoning), (11, false), "nor did the close on schedule");

    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), Some(StoppedWaiting::Saved));
    assert_eq!(turn_end_of(&f.context, "closing", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "closing").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
}

/// A saved answer whose turn's close keeps failing is closed again on a
/// schedule that backs off, though its failed closes count for nothing:
/// each doubles the wait from where the counted tries left it, as each
/// counted try does. Before, the close was tried again at the wait the
/// counted tries had reached for as long as it failed: every 30 s for a
/// live call's hold, which counts none. Here one try counted (the last
/// start's replay), so the wait goes 2 minutes, then 4, and the hold never
/// reads as more tries failing or as being given up.
#[tokio::test]
async fn a_saved_answers_close_that_keeps_failing_waits_longer_each_time() {
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("closing-later").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(restarted.ledger().projection_failures(&key).unwrap(), Some(1), "the start's replay failed");
    put_back_run_record(&f, &run, record);
    // Named from now on; hurried only now, so every try below is on schedule.
    assert!(restarted.hurry_projection(&run, Instant::now()));
    let held = |restarted: &super::AttemptCoordinator| {
        let held = restarted.awaited_projection(&run).expect("its close is still held");
        (held.failed, held.abandoning)
    };
    f.context.fail_next_closes(2);

    let saved = Instant::now() + Duration::from_secs(31);
    restarted.retry_projections(saved).await;
    assert!(restarted.ledger().pending_projections().unwrap().is_empty(), "the answer was saved");
    assert_eq!(held(&restarted), (1, false), "the try that saved it did not count");
    let closed_again = saved + Duration::from_secs(2 * 60);
    restarted.retry_projections(closed_again - Duration::from_secs(1)).await;
    restarted.retry_projections(closed_again).await;
    assert_eq!(turn_end_of(&f.context, "closing-later", &run).await, None, "the close failed again");
    assert_eq!(held(&restarted), (1, false), "nor did the close");

    let closed = closed_again + Duration::from_secs(4 * 60);
    restarted.retry_projections(closed - Duration::from_secs(1)).await;
    assert_eq!(turn_end_of(&f.context, "closing-later", &run).await, None, "the wait doubled again");
    restarted.retry_projections(closed).await;
    assert_eq!(turn_end_of(&f.context, "closing-later", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "closing-later").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
    assert!(restarted.awaited_projection(&run).is_none(), "the retry let it go");
}

/// A projection whose try on schedule fails while the ledger cannot say
/// whether its outcome is still owed is kept, not counted and not given
/// up, and tried again at a wait that still doubles: before, it was tried
/// at the wait the counted tries had reached for as long as the ledger
/// could not be read. Once the ledger reads again, the next try projects
/// the answer.
#[tokio::test]
async fn a_projection_whose_ledger_cannot_be_read_waits_longer_each_time() {
    use crate::runtime::conversation::ConversationStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::{Duration, Instant};
    let (fake, f, attempt, record) = unprojected_review("unread").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let restarted = restart(&f, vec![fake.clone()]).await;
    assert_eq!(restarted.ledger().projection_failures(&key).unwrap(), Some(1), "the start's replay failed");
    put_back_run_record(&f, &run, record);
    assert!(restarted.hurry_projection(&run, Instant::now()));
    let head = restarted.ledger().plant_run_head(&run, serde_json::json!("not a head")).unwrap();

    let unread = Instant::now() + Duration::from_secs(31);
    restarted.retry_projections(unread).await;
    let held = restarted.awaited_projection(&run).expect("it is still held");
    assert_eq!((held.failed, held.abandoning), (1, false), "a try the ledger cannot place does not count");
    restarted.ledger().plant_run_head(&run, head).unwrap();
    assert_eq!(restarted.ledger().projection_failures(&key).unwrap(), Some(1));

    let next = unread + Duration::from_secs(2 * 60);
    restarted.retry_projections(next - Duration::from_secs(1)).await;
    assert_eq!(turn_end_of(&f.context, "unread", &run).await, None, "the wait doubled");
    restarted.retry_projections(next).await;
    assert_eq!(turn_end_of(&f.context, "unread", &run).await, Some(TurnStatus::Completed));
    assert_eq!(answered_in(&f, "unread").await, (vec!["the recovered review".to_owned()], ConversationStatus::Completed));
}

/// An observation the owner asks for (`miumiu harness observe`) leaves an
/// outcome the projection retry holds to the retry, hurried, rather than
/// projecting it beside the hold. Here the retry is giving the run up: the
/// owner stopped waiting, and giving the run up failed, its record
/// unreadable. By the observation the record reads again, and the turn's
/// next close fails. Before, the observation wrote the answer in and
/// acknowledged it, the close failed, and the hold, still being given up
/// with nothing left owed, would have answered the owner's next stop
/// "given up" while closing the turn with the answer. Now the observation
/// projects nothing, and the hurried retry gives the run up: the turn ends
/// failed without the answer, for the owner's stop.
#[tokio::test]
async fn an_observation_leaves_a_held_outcome_to_the_projection_retry() {
    use crate::runtime::conversation::ConversationStatus;
    use crate::runtime::run::RunStatus;
    use mmdb::context::TurnStatus;
    use tokio::time::Instant;
    let (fake, f, attempt, record) = unprojected_review("observed-held").await;
    let (key, run) = (attempt.key.clone(), attempt.key.run_id.clone());
    let restarted = restart(&f, vec![fake.clone()]).await;
    let mut unreadable = record.clone();
    unreadable["startedAtTs"] = serde_json::json!("not a time");
    put_back_run_record(&f, &run, unreadable);
    restarted.stop_waiting(&key, str::to_owned).await.expect_err("the run could not be given up");
    put_back_run_record(&f, &run, record);
    f.context.fail_next_closes(1);

    assert_eq!(restarted.refresh_observation(&key).await.unwrap(), AttemptPhase::Settled);
    assert_eq!(turn_end_of(&f.context, "observed-held", &run).await, None);
    assert!(answered_in(&f, "observed-held").await.0.is_empty(), "the observation projected nothing");
    assert!(restarted.ledger().pending_projections().unwrap().iter().any(|a| a.key == key), "the run is still owed its outcome");
    assert!(restarted.hurry_projection(&run, Instant::now()));
    assert!(restarted.awaited_projection(&run).expect("named once hurried").abandoning, "still being given up");
    f.context.fail_next_closes(0);

    restarted.retry_projections(Instant::now()).await;
    assert_eq!(turn_end_of(&f.context, "observed-held", &run).await, Some(TurnStatus::Failed));
    assert_eq!(answered_in(&f, "observed-held").await, (Vec::new(), ConversationStatus::Failed));
    let (status, error) = run_record(&f, &run);
    assert_eq!(status, RunStatus::Failed);
    assert!(error.is_some_and(|e| e.contains("the owner stopped waiting for it")));
    assert!(restarted.ledger().pending_projections().unwrap().is_empty());
    assert_eq!(unprojectable_notices(&f.context, "observed-held").await, 1);
    assert_eq!(restarted.stop_waiting(&key, str::to_owned).await.unwrap(), None, "the retry let it go");
}

/// The owner hands a turn from a driver outside the daemon to the builtin:
/// the driver's stop is cancelled, and the builtin answers in a second
/// attempt whose model sees the handoff record and that starts from what the
/// driver reported it spent.
#[tokio::test]
async fn a_handoff_moves_a_turn_from_a_driver_outside_the_daemon_to_the_builtin() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const REASON: &str = "the owner moved the review to the builtin";
    let steps = vec![Step::Accept, Step::Usage { input_tokens: 30, output_tokens: 20 }, Step::Pause, Step::AwaitStop];
    let script = Script { steps, ending: Ending::Outcome(DriverOutcome::Cancelled) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("the builtin's review"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = sessions_with_fake(&fake, model.clone()).await;
    let hand_off = async {
        let attempt = attempt_in(&f, "handed");
        let action = ControlAction::Handoff { profile_id: "builtin".into(), reason: REASON.into() };
        let receipt = f.harness.control(&attempt.key, &control(&attempt, "hand-to-builtin", action)).await.unwrap();
        assert_eq!(receipt.status, ControlStatus::Accepted);
    };
    while_paused(&fake, ask_the_fake(&f, "handed", "review this change"), hand_off).await.unwrap();

    let last = attempt_in(&f, "handed");
    assert_eq!((last.key.fence, last.decision.selected.as_deref(), last.phase), (2, Some("builtin"), AttemptPhase::Settled));
    // Each attempt's dispatch fixed what a restart may find of it and whether
    // a daemon meter counted it; the builtin inherited the fake's plan.
    use super::ledger::{AttemptEffects, RestartPolicy};
    let first = f.harness.ledger().attempt(last.previous.as_ref().unwrap()).unwrap().unwrap();
    let fixed = |a: &super::ledger::AttemptRecord| (a.scope.restart, a.scope.unmetered, a.scope.mode.interaction);
    assert_eq!(fixed(&first), (RestartPolicy { in_process: false, observable: true, effects: AttemptEffects::ReadOnly }, true, InteractionMode::Plan));
    assert_eq!(fixed(&last), (RestartPolicy { in_process: true, observable: false, effects: AttemptEffects::ReadOnly }, false, InteractionMode::Plan));
    // No daemon meter counted the fake's calls, so the builtin inherits an
    // unknown call count; the tokens the fake reported count.
    assert_eq!((last.scope.prior.calls, last.scope.prior.tokens), (None, Some(50)));
    assert!(fake.runs.lock().unwrap()[0].stopped);
    let sent = serde_json::to_string(&model.requests()).unwrap();
    assert!(sent.contains(REASON), "{sent}");
    assert_eq!(answered_in(&f, "handed").await.0, ["the builtin's review"]);
}

/// Chat handoffs use the live workspace, including uncommitted edits.
#[tokio::test]
async fn a_builtin_taking_over_a_review_reads_the_checkout_as_it_is_now() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let script = Script { steps: vec![Step::Accept, Step::Pause, Step::AwaitStop], ending: Ending::Outcome(DriverOutcome::Cancelled) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("read-it", "read", serde_json::json!({"path": "value.txt"})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("read it"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = sessions_with_fake(&fake, model.clone()).await;
    let checkout = committed_checkout(&f);
    std::fs::write(checkout.join("value.txt"), "edited text\n").unwrap();
    let (agent, prepared) = fake_turn(&f, "taken-over", "review this change", Some(&checkout)).await;
    let hand_off = async {
        // The pump records the fake's acceptance on its own time; a handoff
        // preflighted before that sees the run's cursor move.
        let attempt = loop {
            let attempt = attempt_in(&f, "taken-over");
            if attempt.acknowledged {
                break attempt;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        let action = ControlAction::Handoff { profile_id: "builtin".into(), reason: "the owner moved the review".into() };
        let receipt = f.harness.control(&attempt.key, &control(&attempt, "take-over", action)).await.unwrap();
        assert_eq!(receipt.status, ControlStatus::Accepted);
    };
    let turn = agent.run_test_prepared(prepared, vec![ChatContentPart::text("review this change")]);
    while_paused(&fake, turn, hand_off).await.unwrap();

    let last = attempt_in(&f, "taken-over");
    let first = f.harness.ledger().attempt(last.previous.as_ref().unwrap()).unwrap().unwrap();
    assert_eq!((first.decision.selected.as_deref(), first.scope.checkout_revision.as_deref()), (Some("fake"), None));
    assert_eq!((last.decision.selected.as_deref(), last.phase, last.scope.checkout_revision.as_deref()), (Some("builtin"), AttemptPhase::Settled, None));
    assert_eq!(last.scope.mode.interaction, InteractionMode::Plan);
    let read = serde_json::to_string(&model.requests()[1].messages).unwrap();
    assert!(read.contains("edited text") && !read.contains("pinned text"), "{read}");
}

/// A plan chat turn on a directory it names reads it through the jail's own
/// read tools, Git checkout or not.
#[tokio::test]
async fn a_plan_turn_reads_a_directory_it_names() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const ASKED: &str = "what do the notes say?";
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("read-notes", "read", serde_json::json!({"path": "todo.txt"})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("they say to water the plants"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let notes = f._dir.path().join("workspace/notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("todo.txt"), "water the plants\n").unwrap();
    let session = f.sessions.try_create_session("reading").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_harness(HarnessSelection { interaction_mode: Some(InteractionMode::Plan), workspace: Some("notes".into()), ..Default::default() });
    session.run_test_prepared(prepared, parts).await.unwrap();

    let attempt = f.harness.ledger().current(&f.runs.list_runs(1).unwrap()[0].run_id).unwrap().unwrap();
    assert_eq!((attempt.decision.selected.as_deref(), attempt.phase, attempt.scope.checkout_revision.as_deref()), (Some("builtin"), AttemptPhase::Settled, None));
    let read = serde_json::to_string(&model.requests()[1].messages).unwrap();
    assert!(read.contains("water the plants"), "{read}");
}

/// Withdraws the owner's message `unrelated` of another session, which moves
/// the global availability epoch: a step the fake takes, or a test's own.
fn withdraw(context: &crate::runtime::context::ContextCoordinator, unrelated: &crate::runtime::context::ContextTurn) -> impl FnOnce() + Send + 'static {
    let (database, access, pin) = (context.database.clone(), context.access(None, mmdb::Actor::User), unrelated.user.pin.clone());
    move || {
        database.context(access).unwrap().retract(mmdb::OperationId::new(), pin).unwrap();
    }
}

/// A turn in a session of its own, whose message a test may withdraw.
async fn unrelated_turn(f: &ChatSessions) -> Arc<crate::runtime::context::ContextTurn> {
    let unrelated = RunContext::chat("unrelated", &crate::features::standard_snapshot());
    let record = crate::runtime::conversation::ConversationTurnRecord::new("unrelated", &unrelated.run_id, RunKind::Chat, "unrelated");
    f.context.begin_turn(unrelated, vec![ChatContentPart::text("unrelated")], record, None).await.unwrap()
}

/// The host stops a driver it disclosed a package to as soon as the
/// disclosure loses its authority, without waiting for its answer.
#[tokio::test]
async fn a_disclosure_that_changed_stops_the_driver_it_was_given_to() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let fake = Arc::new(FakeDriver::new("fake", []));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let unrelated = unrelated_turn(&f).await;
    let steps = vec![Step::Accept, Step::Act(Box::new(withdraw(&f.context, &unrelated))), Step::AwaitStop];
    fake.push(Script { steps, ending: Ending::Outcome(DriverOutcome::Cancelled) });
    tokio::time::timeout(std::time::Duration::from_secs(30), ask_the_fake(&f, "watched", "review this change"))
        .await
        .expect("the host stops the driver")
        .unwrap_err();

    let attempt = attempt_in(&f, "watched");
    assert_eq!((attempt.phase, attempt.report.unwrap().error.as_deref()), (AttemptPhase::Cancelled, Some("cancelled by driver")));
    assert!(fake.runs.lock().unwrap()[0].stopped);
}

fn committed_checkout(f: &ChatSessions) -> std::path::PathBuf {
    use crate::tools::pinned_checkout::tests::git;
    let repo = f._dir.path().canonicalize().unwrap().join("workspace/checkout");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("value.txt"), "pinned text\n").unwrap();
    git(&repo, &["add", "value.txt"]);
    git(&repo, &["commit", "-qm", "base"]);
    repo
}

/// What a driver outside the daemon reports of its answer while it runs
/// reaches the turn as a live preview, which the host also gives whoever
/// reads the running attempt; the preview goes once the attempt settles.
#[tokio::test]
async fn a_draft_reaches_the_turn_while_its_attempt_runs() {
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::agent::types::AgentEvent;
    let script = Script { steps: vec![Step::Accept, Step::Draft("half a review".into()), Step::Pause], ending: Ending::Answer("the whole review".into()) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let (agent, prepared) = fake_turn(&f, "drafted", "review this change", None).await;
    let (run_id, mut events) = (prepared.run_context().run_id.clone(), prepared.subscribe());
    let previewed = async {
        let draft = async {
            loop {
                if let AgentEvent::HarnessDraft { draft } = events.recv().await.unwrap() {
                    break draft;
                }
            }
        };
        let draft = tokio::time::timeout(std::time::Duration::from_secs(10), draft).await.expect("the host previews the draft");
        let snapshot = f.harness.ledger().snapshot(&run_id).unwrap().unwrap();
        let attempt = snapshot.current.as_ref().unwrap();
        assert_eq!((&draft.key, draft.text.as_str(), attempt.phase), (&attempt.key, "half a review", AttemptPhase::Running));
        let read = f.harness.current_draft(&snapshot).expect("a reader of the running attempt sees its draft");
        assert_eq!((read.key, read.text), (draft.key, draft.text));
    };
    while_paused(&fake, agent.run_test_prepared(prepared, vec![ChatContentPart::text("review this change")]), previewed).await.unwrap();

    assert_eq!(answered_in(&f, "drafted").await.0, ["the whole review"]);
    let snapshot = f.harness.ledger().snapshot(&run_id).unwrap().unwrap();
    assert!(f.harness.current_draft(&snapshot).is_none());
}

/// Answers from `script` once the test lets the first request go on.
struct HeldUntilReleased {
    script: crate::llm::providers::mock::MockModel,
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl miumiu_contracts::model::ModelClient for HeldUntilReleased {
    fn model_id(&self) -> &str {
        self.script.model_id()
    }

    async fn complete(&self, request: miumiu_contracts::model::ModelRequest) -> Result<miumiu_contracts::model::ModelResponse, miumiu_contracts::model::ModelError> {
        self.script.complete(request).await
    }

    async fn stream(&self, request: miumiu_contracts::model::ModelRequest) -> Result<miumiu_contracts::model::ModelStream, miumiu_contracts::model::ModelError> {
        self.reached.notify_one();
        self.release.notified().await;
        self.script.stream(request).await
    }
}

/// A builtin attempt reads its session through guards of its own, so a
/// source withdrawn elsewhere while it runs does not stop it: it settles
/// with its answer after the host checked it several times.
#[tokio::test]
async fn a_builtin_attempt_runs_on_when_a_source_elsewhere_is_withdrawn() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let script = MockModel::from_stream_turns([vec![MockStreamEvent::text("the builtin's answer"), MockStreamEvent::final_response_with_default_usage()]]);
    let model = Arc::new(HeldUntilReleased { script, reached: Default::default(), release: Default::default() });
    let f = chat_sessions(model.clone()).await;
    let unrelated = unrelated_turn(&f).await;
    let session = f.sessions.try_create_session("steady").await.unwrap();
    let withdraw_meanwhile = async {
        model.reached.notified().await;
        withdraw(&f.context, &unrelated)();
        // Long enough for the host to check the attempt a few times.
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        model.release.notify_one();
    };
    let both = async { tokio::join!(Box::pin(session.run_test_turn("where do I live?")), withdraw_meanwhile) };
    let (turn, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), Box::pin(both)).await.expect("the turn ends");
    turn.unwrap();

    let attempt = attempt_in(&f, "steady");
    assert_eq!((attempt.decision.selected.as_deref(), attempt.phase), (Some("builtin"), AttemptPhase::Settled));
    assert_eq!(answered_in(&f, "steady").await.0, ["the builtin's answer"]);
}

/// A child call of an attempt at `mode` in the chat session `parent`, with
/// the key `key`, asking `selection`: the test's parent run made no attempt,
/// so it holds no lease the child would wait for.
fn child_call(f: &ChatSessions, parent: &RunContext, mode: EffectiveMode, key: &str, selection: HarnessSelection) -> crate::runtime::agent_call::AgentCall<'static> {
    use crate::runtime::agent_call::{AgentCall, CallParent, CallSession, ChildRequest};
    AgentCall {
        session: CallSession::Child(ChildRequest {
            key: key.into(),
            parent: CallParent {
                run: parent.clone(),
                attempt: None,
                mode,
                features: Arc::new(crate::features::standard_snapshot()),
                workspace: Some(f._dir.path().join("workspace")),
                budget: Default::default(),
                stop: Default::default(),
                round: None,
            },
            instructions: "Answer the one task.".into(),
            sources: Vec::new(),
        }),
        selection,
        task: vec![ChatContentPart::text("look it up")],
        round: None,
    }
}

fn at(runtime: RuntimeMode, interaction: InteractionMode) -> EffectiveMode {
    EffectiveMode { runtime, interaction, requested: None, fallback: false }
}

/// A child call runs in a session of its own, named by its parent's run and
/// its key: under its instructions, as a subagent run under its parent's run
/// whose turn closes when it ends. The session is not listed, cannot be
/// opened as a chat and takes no place in the pool, and its approvals go to
/// its parent's session. Made again with the same key, the call comes back
/// with what the first one left, without asking the model again.
#[tokio::test]
async fn a_child_call_runs_once_in_a_session_of_its_own() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::agent_call::{AgentCallOutcome, CallStatus};
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("the child's answer"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let parent = RunContext::chat("parent", &crate::features::standard_snapshot());
    let mode = at(RuntimeMode::FullAccess, InteractionMode::Default);
    let first = f.sessions.run_agent_call(child_call(&f, &parent, mode, "call-1", HarnessSelection::default())).await.unwrap();

    let child = miumiu_contracts::harness::ChildCall::of(&parent.run_id, "call-1");
    let spend = super::ledger::Spend { calls: Some(1), tokens: Some(0) };
    let answered = AgentCallOutcome { session: child.session.clone(), run: child.run.clone(), status: CallStatus::Completed, text: Some("the child's answer".into()), spend, completed_effects: 0, refused: None };
    assert_eq!(first, answered);
    let requests = model.requests();
    assert_eq!((requests.len(), requests[0].system.as_deref()), (1, Some("Answer the one task.")));
    let record = f.runs.get_run(&child.run).unwrap().unwrap();
    assert_eq!((record.session_id.as_str(), record.parent_run_id.as_deref(), record.kind), (child.session.as_str(), Some(parent.run_id.as_str()), RunKind::Subagent));
    assert_eq!(turn_end_of(&f.context, &child.session, &child.run).await, Some(mmdb::context::TurnStatus::Completed));
    let store = &f.context.runtime;
    assert!(store.list_chat_sessions(16).await.unwrap().iter().all(|s| s.session_id != child.session));
    assert!(f.sessions.open_session(&child.session).await.unwrap().is_none());
    assert_eq!(f.sessions.session_count().await, 0);
    assert_eq!(store.root_session(&child.session), "parent");

    let again = f.sessions.run_agent_call(child_call(&f, &parent, mode, "call-1", HarnessSelection::default())).await.unwrap();
    assert_eq!(again, answered);
    assert_eq!(model.requests().len(), 1, "the call made again does not run again");
}

/// What the owner accepts for the session on a child call's request is kept
/// under the root session the request was shown in, also for a call no
/// attempt makes: its attempt carries the root its session hangs under,
/// not a chain of parent attempts it lacks.
#[tokio::test]
async fn a_child_keeps_its_acceptance_for_the_session_under_its_root_session() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::agent_call::CallStatus;
    let write = serde_json::json!({"path": "child.txt", "content": "from the child"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("child-write", "write", write), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("written"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model)).await;
    let parent = RunContext::chat("parent", &crate::features::standard_snapshot());
    let mode = at(RuntimeMode::ApprovalRequired, InteractionMode::Default);
    let call = Box::pin(f.sessions.run_agent_call(child_call(&f, &parent, mode, "call-1", HarnessSelection::default())));
    let accept = async {
        let (attempt, pending) = pending_approval(&f).await;
        assert_eq!(decide(&f, &attempt, &pending, ApprovalDecision::AcceptForSession).await, ControlStatus::Accepted);
        pending.subject
    };
    let within = std::time::Duration::from_secs(30);
    let (outcome, subject) = tokio::time::timeout(within, async { tokio::join!(call, accept) }).await.expect("the child writes once accepted");
    let outcome = outcome.unwrap();

    assert_eq!((outcome.status, outcome.text.as_deref()), (CallStatus::Completed, Some("written")));
    let ledger = f.harness.ledger();
    let child = ledger.current(&outcome.run).unwrap().unwrap();
    assert_eq!((child.scope.parent.as_ref(), child.root_session()), (None, "parent"));
    assert!(ledger.session_consents("parent", &subject).unwrap());
    assert!(!ledger.session_consents(&outcome.session, &subject).unwrap());
}

/// A child call runs within its parent's mode: one that asks for a wider
/// mode is refused before it runs, and one that asks for none runs at its
/// parent's mode, not at the builtin's full-access default.
#[tokio::test]
async fn a_child_call_runs_within_its_parents_mode() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::agent_call::CallStatus;
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("within"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let parent = RunContext::chat("careful", &crate::features::standard_snapshot());
    let mode = at(RuntimeMode::ApprovalRequired, InteractionMode::Default);

    let wider = HarnessSelection { fixed: Some("builtin".into()), runtime_mode: Some(RuntimeMode::FullAccess), ..Default::default() };
    let refused = f.sessions.run_agent_call(child_call(&f, &parent, mode, "wider", wider)).await.unwrap();
    assert_eq!(refused.status, CallStatus::Failed);
    assert!(refused.text.as_deref().is_some_and(|text| text.contains("mode_refused")), "{:?}", refused.text);
    assert!(model.requests().is_empty(), "a refused child never reaches the model");

    let lowered = f.sessions.run_agent_call(child_call(&f, &parent, mode, "default", HarnessSelection::default())).await.unwrap();
    assert_eq!((lowered.status, lowered.text.as_deref()), (CallStatus::Completed, Some("within")));
    let attempt = f.harness.ledger().current(&lowered.run).unwrap().unwrap();
    assert_eq!(attempt.scope.mode, at(RuntimeMode::ApprovalRequired, InteractionMode::Default));
}

#[tokio::test]
async fn runtime_profile_delegate_runs_without_work() {
    use crate::features::{ORCHESTRATION_DELEGATE, WORKSPACE_READ};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};

    let features = crate::features::standard_snapshot()
        .attenuate("reader", &[WORKSPACE_READ, ORCHESTRATION_DELEGATE])
        .unwrap();
    let task = serde_json::json!({"task": "read the plan", "plan": true});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("delegate-call", "delegate", task), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("child answer"), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("done"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions_with(Arc::new(model.clone()), Vec::new(), Default::default(), features.clone()).await;
    let _delegate = register_delegate(&f);
    let (parent, ended) = ask_in(&f, "reader", "delegate this", HarnessSelection::default()).await;
    ended.unwrap();

    assert_eq!(f.runs.get_run(&parent).unwrap().unwrap().feature_digest, features.digest);
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].tools.iter().any(|tool| tool.name == "delegate"));
    assert!(requests[1].tools.iter().any(|tool| tool.name == "read"));
    assert!(requests[1].tools.iter().all(|tool| tool.name != "delegate"));
    let result = &last_tool_result(&requests[2])["result"];
    assert_eq!(result["status"], "completed");
    assert_eq!(result["output"], "child answer");
    let child = f.runs.get_run(result["childRunId"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!(child.parent_run_id.as_deref(), Some(parent.as_str()));
    assert_eq!(child.feature_digest, features.attenuate("child", &[WORKSPACE_READ]).unwrap().digest);
    let attempt = f.harness.ledger().current(&child.run_id).unwrap().unwrap();
    assert_eq!((attempt.phase, attempt.scope.mode.interaction), (AttemptPhase::Settled, InteractionMode::Plan));
}

/// A refused delegate call comes back to the parent without dispatching
/// a child attempt, whether the choice of driver was fixed or automatic.
#[tokio::test]
async fn delegate_reports_routing_refusals_without_running_the_child() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use miumiu_contracts::harness::{MODE_REFUSED, UNKNOWN_PROFILE};
    use serde_json::json;

    for (task, reason) in [
        (json!({"task": "read it", "harness": "nowhere"}), UNKNOWN_PROFILE),
        (json!({"task": "read it", "runtimeMode": "full-access"}), MODE_REFUSED),
        (json!({"task": "read it", "runtimeMode": "full-access", "harness": "builtin"}), MODE_REFUSED),
    ] {
        let model = MockModel::from_stream_turns([
            vec![MockStreamEvent::tool_call("delegate-call", "delegate", task), MockStreamEvent::final_response_with_default_usage()],
            vec![MockStreamEvent::text("could not delegate"), MockStreamEvent::final_response_with_default_usage()],
        ]);
        let f = chat_sessions(Arc::new(model.clone())).await;
        let _delegate = register_delegate(&f);
        let selection = HarnessSelection { runtime_mode: Some(RuntimeMode::AutoAcceptEdits), ..Default::default() };
        let (_, ended) = ask_in(&f, "refused", "delegate this", selection).await;
        ended.unwrap();

        let requests = model.requests();
        assert_eq!(requests.len(), 2, "only the parent reached the model");
        let result = &last_tool_result(&requests[1])["result"];
        assert_eq!(result["status"], "failed");
        assert!(result["output"].as_str().unwrap().contains(reason), "{result}");
        let child = result["childRunId"].as_str().unwrap();
        let head = f.harness.ledger().snapshot(child).unwrap().unwrap();
        assert!(head.current.is_none());
        assert_eq!(head.blocked.unwrap().reason, reason);
        assert!(f.context.open_runs(result["childSession"].as_str().unwrap()).await.unwrap().is_empty());
    }
}

/// A failed child can already have written. Its ledger distinguishes the
/// two cases even though both return a known failure to the parent.
#[tokio::test]
async fn delegate_keeps_the_effects_of_a_failed_child() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use serde_json::json;

    for wrote in [false, true] {
        let finish = MockStreamEvent::final_response_with_default_usage;
        let mut turns = vec![vec![
            MockStreamEvent::tool_call("delegate-call", "delegate", json!({"task": "take a note"})),
            finish(),
        ]];
        if wrote {
            let write = json!({"path": "half.txt", "content": "half done"});
            turns.push(vec![MockStreamEvent::tool_call("write-note", "write", write), finish()]);
        }
        turns.push(vec![finish()]); // The child fails without an answer.
        turns.push(vec![MockStreamEvent::text("child failed"), finish()]);
        let model = MockModel::from_stream_turns(turns);
        let f = chat_sessions(Arc::new(model.clone())).await;
        let _delegate = register_delegate(&f);
        let (parent, ended) = ask_in(&f, "failed-child", "delegate this", HarnessSelection::default()).await;
        ended.unwrap();

        let returned = last_tool_result(model.requests().last().unwrap());
        let result = &returned["result"];
        assert_eq!(result["status"], "failed", "{returned}");
        let ledger = f.harness.ledger();
        let child = ledger.current(result["childRunId"].as_str().unwrap()).unwrap().unwrap();
        assert_eq!((child.phase, child.completed_effects), (AttemptPhase::Failed, u64::from(wrote)));
        let path = f._dir.path().join("workspace/half.txt");
        if wrote {
            assert_eq!(std::fs::read_to_string(path).unwrap(), "half done");
        } else {
            assert!(!path.exists());
        }
        let parent = ledger.current(&parent).unwrap().unwrap();
        assert_eq!(parent.phase, AttemptPhase::Settled);
        assert!(parent.pending_actions.is_empty());
        assert!(ledger.awaiting_reconciliation().unwrap().is_empty());
    }
}

/// A chat turn's `delegate` makes a child call for its tool call: the child
/// runs in plan as its parent does, its task sourced from the parent's
/// record of the call, its own tool calls checked against that record, and
/// the parent gets the child's answer with the child's ids. The parent is
/// offered `delegate`; the child, its features less delegation, is not.
#[tokio::test]
async fn a_delegate_call_runs_its_task_as_a_child_call() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    const ASKED: &str = "find out for me";
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("delegate-call", "delegate", serde_json::json!({"task": "look it up"})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::tool_call("look", "glob", serde_json::json!({"pattern": "*"})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("the child's answer"), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("done"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let _delegate = register_delegate(&f);
    let session = f.sessions.try_create_session("delegating").await.unwrap();
    let parts = vec![ChatContentPart::text(ASKED)];
    let mut prepared = session.prepare_turn_with_attachments(ASKED, parts.clone(), Vec::new());
    prepared.bind_harness(HarnessSelection { interaction_mode: Some(InteractionMode::Plan), ..Default::default() });
    let parent_run = prepared.run_context().run_id.clone();
    tokio::time::timeout(std::time::Duration::from_secs(30), Box::pin(session.run_test_prepared(prepared, parts)))
        .await
        .expect("the turn ends")
        .unwrap();

    // The attempt's own id for the call keys the child.
    let (call, key) = f.context.history("delegating", 0, 100).await.unwrap().entries.into_iter()
        .find_map(|h| match h.history.as_ref().map(|e| &e.kind) {
            Some(mmdb::context::HistoryKind::ToolCall { call_id, .. }) => Some((h.pin.clone(), call_id.clone())),
            _ => None,
        })
        .expect("the parent recorded its call");
    let child = miumiu_contracts::harness::ChildCall::of(&parent_run, &key);
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    use miumiu_contracts::model::{ModelMessage, ToolResultContent, UserContent};
    let tool_result = |request: &miumiu_contracts::model::ModelRequest| request.messages.iter().find_map(|m| match m {
        ModelMessage::User { content } => content.iter().find_map(|c| match c {
            UserContent::ToolResult { content, .. } => match content.first() {
                Some(ToolResultContent::Text { text }) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        }),
        _ => None,
    });
    let globbed: serde_json::Value = serde_json::from_str(&tool_result(&requests[2]).expect("the child got its tool's result")).unwrap();
    assert!(globbed.get("error").is_none(), "the child's read ran: {globbed}");
    let returned: serde_json::Value = serde_json::from_str(&tool_result(&requests[3]).expect("the parent got the tool's result")).unwrap();
    assert_eq!(
        returned["result"],
        serde_json::json!({"status": "completed", "output": "the child's answer", "childSession": child.session, "childRunId": child.run})
    );
    // The child read only, as its parent did, and saw no delegate tool.
    let attempt = f.harness.ledger().current(&child.run).unwrap().unwrap();
    assert_eq!(attempt.scope.mode.interaction, InteractionMode::Plan);
    assert!(requests[0].tools.iter().any(|t| t.name == "delegate"), "a chat turn is offered delegate");
    assert!(requests[1].tools.iter().all(|t| t.name != "delegate"), "a child cannot delegate");
    let parent_attempt = f.harness.ledger().current(&parent_run).unwrap().unwrap();
    assert_eq!(f.harness.ledger().action_child(&parent_attempt.key, &key).unwrap(), Some(child.clone()), "the parent's call records its child");
    let task = f.context.history(&child.session, 0, 100).await.unwrap().entries.into_iter().next().expect("the child opened its turn");
    assert_eq!(task.sources, vec![call]);
    assert_eq!(f.sessions.session_count().await, 1);
}

/// Registers the `delegate` tool on `f`'s sessions, its children running
/// under the instructions "Answer the one task.".
fn register_delegate(f: &ChatSessions) -> crate::tools::registry::ToolRegistration {
    let calls = crate::runtime::agent_call::AgentCalls::default();
    calls.bind(&f.sessions);
    let delegate = crate::tools::implementations::delegate_tool::build_delegate_tool(calls, "Answer the one task.".into());
    f.tools.register_scoped(crate::features::FeatureScopeId::GLOBAL, delegate).unwrap()
}

/// The result of the last tool call `request` shows its model, as the JSON
/// the turn recorded.
fn last_tool_result(request: &miumiu_contracts::model::ModelRequest) -> serde_json::Value {
    use miumiu_contracts::model::{ModelMessage, ToolResultContent, UserContent};
    let text = request.messages.iter().rev().find_map(|m| match m {
        ModelMessage::User { content } => content.iter().rev().find_map(|c| match c {
            UserContent::ToolResult { content, .. } => match content.first() {
                Some(ToolResultContent::Text { text }) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        }),
        _ => None,
    });
    serde_json::from_str(&text.expect("the request shows a tool's result")).unwrap()
}

/// Asks `asked` in a new chat session `session` under `selection`, giving
/// the turn 30 seconds; returns the turn's run id with how it ended.
async fn ask_in(f: &ChatSessions, session: &str, asked: &str, selection: HarnessSelection) -> (String, anyhow::Result<()>) {
    let session = f.sessions.try_create_session(session).await.unwrap();
    let parts = vec![ChatContentPart::text(asked)];
    let mut prepared = session.prepare_turn_with_attachments(asked, parts.clone(), Vec::new());
    prepared.bind_harness(selection);
    let run = prepared.run_context().run_id.clone();
    let ended = tokio::time::timeout(std::time::Duration::from_secs(30), Box::pin(session.run_test_prepared(prepared, parts)))
        .await
        .expect("the turn ends");
    (run, ended)
}

/// A graph engine over `f`'s stores that runs graphs no Work owns as the
/// daemon does: its executor records each node's execution in the graph's
/// session and makes its agent nodes' calls through `f`'s sessions, under
/// the instructions "Answer the one task.". Returns it with its store.
fn graph_engine(f: &ChatSessions) -> (crate::runtime::graph::GraphEngine, crate::runtime::graph::GraphStore) {
    use crate::runtime::graph::{GraphEngine, GraphStore, RuntimeGraphExecutor};
    let calls = crate::runtime::agent_call::AgentCalls::default();
    calls.bind(&f.sessions);
    let features = Arc::new(crate::features::standard_snapshot());
    let executor = RuntimeGraphExecutor::new(f.tools.clone(), f.router.clone(), crate::features::FeatureScopeId::GLOBAL, features.clone(), "Answer the one task.".into(), calls)
        .with_context(f.context.clone());
    let store = GraphStore::new(f.context.runtime.clone());
    let engine = GraphEngine::new(store.clone(), Arc::new(executor)).with_feature_snapshot(features).with_context(f.context.clone());
    (engine, store)
}

/// How the turn of the node execution `execution` in `session` ended. Each
/// execution of a graph no Work owns is a turn of its own, of a tool's kind,
/// under its graph run; panics while it is open.
async fn node_turn_end(f: &ChatSessions, session: &str, execution: &crate::runtime::graph::model::NodeExecution) -> mmdb::context::TurnStatus {
    match f.context.turn_state(session, &execution.execution_id).await.unwrap() {
        Some(mmdb::context::TurnState::Closed(turn)) => {
            assert_eq!((turn.kind, turn.parent_run.as_deref()), (mmdb::context::TurnKind::Tool, Some(execution.run_id.as_str())));
            turn.outcome.status
        }
        _ => panic!("the turn of {} has not closed", execution.execution_id),
    }
}

/// Runs a graph of one agent node, `prompt`, declared to write, in the
/// session `session` (`run_agent_node_as`).
async fn run_agent_node(f: &ChatSessions, session: &str, prompt: &str) -> (crate::runtime::graph::GraphRun, crate::runtime::graph::model::NodeExecution, mmdb::context::RecordPin) {
    run_agent_node_as(f, session, serde_json::json!({"prompt": prompt, "effectClass": "nonIdempotentWrite"})).await
}

/// Runs a graph of one agent node, `node` (its task, effect class and
/// selection), in the session `session` through `f`'s sessions, as a graph
/// no Work owns runs; returns the run as it ended, its one node execution,
/// and the graph's record of the node's call. The node's execution was a
/// turn of its own in the session, opened by its call and closed with its
/// result, and nothing else opened one.
async fn run_agent_node_as(f: &ChatSessions, session: &str, node: serde_json::Value) -> (crate::runtime::graph::GraphRun, crate::runtime::graph::model::NodeExecution, mmdb::context::RecordPin) {
    use crate::runtime::graph::model::NodeExecutionStatus;
    use crate::runtime::graph::GraphRunRequest;
    let (engine, store) = graph_engine(f);
    let mut node = node;
    node["nodeId"] = "worker".into();
    node["kind"] = "agent".into();
    let graph = serde_json::from_value(serde_json::json!({
        "graphId": "one-agent", "entryNodeId": "worker", "terminalNodeIds": ["worker"], "nodes": [node]
    })).unwrap();
    let created = engine.create_run(GraphRunRequest::new(session, graph, serde_json::json!({}))).await.unwrap();
    let run = tokio::time::timeout(std::time::Duration::from_secs(30), engine.run_to_completion(&created.run_id)).await.expect("the graph ends").unwrap();
    let mut executions = store.list_node_executions(&run.run_id).unwrap();
    assert_eq!(executions.len(), 1);
    let execution = executions.remove(0).value;
    let call = f.context.history(session, 0, 100).await.unwrap().entries.into_iter()
        .find_map(|h| match h.history.as_ref().map(|e| &e.kind) {
            Some(mmdb::context::HistoryKind::ToolCall { call_id, .. }) if *call_id == execution.execution_id => Some(h.pin.clone()),
            _ => None,
        })
        .expect("the graph recorded the node's call");
    let ended = if execution.status == NodeExecutionStatus::Succeeded { mmdb::context::TurnStatus::Completed } else { mmdb::context::TurnStatus::Failed };
    assert_eq!(node_turn_end(f, session, &execution).await, ended);
    assert_eq!(f.context.open_runs(session).await.unwrap(), Vec::<String>::new(), "no turn stays open in the graph's session");
    (run, execution, call)
}

/// An agent node of a graph no Work owns runs as an agent call of its graph
/// run, keyed by its execution: in a child session under the graph's
/// session, its task sourced from the graph's record of the call, under the
/// executor's instructions. No attempt makes the call, so it runs
/// unattended, the builtin at auto-accept-edits rather than its chat
/// default. The node's execution names the call it made, and the node
/// takes the child's answer.
#[tokio::test]
async fn a_graph_agent_node_runs_as_a_child_call_of_its_graph_run() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("the child's answer"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let (run, execution, call) = run_agent_node(&f, "graph-session", "answer it").await;

    assert_eq!(run.status, GraphRunStatus::Completed);
    assert_eq!((execution.status, execution.output), (NodeExecutionStatus::Succeeded, Some(serde_json::json!({"text": "the child's answer"}))));
    let child = miumiu_contracts::harness::ChildCall::of(&run.run_id, &execution.execution_id);
    assert_eq!(execution.child, Some(child.clone()), "the execution names the call it made");
    let attempt = f.harness.ledger().current(&child.run).unwrap().expect("the call ran in its child run");
    assert_eq!((attempt.phase, attempt.scope.mode.runtime, attempt.scope.parent), (AttemptPhase::Settled, RuntimeMode::AutoAcceptEdits, None));
    let task = f.context.history(&child.session, 0, 100).await.unwrap().entries.into_iter().next().expect("the child opened its turn");
    assert_eq!(task.sources, vec![call]);
    assert_eq!(f.context.runtime.root_session(&child.session), "graph-session");
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].system.as_deref().unwrap_or_default().contains("Answer the one task."), "{:?}", requests[0].system);
    assert_eq!(f.sessions.session_count().await, 0, "a child session is no chat session");
}

/// An agent node that asks for plan may declare that it only reads: its
/// child call runs in plan, the builtin within the unattended
/// auto-accept-edits, and the node takes its answer.
#[tokio::test]
async fn a_graph_agent_node_that_asks_for_plan_may_declare_it_only_reads() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("what I read"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model)).await;
    let node = serde_json::json!({"prompt": "look it up", "effectClass": "readOnly", "selection": {"interactionMode": "plan"}});
    let (run, execution, _) = run_agent_node_as(&f, "planning-graph", node).await;

    assert_eq!(run.status, GraphRunStatus::Completed);
    assert_eq!((execution.status, execution.output), (NodeExecutionStatus::Succeeded, Some(serde_json::json!({"text": "what I read"}))));
    let child = execution.child.expect("the execution names its call");
    let attempt = f.harness.ledger().current(&child.run).unwrap().expect("the call ran in its child run");
    assert_eq!(attempt.phase, AttemptPhase::Settled);
    assert_eq!((attempt.scope.mode.interaction, attempt.scope.mode.runtime), (InteractionMode::Plan, RuntimeMode::AutoAcceptEdits));
}

/// Whether the harness an agent node names exists is found when it runs:
/// routing runs no harness for its call, so nothing ran, and the node
/// fails as `unknown_harness`, its graph failing rather than waiting for
/// the owner. The model is never asked.
#[tokio::test]
async fn a_graph_agent_node_naming_no_harness_the_daemon_has_fails_as_unknown() {
    use crate::llm::providers::mock::MockModel;
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    let model = MockModel::from_stream_turns(Vec::<Vec<crate::llm::providers::mock::MockStreamEvent>>::new());
    let f = chat_sessions(Arc::new(model.clone())).await;
    let node = serde_json::json!({"prompt": "answer it", "effectClass": "nonIdempotentWrite", "selection": {"harness": "nowhere"}});
    let (run, execution, _) = run_agent_node_as(&f, "unknown-harness-graph", node).await;

    assert_eq!(run.status, GraphRunStatus::Failed);
    assert_eq!((execution.status, execution.error_code.as_deref()), (NodeExecutionStatus::Failed, Some("unknown_harness")));
    let child = execution.child.expect("the execution names its call");
    assert!(f.harness.ledger().current(&child.run).unwrap().is_none(), "no attempt ran the call");
    assert!(model.requests().is_empty());
}

/// An agent node that asks for a mode above its bound (a graph no Work
/// owns runs unattended, at auto-accept-edits at most) is refused when it
/// runs, whether or not it fixes a harness: the node fails as
/// `mode_refused` with nothing run.
#[tokio::test]
async fn a_graph_agent_node_asking_above_its_bound_fails_as_mode_refused() {
    use crate::llm::providers::mock::MockModel;
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    let model = MockModel::from_stream_turns(Vec::<Vec<crate::llm::providers::mock::MockStreamEvent>>::new());
    let f = chat_sessions(Arc::new(model.clone())).await;
    for (session, selection) in [
        ("wider-graph", serde_json::json!({"runtimeMode": "full-access"})),
        ("wider-fixed-graph", serde_json::json!({"harness": "builtin", "runtimeMode": "full-access"})),
    ] {
        let node = serde_json::json!({"prompt": "answer it", "effectClass": "nonIdempotentWrite", "selection": selection});
        let (run, execution, _) = run_agent_node_as(&f, session, node).await;
        assert_eq!(run.status, GraphRunStatus::Failed, "{session}");
        assert_eq!((execution.status, execution.error_code.as_deref()), (NodeExecutionStatus::Failed, Some("mode_refused")), "{session}");
        assert!(execution.error.as_deref().is_some_and(|e| e.contains("was refused")), "{session}: {:?}", execution.error);
    }
    assert!(model.requests().is_empty());
}

/// An agent node whose child call failed before it completed any effect
/// fails with nothing in doubt: the child's ledger holds what it did, so
/// its graph fails rather than waiting for the owner to say whether the
/// node had an effect.
#[tokio::test]
async fn a_graph_agent_node_whose_child_failed_is_not_in_doubt() {
    use crate::llm::providers::mock::MockModel;
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    // No scripted turn: the child's first model step fails.
    let model = MockModel::from_stream_turns(Vec::<Vec<crate::llm::providers::mock::MockStreamEvent>>::new());
    let f = chat_sessions(Arc::new(model)).await;
    let (run, execution, _) = run_agent_node(&f, "failing-graph", "answer it").await;

    assert_eq!(run.status, GraphRunStatus::Failed);
    assert_eq!((execution.status, execution.error_code.as_deref()), (NodeExecutionStatus::Failed, Some("child_failed")));
    let child = execution.child.expect("the execution names its call");
    assert_eq!(f.harness.ledger().current(&child.run).unwrap().unwrap().phase, AttemptPhase::Failed);
}

/// An agent node whose child call completed an effect before it failed is
/// in doubt: the child's write ran, but whether the node's task was done
/// is the owner's to say, so the node's effect is unknown, its graph waits
/// for the owner, and the graph's record of the call says so rather than
/// that the call was rejected before it ran.
#[tokio::test]
async fn a_graph_agent_node_whose_child_failed_after_an_effect_is_in_doubt() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    let write = serde_json::json!({"path": "half.txt", "content": "half done"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("child-write", "write", write), MockStreamEvent::final_response_with_default_usage()],
        // The child's next step answers nothing, so it fails.
        vec![MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model)).await;
    let (run, execution, _) = run_agent_node(&f, "half-done-graph", "write it down").await;

    assert_eq!(std::fs::read_to_string(f._dir.path().join("workspace").join("half.txt")).unwrap(), "half done");
    let child = execution.child.clone().expect("the execution names its call");
    let attempt = f.harness.ledger().current(&child.run).unwrap().unwrap();
    assert_eq!((attempt.phase, attempt.completed_effects), (AttemptPhase::Failed, 1));
    assert_eq!(run.status, GraphRunStatus::EffectUnknown);
    assert_eq!((execution.status, execution.error_code.as_deref()), (NodeExecutionStatus::EffectUnknown, Some("child_failed")));
    let recorded = f.context.history("half-done-graph", 0, 100).await.unwrap().entries.into_iter()
        .find_map(|h| match h.history.as_ref().map(|e| &e.kind) {
            Some(mmdb::context::HistoryKind::ToolResult { call_id, outcome }) if *call_id == execution.execution_id => Some(*outcome),
            _ => None,
        })
        .expect("the graph recorded how the node's call ended");
    assert_eq!(recorded, mmdb::context::ToolOutcome::EffectUnknown);
}

/// A child that may write runs beside its parent that may write in the same
/// workspace: the parent waits for the call, so the two never write at
/// once. The child's attempt names its parent's.
#[tokio::test]
async fn a_writing_child_runs_beside_its_writing_parent() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let write = serde_json::json!({"path": "child.txt", "content": "from the child"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("delegate-call", "delegate", serde_json::json!({"task": "write it down"})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::tool_call("child-write", "write", write), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("written"), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("done"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let _delegate = register_delegate(&f);
    let (parent_run, ended) = ask_in(&f, "writing", "have it written", HarnessSelection::default()).await;
    ended.unwrap();

    let returned = last_tool_result(&model.requests()[3]);
    assert_eq!((returned["result"]["status"].as_str(), returned["result"]["output"].as_str()), (Some("completed"), Some("written")), "{returned}");
    assert_eq!(std::fs::read_to_string(f._dir.path().join("workspace").join("child.txt")).unwrap(), "from the child");
    let parent = f.harness.ledger().current(&parent_run).unwrap().unwrap();
    let child_run = returned["result"]["childRunId"].as_str().unwrap();
    let child = f.harness.ledger().current(child_run).unwrap().unwrap();
    assert_eq!((parent.scope.mode.interaction, child.scope.mode.interaction), (InteractionMode::Default, InteractionMode::Default));
    assert_eq!((parent.phase, child.phase), (AttemptPhase::Settled, AttemptPhase::Settled));
    assert_eq!(child.scope.parent, Some(parent.key));
}

/// A child call asks under its root session's consents: once the owner
/// accepted a command for the rest of the session, a child the session's
/// next turn delegates, running at the parent's approval-required, runs the
/// same command in the same workspace without asking.
#[cfg(feature = "feature-shell")]
#[tokio::test]
async fn a_child_runs_what_its_root_session_accepted_without_asking() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let append = || serde_json::json!({"command": "printf x >> log.txt"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("first-append", "shell", append()), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("appended"), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::tool_call("delegate-call", "delegate", serde_json::json!({"task": "append again"})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::tool_call("child-append", "shell", append()), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("appended again"), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("done"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let _delegate = register_delegate(&f);
    let session = f.sessions.try_create_session("consenting").await.unwrap();
    let run_turn = |asked: &str| {
        let parts = vec![ChatContentPart::text(asked)];
        let mut prepared = session.prepare_turn_with_attachments(asked, parts.clone(), Vec::new());
        prepared.bind_harness(HarnessSelection { runtime_mode: Some(RuntimeMode::ApprovalRequired), ..Default::default() });
        Box::pin(session.run_test_prepared(prepared, parts))
    };
    let within = std::time::Duration::from_secs(30);
    let accept = async {
        let (attempt, pending) = pending_approval(&f).await;
        assert_eq!(decide(&f, &attempt, &pending, ApprovalDecision::AcceptForSession).await, ControlStatus::Accepted);
    };
    let (first, ()) = tokio::time::timeout(within, async { tokio::join!(run_turn("append to the log"), accept) }).await.expect("the command runs once accepted");
    first.unwrap();
    tokio::time::timeout(within, run_turn("have it appended again")).await.expect("the child's command does not wait").unwrap();

    let returned = last_tool_result(&model.requests()[5]);
    assert_eq!(returned["result"]["status"].as_str(), Some("completed"), "{returned}");
    let child = f.harness.ledger().current(returned["result"]["childRunId"].as_str().unwrap()).unwrap().unwrap();
    assert_eq!(child.scope.mode.runtime, RuntimeMode::ApprovalRequired);
    assert!(child.approvals.is_empty(), "{:?}", child.approvals);
    assert_eq!(std::fs::read_to_string(f._dir.path().join("workspace").join("log.txt")).unwrap(), "xx");
}

/// A child call may spend what its parent turn has left of its limits,
/// less the one model call the parent keeps for its closing response: the
/// parent's own model calls and tokens, and what its earlier children
/// spent, are taken off. What a child spent is charged back to its parent
/// when it returns, so a child that uses up all it was given still leaves
/// its parent the response that brings its result to the owner; the ledger
/// keeps the charge on the parent attempt.
#[tokio::test]
async fn a_child_spends_from_its_parents_limits_and_is_charged_back() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let tokens = MockStreamEvent::final_response_with_total_tokens;
    let delegate = |id: &str, task: &str| vec![MockStreamEvent::tool_call(id, "delegate", serde_json::json!({"task": task})), tokens(1_000)];
    let glob = |id: &str, pattern: &str| vec![MockStreamEvent::tool_call(id, "glob", serde_json::json!({"pattern": pattern})), tokens(100)];
    let model = MockModel::from_stream_turns([
        delegate("first-call", "answer at once"),
        vec![MockStreamEvent::text("the first child's answer"), tokens(2_000)],
        delegate("second-call", "look around"),
        glob("look-1", "*"),
        glob("look-2", "*.txt"),
        vec![MockStreamEvent::text("the parent's answer"), tokens(100)],
        vec![MockStreamEvent::text("never asked"), tokens(100)],
    ]);
    let budget = crate::agent::types::AgentRunBudget {
        max_model_iterations: std::num::NonZeroUsize::new(6),
        max_total_tokens: std::num::NonZeroU64::new(1_000_000),
        ..Default::default()
    };
    let f = chat_sessions_with(Arc::new(model.clone()), Vec::new(), budget, crate::features::standard_snapshot()).await;
    let _delegate = register_delegate(&f);
    let (parent_run, ended) = ask_in(&f, "spending", "spend it", HarnessSelection::default()).await;
    ended.unwrap();

    // The parent asked twice and each child as much as it was left less the
    // parent's closing call: the first was left 4 calls of 6 and 999,000
    // tokens, the second 2 calls (the parent's two, the first child's one
    // and the closing call held back) and 996,000 tokens, and ran out of
    // calls.
    let requests = model.requests();
    assert_eq!(requests.len(), 6);
    let first = last_tool_result(&requests[2]);
    assert_eq!(first["result"]["status"].as_str(), Some("completed"), "{first}");
    let ledger = f.harness.ledger();
    let child = |returned: &serde_json::Value| ledger.current(returned["result"]["childRunId"].as_str().unwrap()).unwrap().unwrap();
    let first_child = child(&first);
    assert_eq!((first_child.scope.calls, first_child.scope.tokens), (Some(4), Some(999_000)));
    let second = last_tool_result(&requests[5]);
    assert_eq!(second["result"]["status"].as_str(), Some("failed"), "{second}");
    let second_child = child(&second);
    assert_eq!((second_child.scope.calls, second_child.scope.tokens), (Some(2), Some(996_000)));
    let stopped = second_child.report.as_ref().and_then(|r| r.error.as_deref());
    assert_eq!(second_child.phase, AttemptPhase::Failed);
    assert!(stopped.is_some_and(|e| e.contains("model iteration budget exhausted")), "{stopped:?}");

    // The parent made its closing call, told it was its last, with its
    // children's spend charged to it: two calls and the 200 tokens of the
    // second, the one call and 2,000 tokens of the first.
    assert_eq!(requests[5].system, requests[0].system);
    let closing = requests[5].messages.last().unwrap().text_estimate();
    assert!(closing.contains("This is the final response"), "{closing}");
    let parent = ledger.current(&parent_run).unwrap().unwrap();
    assert_eq!(parent.phase, AttemptPhase::Settled);
    assert_eq!(parent.child_spend, super::ledger::Spend { calls: Some(3), tokens: Some(2_200) });
    assert_eq!(answered_in(&f, "spending").await.0, ["the parent's answer"]);
}

/// A parent left only its closing call gives no child any: `delegate` is
/// refused without running one, and the parent answers with that call.
#[tokio::test]
async fn a_parent_left_only_its_closing_call_delegates_nothing() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("late-call", "delegate", serde_json::json!({"task": "look around"})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("the parent's answer"), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("never asked"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let budget = crate::agent::types::AgentRunBudget { max_model_iterations: std::num::NonZeroUsize::new(2), ..Default::default() };
    let f = chat_sessions_with(Arc::new(model.clone()), Vec::new(), budget, crate::features::standard_snapshot()).await;
    let _delegate = register_delegate(&f);
    let (parent_run, ended) = ask_in(&f, "closing", "spend it", HarnessSelection::default()).await;
    ended.unwrap();

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let refused = last_tool_result(&requests[1]).to_string();
    assert!(refused.contains("delegate has no budget left for a sub-agent"), "{refused}");
    assert!(f.runs.list_runs(16).unwrap().iter().all(|r| r.kind != RunKind::Subagent), "no child ran");
    let parent = f.harness.ledger().current(&parent_run).unwrap().unwrap();
    assert_eq!(parent.phase, AttemptPhase::Settled);
    assert!(parent.pending_actions.is_empty(), "{:?}", parent.pending_actions);
    assert_eq!(answered_in(&f, "closing").await.0, ["the parent's answer"]);
}

/// A child call stops with its parent: once the parent attempt is
/// cancelled, the child's turn is aborted and the host cancels the child's
/// attempt, which reaches a driver outside the daemon as its stop. The child
/// ends cancelled, its turn closed, and the parent gets that outcome for its
/// call and ends cancelled too, with nothing of its call left in doubt.
#[tokio::test]
async fn a_child_call_stops_with_its_parent() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let held = Script { steps: vec![Step::Accept, Step::Pause, Step::AwaitStop], ending: Ending::Outcome(DriverOutcome::Cancelled) };
    let fake = Arc::new(FakeDriver::new("fake", [held]));
    let task = serde_json::json!({"task": "review it", "harness": "fake", "plan": true});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("delegate-call", "delegate", task), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("never asked"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = sessions_with_fake(&fake, model.clone()).await;
    let _delegate = register_delegate(&f);
    let session = f.sessions.try_create_session("stopping").await.unwrap();
    let parts = vec![ChatContentPart::text("have it reviewed")];
    let prepared = session.prepare_turn_with_attachments("have it reviewed", parts.clone(), Vec::new());
    let parent_run = prepared.run_context().run_id.clone();
    let cancel_parent = async {
        let parent = f.harness.ledger().current(&parent_run).unwrap().unwrap();
        let receipt = f.harness.control(&parent.key, &control(&parent, "stop-the-parent", ControlAction::Cancel)).await.unwrap();
        assert_eq!(receipt.status, ControlStatus::Accepted);
    };
    while_paused(&fake, session.run_test_prepared(prepared, parts), cancel_parent).await.unwrap_err();

    let child_run = f.runs.list_runs(16).unwrap().into_iter().find(|r| r.kind == RunKind::Subagent).expect("the child ran");
    let child = f.harness.ledger().current(&child_run.run_id).unwrap().unwrap();
    assert_eq!((child.decision.selected.as_deref(), child.phase), (Some("fake"), AttemptPhase::Cancelled));
    assert!(child.stop_requested && fake.runs.lock().unwrap()[0].stopped, "the host stopped the child's driver");
    assert_eq!(turn_end_of(&f.context, &child_run.session_id, &child_run.run_id).await, Some(mmdb::context::TurnStatus::Cancelled));
    let parent = f.harness.ledger().current(&parent_run).unwrap().unwrap();
    assert_eq!(parent.phase, AttemptPhase::Cancelled);
    assert!(parent.pending_actions.is_empty(), "{:?}", parent.pending_actions);
    assert_eq!(model.requests().len(), 1, "the parent asks nothing after its child stopped");
}

/// A driver waiting past the child's budget must stop. Its late answer
/// cannot turn the timeout into a success or keep the child's turn open.
#[tokio::test]
async fn a_child_call_at_its_deadline_closes_its_turn() {
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::MockModel;
    use crate::runtime::agent_call::{CallSession, CallStatus};
    use std::time::Duration;

    let script = Script { steps: vec![Step::Accept, Step::AwaitStop], ending: Ending::Answer("too late".into()) };
    let fake = Arc::new(FakeDriver::new("fake", [script]));
    let f = sessions_with_fake(&fake, MockModel::from_stream_turns(Vec::new())).await;
    let parent = RunContext::chat("parent", f.sessions.default_features());
    let mode = at(RuntimeMode::FullAccess, InteractionMode::Default);
    let selection = HarnessSelection { fixed: Some("fake".into()), ..Default::default() };
    let mut call = child_call(&f, &parent, mode, "deadline", selection);
    let CallSession::Child(request) = &mut call.session else { unreachable!() };
    request.parent.budget.max_duration = Some(Duration::from_secs(1));
    let outcome = tokio::time::timeout(Duration::from_secs(15), f.sessions.run_agent_call(call))
        .await.expect("the deadline stops the child").unwrap();

    assert_eq!(outcome.status, CallStatus::Cancelled);
    assert!(fake.runs.lock().unwrap()[0].stopped);
    let attempt = f.harness.ledger().current(&outcome.run).unwrap().unwrap();
    assert!(attempt.scope.deadline_ms.is_some() && attempt.stop_requested);
    assert_eq!(attempt.phase, AttemptPhase::Cancelled);
    assert_eq!(turn_end_of(&f.context, &outcome.session, &outcome.run).await, Some(mmdb::context::TurnStatus::Cancelled));
    assert!(f.context.open_runs(&outcome.session).await.unwrap().is_empty());
}

/// A child call whose caller stops waiting for it is cancelled: on a task
/// of its own it still ends its run and turn, as cancelled, and its driver
/// is stopped.
#[tokio::test]
async fn a_child_call_its_caller_stops_waiting_for_is_cancelled() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    let held = Script { steps: vec![Step::Accept, Step::Pause, Step::AwaitStop], ending: Ending::Outcome(DriverOutcome::Cancelled) };
    let fake = Arc::new(FakeDriver::new("fake", [held]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let parent = RunContext::chat("parent", &crate::features::standard_snapshot());
    let mode = at(RuntimeMode::FullAccess, InteractionMode::Default);
    let on_fake = HarnessSelection { fixed: Some("fake".into()), ..Default::default() };
    let call = Box::pin(f.sessions.run_agent_call(child_call(&f, &parent, mode, "call-1", on_fake)));
    tokio::select! {
        _ = call => panic!("the call waits for the fake"),
        () = fake.reached.notified() => {}
    }
    fake.resume.notify_one();

    let child = miumiu_contracts::harness::ChildCall::of(&parent.run_id, "call-1");
    let closed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if f.runs.get_run(&child.run).unwrap().is_some() {
                if let Some(status) = turn_end_of(&f.context, &child.session, &child.run).await {
                    break status;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the child ends once its caller stopped waiting");
    assert_eq!(closed, mmdb::context::TurnStatus::Cancelled);
    assert_eq!(f.runs.get_run(&child.run).unwrap().unwrap().status, crate::runtime::run::RunStatus::Cancelled);
    assert_eq!(f.harness.ledger().current(&child.run).unwrap().unwrap().phase, AttemptPhase::Cancelled);
    assert!(fake.runs.lock().unwrap()[0].stopped);
}

/// A child call whose attempt is left in doubt comes back in doubt, its turn
/// kept open for whoever reconciles it. After a restart the same call finds
/// it so and does not run it again (its driver may write, so it cannot be
/// taken as unchanged). Once the owner reconciles it, its turn closes and
/// the same call comes back as the owner recorded it.
#[tokio::test]
async fn a_child_call_in_doubt_stays_so_across_a_restart() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::runtime::agent_call::CallStatus;
    let lost = Script { steps: vec![Step::Accept], ending: Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() }) };
    let fake = Arc::new(FakeDriver::new("fake", [lost]).writes());
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let parent = RunContext::chat("parent", &crate::features::standard_snapshot());
    let mode = at(RuntimeMode::FullAccess, InteractionMode::Default);
    let on_fake = || HarnessSelection { fixed: Some("fake".into()), ..Default::default() };
    let doubt = f.sessions.run_agent_call(child_call(&f, &parent, mode, "call-1", on_fake())).await.unwrap();
    assert_eq!(doubt.status, CallStatus::EffectUnknown);
    assert!(doubt.text.as_deref().is_some_and(|text| text.contains("lost its process")), "{:?}", doubt.text);
    assert_eq!(turn_end_of(&f.context, &doubt.session, &doubt.run).await, None);

    let harness = restart(&f, vec![fake.clone()]).await;
    assert_eq!(turn_end_of(&f.context, &doubt.session, &doubt.run).await, None, "the turn waits for reconciliation");
    let again = f.sessions.run_agent_call(child_call(&f, &parent, mode, "call-1", on_fake())).await.unwrap();
    assert_eq!(again, doubt);
    assert_eq!(fake.runs.lock().unwrap().len(), 1, "the call made again does not run again");

    let waiting = harness.ledger().current(&doubt.run).unwrap().unwrap();
    let reconcile = ControlCommand {
        command_id: "reconcile-child".into(),
        control_revision: waiting.control_revision,
        action: ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "nothing was written".into(), actor: "owner".into() },
    };
    assert_eq!(harness.control(&waiting.key, &reconcile).await.unwrap().status, ControlStatus::Accepted);
    assert_eq!(turn_end_of(&f.context, &doubt.session, &doubt.run).await, Some(mmdb::context::TurnStatus::Failed));
    let reconciled = f.sessions.run_agent_call(child_call(&f, &parent, mode, "call-1", on_fake())).await.unwrap();
    assert_eq!((reconciled.session, reconciled.run, reconciled.status), (doubt.session, doubt.run, CallStatus::Failed));
}

/// A tool whose call makes an agent call keyed by the call's id but never
/// returns: it tells the test it got there and parks, as a call the daemon
/// stopped under does. The test makes the call's child itself, or leaves
/// it unmade.
struct ParkedCall(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl crate::tools::types::ToolHandler for ParkedCall {
    fn calls_child(&self) -> bool {
        true
    }

    async fn execute(&self, _: &serde_json::Value, _: &crate::tools::types::ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        self.0.notify_one();
        std::future::pending().await
    }
}

/// A chat turn in a new session `session` whose model calls `parked_call`,
/// cut off by the daemon stopping while that call waited for its agent
/// call: the turn's attempt recorded the call's intent and the child it
/// names, and the process that ran the turn is gone (its future is leaked,
/// so nothing of it runs or cleans up again). `f`'s model answers the
/// parent's first request with that call. Returns the turn's run, its
/// attempt, the call's id and its child, with the tool's registration.
async fn cut_off_while_calling(
    f: &ChatSessions,
    session: &str,
) -> (RunContext, super::ledger::AttemptKey, String, miumiu_contracts::harness::ChildCall, crate::tools::registry::ToolRegistration) {
    use crate::tools::types::{ApprovalClass, Tool, ToolEffectContract};
    let reached = Arc::new(tokio::sync::Notify::new());
    let tool = Tool {
        name: "parked_call".into(),
        description: "makes an agent call and waits for it".into(),
        input_schema: serde_json::json!({"type": "object"}),
        output_schema: serde_json::json!({}),
        feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).unwrap(),
        effect: ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::Child),
        distillable: false,
        handler: Arc::new(ParkedCall(reached.clone())),
    };
    let registration = f.tools.register_scoped(crate::features::FeatureScopeId::GLOBAL, tool).unwrap();
    let session = f.sessions.try_create_session(session).await.unwrap();
    let parts = vec![ChatContentPart::text("have it looked up")];
    let prepared = session.prepare_turn_with_attachments("have it looked up", parts.clone(), Vec::new());
    let run_id = prepared.run_context().run_id.clone();
    let mut turn = Box::pin(session.run_test_prepared(prepared, parts));
    tokio::select! {
        _ = &mut turn => panic!("the call parks"),
        () = reached.notified() => {}
    }
    std::mem::forget(turn);

    let attempt = f.harness.ledger().current(&run_id).unwrap().unwrap();
    let [call] = attempt.pending_actions.as_slice() else { panic!("one call in flight, got {:?}", attempt.pending_actions) };
    let child = f.harness.ledger().action_child(&attempt.key, call).unwrap().expect("the call names its child");
    let run = f.runs.get_run(&run_id).unwrap().unwrap().context();
    (run, attempt.key, call.clone(), child, registration)
}

/// The child call `key` of `parent`'s attempt `attempt` as the call that
/// names it would make it, on `selection`.
fn the_child(f: &ChatSessions, parent: &RunContext, attempt: &super::ledger::AttemptKey, key: &str, selection: HarnessSelection) -> crate::runtime::agent_call::AgentCall<'static> {
    let mut call = child_call(f, parent, at(RuntimeMode::FullAccess, InteractionMode::Default), key, selection);
    if let crate::runtime::agent_call::CallSession::Child(request) = &mut call.session {
        request.parent.attempt = Some(attempt.clone());
    }
    call
}

/// Makes the child call `key` of `parent`'s attempt `attempt` as the call
/// that names it would have, on `selection`.
async fn make_the_child(f: &ChatSessions, parent: &RunContext, attempt: &super::ledger::AttemptKey, key: &str, selection: HarnessSelection) -> crate::runtime::agent_call::AgentCallOutcome {
    f.sessions.run_agent_call(the_child(f, parent, attempt, key, selection)).await.unwrap()
}

/// Whether the turn of the call `call_id` in `session` records a result for it.
async fn has_recorded_result(f: &ChatSessions, session: &str, call_id: &str) -> bool {
    use mmdb::context::HistoryKind;
    f.context.history(session, 0, 100).await.unwrap().entries.into_iter()
        .any(|h| matches!(h.history.as_ref().map(|e| &e.kind), Some(HistoryKind::ToolResult { call_id: id, .. }) if id == call_id))
}

/// The result the turn of the call `call_id` in `session` records for it:
/// its outcome and the `ToolEnd` it was written with.
async fn recorded_result(f: &ChatSessions, session: &str, call_id: &str) -> (mmdb::context::ToolOutcome, serde_json::Value) {
    use mmdb::context::HistoryKind;
    let header = f.context.history(session, 0, 100).await.unwrap().entries.into_iter()
        .find(|h| matches!(h.history.as_ref().map(|e| &e.kind), Some(HistoryKind::ToolResult { call_id: id, .. }) if id == call_id))
        .expect("the turn records the call's result");
    let Some(HistoryKind::ToolResult { outcome, .. }) = header.history.as_ref().map(|e| e.kind.clone()) else { unreachable!() };
    (outcome, f.context.read_json(&header).await.unwrap())
}

/// A turn cut off while its call waited for an agent call that ended in the
/// meantime is in doubt no more after a restart: the startup's second pass
/// writes what the call returns (the child's answer, with its ids) as the
/// call's result in the turn, charges the child's spend to the parent, and
/// ends the parent attempt interrupted, reconciled by `recovery` on how the
/// child ended; the turn closes, nothing waits for the owner.
#[tokio::test]
async fn a_turn_cut_off_while_its_child_ran_takes_the_childs_answer_at_restart() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::agent_call::CallStatus;
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("park", "parked_call", serde_json::json!({})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("the child's answer"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model)).await;
    let (parent, key, call, child, _tool) = cut_off_while_calling(&f, "cut-off").await;
    let ended = make_the_child(&f, &parent, &key, &call, HarnessSelection::default()).await;
    assert_eq!((ended.status, ended.run.as_str()), (CallStatus::Completed, child.run.as_str()));

    let harness = restart(&f, Vec::new()).await;
    let attempt = harness.ledger().current(&parent.run_id).unwrap().unwrap();
    assert_eq!((attempt.key.clone(), attempt.phase), (key, AttemptPhase::Interrupted));
    assert!(attempt.pending_actions.is_empty(), "{:?}", attempt.pending_actions);
    let note = attempt.report.as_ref().and_then(|r| r.reconciliation.clone()).expect("a reconciliation decided it");
    assert_eq!((note.actor.as_str(), note.resolved_actions), ("recovery", vec![call.clone()]));
    assert!(note.evidence.contains(&child.run) && note.evidence.contains("completed"), "{}", note.evidence);
    assert_eq!(attempt.child_spend, ended.spend, "the child's spend is charged to its parent");
    let (outcome, recorded) = recorded_result(&f, "cut-off", &call).await;
    assert_eq!(outcome, mmdb::context::ToolOutcome::Succeeded);
    let returned: serde_json::Value = serde_json::from_str(recorded["result"].as_str().unwrap()).unwrap();
    assert_eq!(returned, serde_json::json!({"status": "completed", "output": "the child's answer", "childSession": child.session, "childRunId": child.run}));
    assert_eq!(turn_end_of(&f.context, "cut-off", &parent.run_id).await, Some(mmdb::context::TurnStatus::Interrupted));
    assert!(harness.ledger().awaiting_reconciliation().unwrap().is_empty(), "nothing waits for the owner");
}

/// A turn cut off after its call recorded the intent of an agent call that
/// never began (its child run has no ledger head) is in doubt no more after
/// a restart: the call had no effect, its result in the turn says so, and
/// the parent attempt ends interrupted, reconciled by `recovery`.
#[tokio::test]
async fn a_turn_cut_off_before_its_child_began_ends_with_no_effect_at_restart() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::tool_call("park", "parked_call", serde_json::json!({})), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model)).await;
    let (parent, _, call, child, _tool) = cut_off_while_calling(&f, "never-began").await;
    assert!(f.runs.get_run(&child.run).unwrap().is_none(), "the child never began");

    let harness = restart(&f, Vec::new()).await;
    let attempt = harness.ledger().current(&parent.run_id).unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::Interrupted);
    let note = attempt.report.as_ref().and_then(|r| r.reconciliation.clone()).expect("a reconciliation decided it");
    assert_eq!(note.actor, "recovery");
    assert!(note.evidence.contains("never ran"), "{}", note.evidence);
    assert_eq!(attempt.child_spend, super::ledger::Spend::zero());
    let (outcome, recorded) = recorded_result(&f, "never-began", &call).await;
    assert_eq!(outcome, mmdb::context::ToolOutcome::FailedNoEffect);
    assert!(recorded["error"].as_str().is_some_and(|e| e.contains("never began")), "{recorded}");
    assert_eq!(turn_end_of(&f.context, "never-began", &parent.run_id).await, Some(mmdb::context::TurnStatus::Interrupted));
}

/// A turn cut off while its child, on a driver that may write, is in doubt
/// stays in doubt after a restart, its turn open for the owner. Once the owner reconciles the
/// child, the next start takes the child's end for the parent as it would
/// one that ended by itself.
#[tokio::test]
async fn a_turn_whose_child_is_in_doubt_follows_the_childs_reconciliation() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::agent_call::CallStatus;
    let lost = Script { steps: vec![Step::Accept], ending: Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() }) };
    let fake = Arc::new(FakeDriver::new("fake", [lost]).writes());
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::tool_call("park", "parked_call", serde_json::json!({})), MockStreamEvent::final_response_with_default_usage()]]);
    let f = sessions_with_fake(&fake, model).await;
    let (parent, key, call, child, _tool) = cut_off_while_calling(&f, "in-doubt").await;
    let on_fake = HarnessSelection { fixed: Some("fake".into()), ..Default::default() };
    assert_eq!(make_the_child(&f, &parent, &key, &call, on_fake).await.status, CallStatus::EffectUnknown);

    let harness = restart(&f, vec![fake.clone()]).await;
    let waiting = harness.ledger().current(&parent.run_id).unwrap().unwrap();
    assert_eq!(waiting.phase, AttemptPhase::NeedsReconciliation, "the parent waits while its child is in doubt");
    assert_eq!(waiting.pending_actions, vec![call.clone()]);
    assert_eq!(turn_end_of(&f.context, "in-doubt", &parent.run_id).await, None);

    let doubted = harness.ledger().current(&child.run).unwrap().unwrap();
    let reconcile = ControlCommand {
        command_id: "reconcile-child".into(),
        control_revision: doubted.control_revision,
        action: ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "nothing was looked up".into(), actor: "owner".into() },
    };
    assert_eq!(harness.control(&doubted.key, &reconcile).await.unwrap().status, ControlStatus::Accepted);
    assert_eq!(harness.ledger().current(&parent.run_id).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation, "the owner's word on the child is not taken for the parent");

    let harness = restart(&f, vec![fake.clone()]).await;
    let attempt = harness.ledger().current(&parent.run_id).unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::Interrupted);
    let note = attempt.report.as_ref().and_then(|r| r.reconciliation.clone()).unwrap();
    assert!(note.actor == "recovery" && note.evidence.contains("failed"), "{note:?}");
    let (_, recorded) = recorded_result(&f, "in-doubt", &call).await;
    let returned: serde_json::Value = serde_json::from_str(recorded["result"].as_str().unwrap()).unwrap();
    assert_eq!((returned["status"].as_str(), returned["childRunId"].as_str()), (Some("failed"), Some(child.run.as_str())));
    assert_eq!(turn_end_of(&f.context, "in-doubt", &parent.run_id).await, Some(mmdb::context::TurnStatus::Interrupted));
}

/// A turn cut off while its child, sent outside the daemon to a driver that
/// may write, was not yet acknowledged by it: the restart leaves the child in
/// doubt (its driver may have begun) and the parent waits. Once the owner reconciles
/// the child as failed, the next start ends the parent by that failure, as
/// the same call made again reads it, not as a call that never ran, and
/// charges what the child spent as unknown rather than as nothing.
#[tokio::test]
async fn a_turn_whose_unacknowledged_child_the_owner_reconciled_takes_that_end() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let unacknowledged = Script { steps: vec![Step::Pause], ending: Ending::Outcome(DriverOutcome::Cancelled) };
    let fake = Arc::new(FakeDriver::new("fake", [unacknowledged]).writes());
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::tool_call("park", "parked_call", serde_json::json!({})), MockStreamEvent::final_response_with_default_usage()]]);
    let f = sessions_with_fake(&fake, model).await;
    let (parent, key, call, child, _tool) = cut_off_while_calling(&f, "unacknowledged").await;
    let on_fake = HarnessSelection { fixed: Some("fake".into()), ..Default::default() };
    let mut made = Box::pin(f.sessions.run_agent_call(the_child(&f, &parent, &key, &call, on_fake)));
    tokio::select! {
        _ = &mut made => panic!("the call waits for the fake"),
        () = fake.reached.notified() => {}
    }
    // The daemon stops: nothing of the call runs or cleans up again.
    std::mem::forget(made);
    assert_eq!(f.harness.ledger().current(&child.run).unwrap().unwrap().phase, AttemptPhase::Dispatching);

    let harness = restart(&f, vec![fake.clone()]).await;
    let doubted = harness.ledger().current(&child.run).unwrap().unwrap();
    assert!(doubted.phase == AttemptPhase::NeedsReconciliation && doubted.report.as_ref().is_some_and(|r| r.not_started), "{doubted:?}");
    assert_eq!(harness.ledger().current(&parent.run_id).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation, "the parent waits while its child is in doubt");
    let reconcile = ControlCommand {
        command_id: "reconcile-child".into(),
        control_revision: doubted.control_revision,
        action: ControlAction::Reconcile { outcome: AttemptPhase::Failed, evidence: "it edited files, then crashed".into(), actor: "owner".into() },
    };
    assert_eq!(harness.control(&doubted.key, &reconcile).await.unwrap().status, ControlStatus::Accepted);

    let harness = restart(&f, vec![fake.clone()]).await;
    let attempt = harness.ledger().current(&parent.run_id).unwrap().unwrap();
    assert_eq!(attempt.phase, AttemptPhase::Interrupted);
    let note = attempt.report.as_ref().and_then(|r| r.reconciliation.clone()).unwrap();
    assert!(note.evidence.contains("ended failed") && !note.evidence.contains("never ran"), "{}", note.evidence);
    assert_eq!(attempt.child_spend, super::ledger::Spend { calls: None, tokens: None }, "what the child spent is unknown");
    let (outcome, recorded) = recorded_result(&f, "unacknowledged", &call).await;
    assert_eq!(outcome, mmdb::context::ToolOutcome::Succeeded);
    let returned: serde_json::Value = serde_json::from_str(recorded["result"].as_str().unwrap()).unwrap();
    assert_eq!((returned["status"].as_str(), returned["childRunId"].as_str()), (Some("failed"), Some(child.run.as_str())));
}

/// The reconciliation prepared from how an attempt's actions ended
/// (`AttemptLedger::reconcile_from_ends`) covers every action the attempt
/// awaits: ends that leave one out are refused before anything is written,
/// so no call of the turn takes a result and the attempt still awaits its
/// owner with both actions; so are ends that name one twice, or one it does
/// not await. Ends naming each exactly once write the call's result and
/// give the command, which is not sent.
#[tokio::test]
async fn reconcile_from_ends_refuses_ends_that_miss_an_awaited_action() {
    use super::ledger::{ActionEnd, CallResult};
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::tool_call("park", "parked_call", serde_json::json!({})), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model)).await;
    let (parent, key, call, _child, _tool) = cut_off_while_calling(&f, "partly-ended").await;
    f.harness.ledger().action_started(&key, "unmade-call", "unmade-digest", None).unwrap();
    let harness = restart(&f, Vec::new()).await;
    let waiting = harness.ledger().current(&parent.run_id).unwrap().unwrap();
    let awaited = vec![call.clone(), "unmade-call".to_owned()];
    assert_eq!((waiting.phase, &waiting.pending_actions), (AttemptPhase::NeedsReconciliation, &awaited), "an action that makes no call keeps the restart's pass away");

    let ended = |action: &str| ActionEnd {
        action: action.into(),
        call: (action == call).then(|| CallResult { outcome: crate::tools::types::ToolOutcome::FailedNoEffect, result: "null".into(), error: Some("it never ran".into()) }),
    };
    for ends in [vec![ended(&call)], vec![ended(&call), ended("unmade-call"), ended(&call)], vec![ended(&call), ended("unmade-call"), ended("other-call")]] {
        let refused = harness.ledger().reconcile_from_ends(&f.context, &waiting, ends, "the calls ended".into(), "recovery").await;
        let error = refused.expect_err("ends that do not name each awaited action once are refused").to_string();
        assert!(error.contains("exactly the actions"), "{error}");
    }
    assert!(!has_recorded_result(&f, "partly-ended", &call).await, "a refused reconciliation writes no result");
    let still = harness.ledger().current(&parent.run_id).unwrap().unwrap();
    assert_eq!((still.phase, &still.pending_actions), (AttemptPhase::NeedsReconciliation, &awaited));
    assert!(still.report.as_ref().and_then(|r| r.reconciliation.as_ref()).is_none());
    assert_eq!(turn_end_of(&f.context, "partly-ended", &parent.run_id).await, None);

    let ends = vec![ended(&call), ended("unmade-call")];
    let command = harness.ledger().reconcile_from_ends(&f.context, &waiting, ends, "the calls ended".into(), "recovery").await.unwrap();
    assert_eq!(command.command_id, format!("recovery-{}-{}", key.attempt_id, waiting.control_revision));
    assert!(has_recorded_result(&f, "partly-ended", &call).await, "the call takes its end's result");
    assert_eq!(harness.ledger().current(&parent.run_id).unwrap().unwrap().phase, AttemptPhase::NeedsReconciliation, "the command is not sent");
}

/// A graph executor whose every node starts and never returns: it tells the
/// test it got there and parks, as a node the daemon stopped under does.
struct ParkedNode(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl crate::runtime::graph::GraphNodeExecutor for ParkedNode {
    async fn execute(
        &self,
        _: crate::runtime::graph::executor::NodeExecutionRequest,
    ) -> Result<crate::runtime::graph::NodeExecutionOutput, crate::runtime::graph::NodeExecutionFailure> {
        self.0.notify_one();
        std::future::pending().await
    }
}

/// A graph of one agent node in `session`, no Work's, cut off by the daemon
/// stopping while the node ran: its execution names the child call it was
/// about to make, and the process that drove it is gone (its future is
/// leaked). Returns the graph's run, the node's execution id and its child.
async fn cut_off_agent_node(f: &ChatSessions, session: &str) -> (crate::runtime::graph::GraphRun, String, miumiu_contracts::harness::ChildCall) {
    use crate::runtime::graph::{GraphEngine, GraphRunRequest, GraphStore};
    let reached = Arc::new(tokio::sync::Notify::new());
    let store = GraphStore::new(f.context.runtime.clone());
    let engine = GraphEngine::new(store.clone(), Arc::new(ParkedNode(reached.clone())));
    let graph = serde_json::from_value(serde_json::json!({
        "graphId": "one-agent", "entryNodeId": "worker", "terminalNodeIds": ["worker"],
        "nodes": [{"nodeId": "worker", "kind": "agent", "prompt": "answer it", "effectClass": "nonIdempotentWrite"}]
    })).unwrap();
    let created = engine.create_run(GraphRunRequest::new(session, graph, serde_json::json!({}))).await.unwrap();
    let mut driven = Box::pin(engine.run_to_completion(&created.run_id));
    tokio::select! {
        _ = &mut driven => panic!("the node parks"),
        () = reached.notified() => {}
    }
    std::mem::forget(driven);
    let execution = store.list_node_executions(&created.run_id).unwrap().remove(0).value;
    let child = execution.child.clone().expect("the running node names its call");
    (created, execution.execution_id, child)
}

/// The graph run `run` and its one node execution after the daemon started
/// again over `f`'s stores: the executions the last process left recovered
/// as the composition root recovers them, then the graph's.
async fn recover_graph(f: &ChatSessions, run: &str) -> (crate::runtime::graph::GraphRun, crate::runtime::graph::model::NodeExecution) {
    use crate::runtime::graph::{GraphEngine, GraphStore};
    let harness = restart(f, Vec::new()).await;
    let store = GraphStore::new(f.context.runtime.clone());
    let engine = GraphEngine::new(store.clone(), Arc::new(ParkedNode(Default::default())));
    let calls = crate::runtime::agent_call::CallRecords { ledger: harness.ledger(), runs: &f.runs };
    engine.recover_incomplete(&calls).await.unwrap();
    let run = store.get_run(run).unwrap().unwrap().value;
    let execution = store.list_node_executions(&run.run_id).unwrap().remove(0).value;
    (run, execution)
}

/// An agent node cut off by a restart while its child call ran ends, at the
/// next start, as the child's end makes it: a child that completed gives
/// the node its answer and the graph completes, rather than waiting for the
/// owner to say whether the node had an effect.
#[tokio::test]
async fn an_agent_node_whose_child_completed_across_a_restart_takes_its_answer() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    let model = MockModel::from_stream_turns([vec![MockStreamEvent::text("the child's answer"), MockStreamEvent::final_response_with_default_usage()]]);
    let f = chat_sessions(Arc::new(model)).await;
    let (graph, execution_id, child) = cut_off_agent_node(&f, "graph-session").await;
    let parent = RunContext::external("graph-session", &graph.run_id, &crate::features::standard_snapshot());
    let call = child_call(&f, &parent, at(RuntimeMode::AutoAcceptEdits, InteractionMode::Default), &execution_id, HarnessSelection::default());
    let ended = f.sessions.run_agent_call(call).await.unwrap();
    assert_eq!(ended.run, child.run, "the test makes the call the node names");

    let (run, execution) = recover_graph(&f, &graph.run_id).await;
    assert_eq!(run.status, GraphRunStatus::Completed);
    assert_eq!((execution.status, execution.output), (NodeExecutionStatus::Succeeded, Some(serde_json::json!({"text": "the child's answer"}))));
}

/// An agent node cut off by a restart before its child call began ended
/// with nothing done: the node fails as one whose call never started, and
/// its graph fails, rather than waiting for the owner; a node whose child
/// is in doubt still waits (effect unknown).
#[tokio::test]
async fn an_agent_node_whose_child_never_began_fails_at_restart_and_one_in_doubt_waits() {
    use super::driver::DriverOutcome;
    use super::fake::{Ending, FakeDriver, Script, Step};
    use crate::runtime::graph::model::{GraphRunStatus, NodeExecutionStatus};
    let lost = Script { steps: vec![Step::Accept], ending: Ending::Outcome(DriverOutcome::NeedsReconciliation { reason: "the fake lost its process".into() }) };
    let fake = Arc::new(FakeDriver::new("fake", [lost]));
    let f = sessions_with_fake(&fake, crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new())).await;
    let (never, _, child) = cut_off_agent_node(&f, "never-began").await;
    assert!(f.runs.get_run(&child.run).unwrap().is_none(), "the child never began");
    let (doubted, execution_id, _) = cut_off_agent_node(&f, "in-doubt").await;
    let parent = RunContext::external("in-doubt", &doubted.run_id, &crate::features::standard_snapshot());
    let on_fake = HarnessSelection { fixed: Some("fake".into()), ..Default::default() };
    let call = child_call(&f, &parent, at(RuntimeMode::AutoAcceptEdits, InteractionMode::Default), &execution_id, on_fake);
    assert_eq!(f.sessions.run_agent_call(call).await.unwrap().status, crate::runtime::agent_call::CallStatus::EffectUnknown);

    let (run, execution) = recover_graph(&f, &never.run_id).await;
    assert_eq!(run.status, GraphRunStatus::Failed);
    assert_eq!((execution.status, execution.error_code.as_deref()), (NodeExecutionStatus::Failed, Some("child_not_started")));
    let store = crate::runtime::graph::GraphStore::new(f.context.runtime.clone());
    let waiting = store.get_run(&doubted.run_id).unwrap().unwrap().value;
    let execution = store.list_node_executions(&doubted.run_id).unwrap().remove(0).value;
    assert_eq!((waiting.status, execution.status), (GraphRunStatus::EffectUnknown, NodeExecutionStatus::EffectUnknown));
}

/// A read-only tool whose calls park while `parking` is set, telling the
/// test they got there, as a read the daemon stopped under or one its node
/// timed out on does; once it is cleared, calls answer at once.
struct ParkedRead {
    reached: Arc<tokio::sync::Notify>,
    parking: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl crate::tools::types::ToolHandler for ParkedRead {
    async fn execute(&self, _: &serde_json::Value, _: &crate::tools::types::ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        if self.parking.load(std::sync::atomic::Ordering::SeqCst) {
            self.reached.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(serde_json::json!({"read": true}))
    }
}

/// Registers `parked_read` on `f`'s tools; returns its registration, what
/// a parked call notifies, and the switch that parks its calls (set).
fn register_parked_read(f: &ChatSessions) -> (crate::tools::registry::ToolRegistration, Arc<tokio::sync::Notify>, Arc<std::sync::atomic::AtomicBool>) {
    use crate::tools::types::{Tool, ToolEffectContract};
    let reached = Arc::new(tokio::sync::Notify::new());
    let parking = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let tool = Tool {
        name: "parked_read".into(),
        description: "reads, or parks while told to".into(),
        input_schema: serde_json::json!({"type": "object"}),
        output_schema: serde_json::json!({}),
        feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).unwrap(),
        effect: ToolEffectContract::read_only(),
        distillable: false,
        handler: Arc::new(ParkedRead { reached: reached.clone(), parking: parking.clone() }),
    };
    (f.tools.register_scoped(crate::features::FeatureScopeId::GLOBAL, tool).unwrap(), reached, parking)
}

/// Stop the executor with a delegate's read in flight. Recovery must
/// close both turns, pair the abandoned read and never repeat that call.
#[test]
fn a_restart_closes_a_delegated_read_in_its_own_turn() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use mmdb::context::{HistoryKind, ToolOutcome, TurnStatus};
    use serde_json::json;

    let runtime = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let finish = MockStreamEvent::final_response_with_default_usage;
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("delegate-call", "delegate", json!({"task": "look it up"})), finish()],
        vec![MockStreamEvent::tool_call("read", "parked_read", json!({})), finish()],
    ]);
    let (f, parent, call, child) = runtime().block_on(async {
        let f = chat_sessions(Arc::new(model.clone())).await;
        let _delegate = register_delegate(&f);
        let (_read, reached, _) = register_parked_read(&f);
        let session = f.sessions.try_create_session("reading").await.unwrap();
        let parts = vec![ChatContentPart::text("delegate this")];
        let prepared = session.prepare_turn_with_attachments("delegate this", parts.clone(), Vec::new());
        let parent = prepared.run_context().run_id.clone();
        let mut turn = Box::pin(session.run_test_prepared(prepared, parts));
        tokio::select! {
            _ = &mut turn => panic!("the child should park"),
            () = reached.notified() => {}
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => panic!("the child never read"),
        }
        let ledger = f.harness.ledger();
        let attempt = ledger.current(&parent).unwrap().unwrap();
        let [call] = attempt.pending_actions.as_slice() else { panic!("one delegate in flight") };
        let child = ledger.action_child(&attempt.key, call).unwrap().unwrap();
        assert_eq!(turn_end_of(&f.context, &child.session, &child.run).await, None);
        (f, parent, call.clone(), child)
    });

    runtime().block_on(async {
        let harness = restart(&f, Vec::new()).await;
        for (session, run) in [("reading", &parent), (child.session.as_str(), &child.run)] {
            assert_eq!(turn_end_of(&f.context, session, run).await, Some(TurnStatus::Interrupted));
            assert!(f.context.open_runs(session).await.unwrap().is_empty());
        }
        let history = f.context.history(&child.session, 0, 100).await.unwrap();
        let results: Vec<_> = history.entries.iter().filter_map(|entry| match &entry.history.as_ref()?.kind {
            HistoryKind::ToolResult { outcome, .. } => Some(*outcome),
            _ => None,
        }).collect();
        assert_eq!(results, [ToolOutcome::EffectUnknown]);
        let (_, recorded) = recorded_result(&f, "reading", &call).await;
        let result: serde_json::Value = serde_json::from_str(recorded["result"].as_str().unwrap()).unwrap();
        assert_eq!(result["childRunId"], child.run);
        assert_eq!(result["status"], "interrupted");
        assert!(harness.ledger().awaiting_reconciliation().unwrap().is_empty());
        assert_eq!(model.requests().len(), 2);
    });
}

/// A graph of one read-only tool node calling `parked_read`, with the
/// node's timeout `timeout_ms` when given.
fn one_read(timeout_ms: Option<u64>) -> crate::runtime::graph::model::GraphDefinition {
    let mut node = serde_json::json!({"nodeId": "read", "kind": "tool", "toolName": "parked_read", "effectClass": "readOnly"});
    if let Some(ms) = timeout_ms {
        node["timeoutMs"] = ms.into();
    }
    serde_json::from_value(serde_json::json!({"graphId": "one-read", "entryNodeId": "read", "terminalNodeIds": ["read"], "nodes": [node]})).unwrap()
}

/// A graph no Work owns, cut off by the daemon stopping while its node ran,
/// resumes in turns of its own: the startup sweep closes the cut-off node's
/// turn as interrupted with its call's effect unknown, nothing cancels the
/// graph, and its node runs again in a turn of its own, which closes with
/// the node. No turn is left open in the graph's session.
#[tokio::test]
async fn a_graph_cut_off_by_a_restart_resumes_its_node_in_a_turn_of_its_own() {
    use crate::runtime::graph::model::GraphRunStatus;
    use crate::runtime::graph::GraphRunRequest;
    let f = chat_sessions(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new()))).await;
    let (_read, reached, parking) = register_parked_read(&f);
    let (engine, store) = graph_engine(&f);
    let created = engine.create_run(GraphRunRequest::new("reading", one_read(None), serde_json::json!({}))).await.unwrap();
    let mut driven = Box::pin(engine.run_to_completion(&created.run_id));
    tokio::select! {
        _ = &mut driven => panic!("the read parks"),
        () = reached.notified() => {}
    }
    // The daemon stops: nothing of the process that drove the graph runs again.
    std::mem::forget(driven);
    let cut = store.list_node_executions(&created.run_id).unwrap().remove(0).value;
    assert_eq!(turn_end_of(&f.context, "reading", &cut.execution_id).await, None, "the node's turn is open while it runs");
    parking.store(false, std::sync::atomic::Ordering::SeqCst);

    let harness = restart(&f, Vec::new()).await;
    let (engine, store) = graph_engine(&f);
    let calls = crate::runtime::agent_call::CallRecords { ledger: harness.ledger(), runs: &f.runs };
    let recovered = engine.recover_incomplete(&calls).await.unwrap();
    assert_eq!(recovered.resumable_run_ids, vec![created.run_id.clone()], "nothing cancels the graph");
    let run = tokio::time::timeout(std::time::Duration::from_secs(30), engine.run_to_completion(&created.run_id)).await.expect("the graph ends").unwrap();

    assert_eq!(run.status, GraphRunStatus::Completed);
    let mut executions: Vec<_> = store.list_node_executions(&run.run_id).unwrap().into_iter().map(|e| e.value).collect();
    executions.sort_by_key(|e| e.attempt);
    assert_eq!(executions.len(), 2);
    assert_eq!(node_turn_end(&f, "reading", &executions[0]).await, mmdb::context::TurnStatus::Interrupted);
    assert_eq!(recorded_result(&f, "reading", &executions[0].execution_id).await.0, mmdb::context::ToolOutcome::EffectUnknown);
    assert_eq!(node_turn_end(&f, "reading", &executions[1]).await, mmdb::context::TurnStatus::Completed);
    assert_eq!(recorded_result(&f, "reading", &executions[1].execution_id).await.0, mmdb::context::ToolOutcome::Succeeded);
    assert_eq!(f.context.open_runs("reading").await.unwrap(), Vec::<String>::new());
}

/// A node the engine stops waiting for (here it timed out) closes its turn
/// on its own once dropped: interrupted, its call's effect unknown, so the
/// graph's session holds no turn open until a restart.
#[tokio::test]
async fn a_graph_node_that_timed_out_closes_its_turn() {
    use crate::runtime::graph::model::GraphRunStatus;
    use crate::runtime::graph::GraphRunRequest;
    let f = chat_sessions(Arc::new(crate::llm::providers::mock::MockModel::from_stream_turns(Vec::new()))).await;
    let (_read, _, _) = register_parked_read(&f);
    let (engine, store) = graph_engine(&f);
    let run = tokio::time::timeout(std::time::Duration::from_secs(30), engine.run(GraphRunRequest::new("stalled", one_read(Some(100)), serde_json::json!({}))))
        .await
        .expect("the graph ends")
        .unwrap();
    assert_eq!(run.status, GraphRunStatus::Failed);
    let execution = store.list_node_executions(&run.run_id).unwrap().remove(0).value;
    assert_eq!(execution.error_code.as_deref(), Some("timeout"));

    // The node's turn closes on a task of its own once the node is dropped.
    let closed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while turn_end_of(&f.context, "stalled", &execution.execution_id).await.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    });
    closed.await.expect("the dropped node closes its turn");
    assert_eq!(node_turn_end(&f, "stalled", &execution).await, mmdb::context::TurnStatus::Interrupted);
    assert_eq!(recorded_result(&f, "stalled", &execution.execution_id).await.0, mmdb::context::ToolOutcome::EffectUnknown);
    assert_eq!(f.context.open_runs("stalled").await.unwrap(), Vec::<String>::new());
}

/// Reports, from inside its call, the child its call's intent recorded.
struct ChildProbe;

#[async_trait::async_trait]
impl crate::tools::types::ToolHandler for ChildProbe {
    fn calls_child(&self) -> bool {
        true
    }

    async fn execute(&self, _: &serde_json::Value, context: &crate::tools::types::ToolInvocationContext) -> anyhow::Result<serde_json::Value> {
        let attempt = &context.attempt.as_ref().expect("an attempt dispatched the call").attempt;
        let id = context.invocation_id.as_deref().expect("the call has an id");
        Ok(serde_json::to_value(attempt.ledger.action_child(&attempt.key, id)?)?)
    }
}

/// An action that makes an agent call records the call's child, named by
/// its run and the call's id, with the action's intent, so the record is
/// there before the tool runs. An action that makes none records none.
#[tokio::test]
async fn an_action_records_the_child_it_calls_before_it_runs() {
    use crate::llm::providers::mock::{MockModel, MockStreamEvent};
    use crate::tools::types::{ApprovalClass, ToolEffectContract};
    let write = serde_json::json!({"path": "note.txt", "content": "noted"});
    let model = MockModel::from_stream_turns([
        vec![MockStreamEvent::tool_call("probe", "child_probe", serde_json::json!({})), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::tool_call("note", "write", write), MockStreamEvent::final_response_with_default_usage()],
        vec![MockStreamEvent::text("done"), MockStreamEvent::final_response_with_default_usage()],
    ]);
    let f = chat_sessions(Arc::new(model.clone())).await;
    let probe = crate::tools::types::Tool {
        name: "child_probe".into(),
        description: "reports the child its call recorded".into(),
        input_schema: serde_json::json!({"type": "object"}),
        output_schema: serde_json::json!({}),
        feature: crate::features::FeatureId::new(crate::features::WORKSPACE_READ).unwrap(),
        effect: ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::Child),
        distillable: false,
        handler: Arc::new(ChildProbe),
    };
    let _probe = f.tools.register_scoped(crate::features::FeatureScopeId::GLOBAL, probe).unwrap();
    let session = f.sessions.try_create_session("probing").await.unwrap();
    let prepared = session.prepare_turn_with_attachments("call it", vec![ChatContentPart::text("call it")], Vec::new());
    let run = prepared.run_context().run_id.clone();
    Box::pin(session.run_test_prepared(prepared, vec![ChatContentPart::text("call it")])).await.unwrap();

    let calls: Vec<String> = f.context.history("probing", 0, 100).await.unwrap().entries.into_iter()
        .filter_map(|h| match h.history.map(|e| e.kind) {
            Some(mmdb::context::HistoryKind::ToolCall { call_id, .. }) => Some(call_id),
            _ => None,
        })
        .collect();
    let [probed, noted] = calls.as_slice() else { panic!("two calls, got {calls:?}") };
    use miumiu_contracts::model::{ModelMessage, ToolResultContent, UserContent};
    let seen = model.requests()[1].messages.iter().rev().find_map(|m| match m {
        ModelMessage::User { content } => content.iter().find_map(|c| match c {
            UserContent::ToolResult { content, .. } => match content.first() {
                Some(ToolResultContent::Text { text }) => Some(text.clone()),
                _ => None,
            },
            _ => None,
        }),
        _ => None,
    });
    let seen: serde_json::Value = serde_json::from_str(&seen.expect("the probe's result reached the model")).unwrap();
    assert_eq!(seen["result"], serde_json::to_value(miumiu_contracts::harness::ChildCall::of(&run, probed)).unwrap());
    let attempt = f.harness.ledger().current(&run).unwrap().unwrap();
    assert_eq!(f.harness.ledger().action_child(&attempt.key, noted).unwrap(), None, "a write makes no agent call");
    assert_eq!(std::fs::read_to_string(f._dir.path().join("workspace").join("note.txt")).unwrap(), "noted");
}

mod acp;
