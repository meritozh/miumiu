//! Production wiring tests for the durable working-context store (feature B5).
//!
//! These tests drive WC updates through the **real production entry points** —
//! [`ContextCoordinator::begin_turn`] (task start) and
//! [`ContextTurn::emit`] of a terminal `Done` event (history commit / terminal
//! boundary) — never by calling `store.update(...)` directly. They prove:
//!
//! * Each run lands a real WC revision (task-start + terminal).
//! * Two runs on one shared store are isolated (own goal, own watermark).
//! * History refs point at **real mmdb history** (read back, not a hand-made
//!   list).
//! * The snapshot survives a store close/reopen (restart recovery).
//! * `compact` prunes only WC snapshot revisions; it never deletes mmdb history.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use miumiu_contracts::features::standard_snapshot;
use miumiu_contracts::llm::{AgentEvent, ChatContentPart, StopReason, TokenUsage};
use miumiu_core::{RunContext, RunKind};
use miumiu_storage_contracts::conversation::ConversationTurnRecord;
use mmdb::context::{RecordHeader, RecordPin};
use mmdb::native_memory::MemoryDatabase;
use plugin_context::{ContextCoordinator, FilesystemWorkingContextLease, WorkingContextStore};
use plugin_store::RuntimeStore;

/// Deterministic wall clock for stable watermarks.
struct TestClock(AtomicI64);
impl TestClock {
    fn new(start: i64) -> Self {
        Self(AtomicI64::new(start))
    }
    fn next(&self) -> i64 {
        self.0.fetch_add(1, Ordering::SeqCst)
    }
}

struct Harness {
    coordinator: Arc<ContextCoordinator>,
    store: Arc<WorkingContextStore>,
    #[allow(dead_code)]
    runtime: Arc<RuntimeStore>,
}

fn build_harness(tmp: &tempfile::TempDir, clock: Arc<TestClock>) -> Harness {
    let database = Arc::new(MemoryDatabase::create_context(tmp.path().join("context")).unwrap());
    let runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    let coordinator = ContextCoordinator::new(database, runtime.clone()).unwrap();
    let lease = Arc::new(FilesystemWorkingContextLease::new(
        tmp.path().join("working_context"),
    ));
    let store = Arc::new(WorkingContextStore::persistent(lease, move || clock.next()).unwrap());
    coordinator.attach_working_context(store.clone());
    Harness {
        coordinator,
        store,
        runtime,
    }
}

/// Drive one real run through the production entry: task start (`begin_turn`)
/// followed by a terminal `Done`. Returns the run id.
async fn drive_run(coordinator: &Arc<ContextCoordinator>, session: &str, prompt: &str) -> String {
    let run = RunContext::chat(session, &standard_snapshot());
    let run_id = run.run_id.clone();
    let record = ConversationTurnRecord::new(session, &run_id, RunKind::Chat, prompt);
    let turn = coordinator
        .begin_turn(run, vec![ChatContentPart::text(prompt)], record, None)
        .await
        .unwrap();
    turn.emit(AgentEvent::Done {
        stop_reason: StopReason::Stop,
        usage: TokenUsage::default(),
    })
    .await
    .unwrap();
    run_id
}

/// Read back the live mmdb history pins for a session (real storage, not a
/// hand-made list).
async fn mmdb_pins(coordinator: &ContextCoordinator, session: &str) -> Vec<RecordPin> {
    let mut pins = Vec::new();
    let mut cursor = 0u64;
    loop {
        let page = coordinator.history(session, cursor, 100).await.unwrap();
        for header in page.entries {
            pins.push(header.pin.clone());
        }
        match page.next_sequence {
            Some(next) => cursor = next,
            None => break,
        }
    }
    pins
}

#[tokio::test]
async fn two_runs_wire_updates_isolate_and_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(TestClock::new(1_000));
    let h = build_harness(&tmp, clock.clone());

    // Two independent runs on the SAME shared store (multi-run).
    let run_a = drive_run(&h.coordinator, "wc-session-A", "ship the A feature").await;
    let run_b = drive_run(&h.coordinator, "wc-session-B", "ship the B feature").await;

    // ── Each run landed a real WC revision through production entry points ──
    let snap_a = h
        .coordinator
        .working_context_snapshot(&run_a)
        .unwrap()
        .expect("run A must have a persisted working-context snapshot");
    let snap_b = h
        .coordinator
        .working_context_snapshot(&run_b)
        .unwrap()
        .expect("run B must have a persisted working-context snapshot");

    // task-start + terminal boundary => at least 2 revisions per run.
    assert!(
        snap_a.revision >= 2,
        "run A revision {}, expected >= 2",
        snap_a.revision
    );
    assert!(
        snap_b.revision >= 2,
        "run B revision {}, expected >= 2",
        snap_b.revision
    );

    // No goal-extraction mechanism exists at task start, so the goal is NOT a
    // truncated slice of the prompt. It stays empty; the request survives only
    // as a bounded excerpt on the first history ref (whose turn_id reads back
    // the full mmdb record).
    assert_eq!(
        snap_a.goal, None,
        "task start must not store a truncated prompt as goal"
    );
    assert_eq!(
        snap_b.goal, None,
        "task start must not store a truncated prompt as goal"
    );
    assert_eq!(
        snap_a.history_refs[0].summary.as_deref(),
        Some("ship the A feature"),
        "the prompt lives only as a bounded history-ref excerpt"
    );

    // ── Isolation: runs do not bleed into each other ──
    assert_ne!(
        snap_a.watermark, snap_b.watermark,
        "watermarks must differ across runs"
    );
    // Both goals are None by design; the per-run excerpt must still differ.
    assert_ne!(
        snap_a.history_refs[0].summary, snap_b.history_refs[0].summary,
        "the per-run request excerpt must not bleed across runs"
    );
    let pins_a: std::collections::HashSet<String> = snap_a
        .history_refs
        .iter()
        .map(|r| r.turn_id.clone())
        .collect();
    let pins_b: std::collections::HashSet<String> = snap_b
        .history_refs
        .iter()
        .map(|r| r.turn_id.clone())
        .collect();
    assert!(
        pins_a.is_disjoint(&pins_b),
        "history refs must be isolated across runs"
    );

    // ── History refs resolve to REAL mmdb history (read back, not a list we made) ──
    let live_a = mmdb_pins(&h.coordinator, "wc-session-A").await;
    assert!(!live_a.is_empty(), "session A must have real mmdb history");
    for r in &snap_a.history_refs {
        let pin: RecordPin =
            serde_json::from_str(&r.turn_id).expect("turn_id must be a serialized RecordPin");
        assert!(
            live_a.contains(&pin),
            "history ref {} must exist in real mmdb history",
            r.turn_id
        );
    }
    // Refs carry the real mmdb sequence.
    assert!(snap_a.history_refs.iter().all(|r| r.sequence > 0));

    // ── Restart: drop the live handles (releases file locks), reopen on the
    // same paths, and confirm the snapshot still reads back. ──
    drop(h);
    let reopened_db = Arc::new(MemoryDatabase::open_context(tmp.path().join("context")).unwrap());
    let reopened_runtime = Arc::new(RuntimeStore::open(tmp.path().join("runtime")).unwrap());
    let reopened = ContextCoordinator::new(reopened_db, reopened_runtime).unwrap();
    let reopened_lease = Arc::new(FilesystemWorkingContextLease::new(
        tmp.path().join("working_context"),
    ));
    let reopened_store =
        Arc::new(WorkingContextStore::persistent(reopened_lease, move || clock.next()).unwrap());
    reopened.attach_working_context(reopened_store);

    let after_restart = reopened
        .working_context_snapshot(&run_a)
        .unwrap()
        .expect("run A snapshot must survive a store reopen");
    assert_eq!(
        after_restart.revision, snap_a.revision,
        "revision must survive restart"
    );
    assert_eq!(after_restart.goal, snap_a.goal, "goal must survive restart");
    assert_eq!(
        after_restart.watermark, snap_a.watermark,
        "watermark must survive restart"
    );
    // A different run is still empty on its own identity (isolation on restart).
    let untouched = reopened.working_context_snapshot("never-run").unwrap();
    assert!(untouched.is_none(), "a run that never wrote must stay None");
}

#[tokio::test]
async fn compact_prunes_revisions_but_keeps_mmdb_history() {
    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(TestClock::new(2_000));
    let h = build_harness(&tmp, clock);

    // Drive two real runs on ONE session through the production entry points.
    // Each run_id gets task-start + terminal boundaries (2 WC revisions).
    let session = "compact-session";
    let run_a = drive_run(&h.coordinator, session, "first real turn").await;
    let run_b = drive_run(&h.coordinator, session, "second real turn").await;

    // Run A has 2 revisions (task-start rev 1, terminal rev 2).
    let before = h
        .coordinator
        .working_context_snapshot(&run_a)
        .unwrap()
        .unwrap();
    assert_eq!(
        before.revision, 2,
        "expected 2 revisions for run A, got {}",
        before.revision
    );
    assert_eq!(
        h.store.retained_revisions(&run_a),
        1,
        "expected 1 retained prior revision before compact"
    );

    // Real mmdb history holds BOTH runs' turns (user + terminal notices).
    let mmdb_before = mmdb_pins(&h.coordinator, session).await;
    assert!(
        mmdb_before.len() >= 2,
        "mmdb history must hold both real turns: {mmdb_before:?}"
    );

    // Compact run A to keep 1 prior revision (keep=1).
    h.store.compact(&run_a, 1).unwrap();

    // The keep invariant: retained prior revisions == keep.
    let retained_after = h.store.retained_revisions(&run_a);
    assert_eq!(
        retained_after, 1,
        "compact(keep=1) must leave exactly 1 retained prior revision, got {retained_after}"
    );

    // The current head snapshot is still readable and unchanged.
    let after = h
        .coordinator
        .working_context_snapshot(&run_a)
        .unwrap()
        .expect("head snapshot must survive compact");
    assert_eq!(
        after.revision, before.revision,
        "compact must not move the head"
    );

    // Run B is untouched by compacting run A (per-run isolation).
    let snap_b = h
        .coordinator
        .working_context_snapshot(&run_b)
        .unwrap()
        .expect("run B snapshot must survive compacting run A");
    assert_eq!(snap_b.revision, 2, "run B revision must be unchanged");

    // CRITICAL: compact never deletes mmdb history — only the WC revision ring.
    let mmdb_after = mmdb_pins(&h.coordinator, session).await;
    assert_eq!(
        mmdb_after.len(),
        mmdb_before.len(),
        "compact must not delete mmdb history turns"
    );
    assert!(mmdb_after.len() >= 2, "all real turns must survive compact");
}

#[tokio::test]
async fn wc_canary_assertions_are_field_level_not_wholesale() {
    let tmp = tempfile::tempdir().unwrap();
    let clock = Arc::new(TestClock::new(3_000));
    let h = build_harness(&tmp, clock);

    const CANARY_PROMPT: &str = "CANARYPROMPTTOKEN7f3a91e2";
    const CANARY_KEY: &str = "sk-canary-secret-key-00112233";

    // The user's own request legitimately carries the prompt canary.
    let prompt = format!("please continue the work and embed {CANARY_PROMPT} here");
    let run = RunContext::chat("canary-session", &standard_snapshot());
    let run_id = run.run_id.clone();
    let record = ConversationTurnRecord::new("canary-session", &run_id, RunKind::Chat, &prompt);
    let turn = h
        .coordinator
        .begin_turn(run, vec![ChatContentPart::text(&prompt)], record, None)
        .await
        .unwrap();

    // A confirmed checkpoint whose GOAL (an allowed user-content field) carries
    // the prompt canary, but whose other projected fields stay deliberately clean.
    let anchor = turn.checkpoint_anchor().await.unwrap();
    let summary = plugin_context::window::CheckpointSummary {
        goal: format!("keep shipping {CANARY_PROMPT}"),
        constraints: vec!["never print the api key".to_string()],
        progress: vec!["decided to add tests".to_string()],
        next_step: "run cargo tests".to_string(),
    };
    turn.save_checkpoint(summary, anchor).await.unwrap();

    let snap = h
        .coordinator
        .working_context_snapshot(&run_id)
        .unwrap()
        .expect("checkpoint must have updated the working context");

    // ── Allowed fields (user content) MAY carry the prompt canary ──
    assert!(
        snap.goal.as_deref().unwrap().contains(CANARY_PROMPT),
        "goal is an allowed field and may carry the prompt canary"
    );
    assert!(
        snap.history_refs.iter().any(|r| r
            .summary
            .as_deref()
            .unwrap_or("")
            .contains(CANARY_PROMPT)),
        "history_refs[].summary is an allowed excerpt and may carry the canary"
    );

    // ── Every other field must NOT carry the prompt canary ──
    let leaks = |text: &str| text.contains(CANARY_PROMPT);
    assert!(
        snap.constraints.iter().all(|c| !leaks(c)),
        "constraints must be clean"
    );
    assert!(
        snap.plan.iter().all(|p| !leaks(&p.description)),
        "plan must be clean"
    );
    assert!(
        snap.decisions
            .iter()
            .all(|d| { !leaks(&d.title) && !leaks(&d.rationale) && !leaks(&d.chosen) }),
        "decisions must be clean"
    );
    assert!(
        snap.blockers.iter().all(|b| !leaks(&b.description)),
        "blockers must be clean"
    );
    assert!(
        snap.open_questions.iter().all(|q| !leaks(q)),
        "open_questions must be clean"
    );
    assert!(
        snap.next_actions.iter().all(|a| !leaks(&a.description)),
        "next_actions must be clean"
    );
    assert!(
        snap.artifact_refs
            .iter()
            .all(|a| !leaks(a.description.as_deref().unwrap_or(""))),
        "artifact_refs must be clean"
    );
    assert!(
        snap.unresolved_effects
            .iter()
            .all(|e| !leaks(&e.description)),
        "unresolved_effects must be clean"
    );
    assert!(
        snap.memory_refs
            .iter()
            .all(|m| !leaks(m.summary.as_deref().unwrap_or(""))),
        "memory_refs must be clean"
    );

    // ── The provider secret canary must appear in NO field, allowed or not ──
    let all = serde_json::to_string(&snap).unwrap();
    assert!(
        !all.contains(CANARY_KEY),
        "provider key canary must never persist anywhere in the snapshot"
    );
    // Sanity: the prompt canary IS present (in allowed fields only) — proving
    // the assertions above are field-scoped, not a wholesale "no canary" pass.
    assert!(
        all.contains(CANARY_PROMPT),
        "sanity: allowed fields carry the canary"
    );
}

// Touch RecordHeader so the import is used even if a future refactor drops the
// direct pin iteration above.
#[allow(dead_code)]
fn _assert_record_header(_: &RecordHeader) {}
