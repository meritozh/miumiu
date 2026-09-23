//! Durable context coordination. mmdb owns history and ontology; the runtime
//! holds replayable write intents and execution state, never a second history.
mod actions;
pub mod convert;
pub mod filesystem_lease;
mod read;
mod recovery;
pub mod shadow_planner;
mod tool;
mod turn;
pub mod window;
pub mod working_context;
pub mod working_context_wiring;
pub use actions::{ActionArgument, ActionBinding};
pub use filesystem_lease::FilesystemWorkingContextLease;
pub use read::{ContextReadRequest, ContextSourcePage};
pub use turn::ContextTurn;
pub use window::{bounded_tool_output, WindowBudget};
pub use working_context::WorkingContextStore;
pub use working_context_wiring::{WorkingContextAttachPlugin, WorkingContextStorePlugin};

use miumiu_contracts::llm::{content_parts_text, ChatContentPart};
use miumiu_contracts::working_context::{Blocker, HistoryRef, REF_SUMMARY_MAX_BYTES};
use miumiu_contracts::WorkingContextSnapshot;
use miumiu_core::RunContext;
use miumiu_storage_contracts::conversation::{ConversationEvent, ConversationTurnRecord};
use mmdb::context::*;
use mmdb::native_memory::{Actor, MemoryDatabase, OperationId, Scope};
use mmdb::{StateMutation, StateStore};
use plugin_store::RuntimeStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

use working_context::SnapshotPatch;

/// Upper bound on the number of recent history refs kept on a run's snapshot.
/// Refs are pointers (not bodies), so this is just a ring cap.
const WC_MAX_HISTORY_REFS: usize = 8;

pub const NS_PENDING: &str = "context.pending_history";
pub const NS_ANCHORS: &str = "context.turn_anchors";
pub const OWNER: &str = "local-user";

/// One recorded MMDB recall, bound to the run that issued it. Captures only
/// content-addressed digests (never the recalled text itself), plus the
/// working-context version + watermark observed at recall time and the number
/// of sources that were actually injected after budget truncation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecallDigestEntry {
    /// blake3(hex) of the recall query text.
    pub query_digest: String,
    /// blake3(hex) of the actually-injected recalled content blob.
    pub content_digest: String,
    /// Working-context revision ("graph/context version") at recall time, if a
    /// WC snapshot existed for the run.
    pub version: Option<String>,
    /// Working-context watermark at recall time, if a WC snapshot existed.
    pub watermark: Option<String>,
    /// Number of recalled sources actually injected (post-truncation).
    pub source_count: usize,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct HistoryIntent {
    pub era: mmdb::native_memory::EraId,
    pub access: ContextAccess,
    pub operation: OperationId,
    pub input: HistoryInput,
    pub payload: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CheckpointIntent {
    pub era: mmdb::native_memory::EraId,
    pub access: ContextAccess,
    pub input: CheckpointInput,
    pub operation: OperationId,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct UserHistory {
    pub parts: Vec<ChatContentPart>,
    pub turn: ConversationTurnRecord,
}

pub struct ContextCoordinator {
    pub database: Arc<MemoryDatabase>,
    pub runtime: Arc<RuntimeStore>,
    pub state: Arc<StateStore>,
    write: Mutex<()>,
    action_registrations: std::sync::Mutex<Vec<actions::ActionRegistrations>>,
    /// Optional durable working-context store, attached by the bundle's wiring
    /// plugin once the filesystem-backed lease is online. `None` until then (and
    /// in tests that build the coordinator directly). Read-only after attach.
    working_context: std::sync::RwLock<Option<Arc<working_context::WorkingContextStore>>>,
    // Test-injection hooks: always compiled so integration tests can toggle
    // lost-acknowledgement faults. They default to false and never fire in
    // production. (Phase 7c: narrowed from `pub` after the tests moved into this
    // crate.)
    pub(crate) fail_ack: std::sync::atomic::AtomicBool,
    pub(crate) fail_action_completion: std::sync::atomic::AtomicBool,
    /// Side-channel for the shadow side-channel: the blake3 digests of MMDB
    /// recalls, keyed by `run_id`. Entries *append* for a run and are readable
    /// without being drained, so concurrent sessions never clobber or steal each
    /// other's digests and a long-lived run can recall across many iterations.
    recall_digests: std::sync::Mutex<HashMap<String, Vec<RecallDigestEntry>>>,
}

impl ContextCoordinator {
    pub fn new(
        database: Arc<MemoryDatabase>,
        runtime: Arc<RuntimeStore>,
    ) -> anyhow::Result<Arc<Self>> {
        database.context(ContextAccess::new(OWNER, Actor::System))?;
        let state = runtime.shared_state();
        let era = serde_json::to_value(database.era_id())?;
        if let Some(previous) = state.get("context.era", "current")? {
            if previous.value != era {
                // Reset invalidates replay material from the old store era.
                // External execution facts remain in the runtime ledger.
                for namespace in [
                    NS_PENDING,
                    NS_ANCHORS,
                    "context.pending_checkpoints",
                    "context.compact",
                    "context.action_bindings",
                    "context.action_completions",
                ] {
                    state.replace_prefix(namespace, [], Vec::new())?;
                }
                runtime.invalidate_context_projections()?;
            }
        }
        state.put("context.era", "current", era)?;
        let coordinator = Arc::new(Self {
            database,
            state: runtime.shared_state(),
            runtime,
            write: Mutex::new(()),
            action_registrations: std::sync::Mutex::new(Vec::new()),
            working_context: std::sync::RwLock::new(None),
            fail_ack: std::sync::atomic::AtomicBool::new(false),
            fail_action_completion: std::sync::atomic::AtomicBool::new(false),
            recall_digests: std::sync::Mutex::new(HashMap::new()),
        });
        let lease: Arc<dyn miumiu_storage_contracts::StoreContextLease> = coordinator.clone();
        coordinator.runtime.attach_context(&lease);
        Ok(coordinator)
    }

    pub fn access(&self, run: Option<&RunContext>, actor: Actor) -> ContextAccess {
        let mut access = ContextAccess::new(OWNER, actor);
        if let Some(run) = run {
            access.agent = Some(run.profile_id.clone());
            access.session = Some(run.thread_id.clone());
            access.run = Some(run.run_id.clone());
            access.parent_run = run.parent_run_id.clone();
        }
        access
    }

    /// Attach the durable working-context store (called once by the bundle's
    /// wiring plugin). Overwrites any previous attachment; in practice this is
    /// called exactly once at boot.
    pub fn attach_working_context(&self, store: Arc<working_context::WorkingContextStore>) {
        *self
            .working_context
            .write()
            .expect("working_context lock poisoned") = Some(store);
    }

    /// Undo [`Self::attach_working_context`]. Registered as a Nucleus unload
    /// effect by `WorkingContextAttachPlugin` so that on shutdown (or any
    /// fiber unload) the working-context side-channel is cleared rather than
    /// left holding a stale store. A no-op if nothing is attached.
    pub fn detach_working_context(&self) {
        *self
            .working_context
            .write()
            .expect("working_context lock poisoned") = None;
    }

    /// Test / introspection helper: is a working-context store currently wired?
    pub fn working_context_attached(&self) -> bool {
        self.working_context
            .read()
            .expect("working_context lock poisoned")
            .is_some()
    }

    /// Return the current working-context snapshot, if a store is attached.
    /// Used by the shadow side-channel to record the real revision/watermark
    /// instead of a neutral placeholder.
    ///
    /// * No store wired (tests, legacy composition) → `Ok(None)`.
    /// * Attached store has no data for `run_id` → `Ok(None)`.
    /// * Corrupt data / schema mismatch / I/O error → `Err(...)` — corruption
    ///   is never silently downgraded to "empty".
    pub fn working_context_snapshot(
        &self,
        run_id: &str,
    ) -> anyhow::Result<Option<miumiu_contracts::WorkingContextSnapshot>> {
        match self
            .working_context
            .read()
            .expect("working_context lock poisoned")
            .as_ref()
        {
            Some(store) => store.snapshot(run_id),
            None => Ok(None),
        }
    }

    /// Apply a working-context patch for `run_id`, producing the next revision
    /// (revision + 1, fresh watermark) and persisting it via the store's CAS.
    ///
    /// This is the production boundary hook. State-service entry points (task
    /// start, history commit, terminal events) call it instead of reaching for
    /// the store directly.
    ///
    /// * No store wired (unit tests, legacy composition) → `Ok(None)`.
    /// * `run_id` empty / whitespace → `Err(...)` (a run identity is required).
    /// * Corrupt data, schema mismatch, or CAS conflict → `Err(...)`; the
    ///   snapshot is never silently downgraded to "empty".
    ///
    /// The patch itself never invents content: missing semantic fields stay
    /// `None`, and reference summaries are clamped by the store.
    pub async fn update_working_context(
        &self,
        run_id: &str,
        patch: SnapshotPatch,
    ) -> anyhow::Result<Option<WorkingContextSnapshot>> {
        anyhow::ensure!(
            !run_id.trim().is_empty(),
            "working-context update requires a non-empty run_id"
        );
        let store = self
            .working_context
            .read()
            .expect("working_context lock poisoned")
            .clone();
        match store {
            Some(store) => Ok(Some(store.update(run_id, patch)?)),
            None => Ok(None),
        }
    }

    /// Explicit checkpoint for `run_id`: reads the latest revision back through
    /// the durable lease, proving it is flushed to disk. No-op when no store is
    /// wired. The filesystem lease already writes synchronously on each CAS, so
    /// this is a durability fence (and the seam a future buffered store would
    /// flush through) rather than a buffer drain.
    pub async fn checkpoint_working_context(&self, run_id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            !run_id.trim().is_empty(),
            "working-context checkpoint requires a non-empty run_id"
        );
        let store = self
            .working_context
            .read()
            .expect("working_context lock poisoned")
            .clone();
        if let Some(store) = store {
            store.snapshot(run_id)?;
        }
        Ok(())
    }

    /// Build a real [`HistoryRef`] from a durable mmdb write receipt. The
    /// `turn_id` is the serialized [`RecordPin`], resolvable back through
    /// [`Self::read_payload`] / [`Self::history`]. The summary is supplied by
    /// the caller from already-bounded text; this constructor never invents one.
    pub(crate) fn history_ref_from_receipt(
        pin: &RecordPin,
        history_sequence: Option<u64>,
        summary: Option<String>,
    ) -> anyhow::Result<HistoryRef> {
        let turn_id = serde_json::to_string(pin)?;
        Ok(HistoryRef {
            turn_id,
            sequence: history_sequence.unwrap_or(0),
            summary,
            timestamp_ms: chrono::Utc::now().timestamp_millis(),
        })
    }

    /// Best-effort boundary update: apply `patch` to `run_id`, but never turn a
    /// working-context persistence fault into a failed chat turn. WC is a durable
    /// side-channel; a corrupt WC store must not break the critical history path.
    pub(crate) async fn apply_wc_boundary(&self, run_id: &str, patch: SnapshotPatch) {
        match self.update_working_context(run_id, patch).await {
            Ok(Some(snapshot)) => {
                tracing::debug!(
                    run_id,
                    revision = snapshot.revision,
                    "working-context boundary update applied"
                );
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(
                    run_id,
                    error = %error,
                    "working-context boundary update failed (non-fatal)"
                );
            }
        }
    }

    /// Boundary hook for task start.
    ///
    /// There is **no goal-extraction mechanism** at this boundary, so we must not
    /// pass off a 512-byte slice of the user request as if it were the complete
    /// goal. The `goal` field is explicitly left empty; the request lives only
    /// as a bounded one-line *excerpt* on the first history ref, whose `turn_id`
    /// points back to the full durable mmdb record (readable on demand).
    pub(crate) async fn wc_task_start(
        &self,
        run: &RunContext,
        user_parts: &[ChatContentPart],
        receipt: &WriteReceipt,
    ) {
        let goal_text = content_parts_text(user_parts);
        // Explicitly clear the goal: a truncated request is never a goal.
        let goal: Option<Option<String>> = Some(None);
        // The bounded request excerpt (clamped by the ref-summary cap).
        let summary = if goal_text.trim().is_empty() {
            None
        } else {
            Some(bounded_text(&goal_text, REF_SUMMARY_MAX_BYTES).to_string())
        };
        let user_ref =
            match Self::history_ref_from_receipt(&receipt.pin, receipt.history_sequence, summary) {
                Ok(r) => r,
                Err(error) => {
                    tracing::warn!(error = %error, "could not build task-start history ref");
                    return;
                }
            };
        self.apply_wc_boundary(
            &run.run_id,
            SnapshotPatch {
                goal,
                history_refs: Some(vec![user_ref]),
                ..Default::default()
            },
        )
        .await;
    }

    /// Boundary hook for a terminal assistant message (Done / Error): append the
    /// real mmdb terminal turn ref to the run's history-ref ring, and on Error
    /// record a blocker carrying the real error text. No fabrication on success.
    pub(crate) async fn wc_terminal(
        &self,
        run_id: &str,
        pin: &RecordPin,
        history_sequence: u64,
        error: Option<&str>,
    ) {
        let terminal_ref = match Self::history_ref_from_receipt(pin, Some(history_sequence), None) {
            Ok(r) => r,
            Err(error) => {
                tracing::warn!(error = %error, "could not build terminal history ref");
                return;
            }
        };
        // Merge onto the live snapshot so refs accumulate across turns. A read
        // failure (corrupt WC) means we cannot merge; start fresh rather than
        // failing the turn.
        let mut refs: Vec<HistoryRef> = self
            .working_context_snapshot(run_id)
            .ok()
            .flatten()
            .map(|snapshot| snapshot.history_refs)
            .unwrap_or_default();
        refs.retain(|existing| existing.turn_id != terminal_ref.turn_id);
        refs.push(terminal_ref);
        refs.truncate(WC_MAX_HISTORY_REFS);
        let blockers: Option<Vec<Blocker>> = match error {
            Some(message) if !message.trim().is_empty() => Some(vec![Blocker {
                id: format!("wc-block:{}", blake3::hash(message.as_bytes()).to_hex()),
                description: bounded_text(message, REF_SUMMARY_MAX_BYTES).to_string(),
                blocking_step_ids: Vec::new(),
                since_ms: chrono::Utc::now().timestamp_millis(),
            }]),
            _ => None,
        };
        self.apply_wc_boundary(
            run_id,
            SnapshotPatch {
                history_refs: Some(refs),
                blockers,
                ..Default::default()
            },
        )
        .await;
    }

    /// Build a [`RecallDigestEntry`] for a recall. Captures only digests plus the
    /// live working-context revision/watermark observed for `run_id`. Never stores
    /// the recalled text.
    pub(crate) fn build_recall_entry(
        &self,
        run_id: &str,
        query: &str,
        injected_content: &str,
        source_count: usize,
    ) -> RecallDigestEntry {
        let query_digest = blake3::hash(query.as_bytes()).to_hex().to_string();
        let content_digest = blake3::hash(injected_content.as_bytes())
            .to_hex()
            .to_string();
        let (version, watermark) = self
            .working_context_snapshot(run_id)
            .ok()
            .flatten()
            .map(|snap| (Some(snap.revision.to_string()), Some(snap.watermark)))
            .unwrap_or((None, None));
        RecallDigestEntry {
            query_digest,
            content_digest,
            version,
            watermark,
            source_count,
        }
    }

    /// Append a recall digest entry to `run_id`'s list (never overwrites).
    pub fn record_recall_digests(&self, run_id: &str, entry: RecallDigestEntry) {
        if let Ok(mut map) = self.recall_digests.lock() {
            map.entry(run_id.to_string()).or_default().push(entry);
        }
    }

    /// Clone all recall digest entries recorded for `run_id` (non-draining; safe
    /// to call repeatedly over a long-lived run).
    pub fn recall_digests_for_run(&self, run_id: &str) -> Vec<RecallDigestEntry> {
        self.recall_digests
            .lock()
            .ok()
            .and_then(|map| map.get(run_id).cloned())
            .unwrap_or_default()
    }

    /// Clone the most recent recall digest entry for `run_id`, if any.
    pub fn latest_recall_digest(&self, run_id: &str) -> Option<RecallDigestEntry> {
        self.recall_digests.lock().ok().and_then(|map| {
            map.get(run_id)
                .cloned()
                .and_then(|v| v.into_iter().next_back())
        })
    }

    /// Test hook: force the next context-acknowledgement to fail, simulating a
    /// lost-acknowledgement fault. The fields themselves stay `pub(crate)`;
    /// this accessor exists so the crate's integration tests (in `tests/`) can
    /// toggle them. Never fires in production unless called.
    pub fn test_set_fail_ack(&self, value: bool) {
        self.fail_ack
            .store(value, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook: force the next action-completion acknowledgement to fail.
    /// See [`Self::test_set_fail_ack`].
    pub fn test_set_fail_action_completion(&self, value: bool) {
        self.fail_action_completion
            .store(value, std::sync::atomic::Ordering::SeqCst);
    }

    pub async fn call<T: Send + 'static>(
        &self,
        access: ContextAccess,
        call: impl FnOnce(&ContextStore<'_>) -> ContextResult<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        let database = self.database.clone();
        tokio::task::spawn_blocking(move || call(&database.context(access)?))
            .await?
            .map_err(Into::into)
    }

    pub async fn append(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
    ) -> anyhow::Result<WriteReceipt> {
        self.append_with_sources(run, event_id, kind, payload, Vec::new())
            .await
    }

    pub async fn append_with_sources(
        &self,
        run: &RunContext,
        event_id: String,
        kind: HistoryKind,
        payload: Value,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<WriteReceipt> {
        let _guard = self.write.lock().await;
        self.recover_pending_locked().await?;
        let access = self.access(Some(run), Actor::System);
        let operation = operation_id(&event_id);
        let previous = self
            .call(access.clone(), move |store| {
                store
                    .operation_receipt(operation)?
                    .map(|receipt| store.inspect_header(&receipt.pin))
                    .transpose()
            })
            .await?;
        let intent = HistoryIntent {
            era: self.database.era_id(),
            access,
            operation,
            input: HistoryInput {
                sources,
                session: run.thread_id.clone(),
                event_id,
                scope: Scope::Personal,
                kind,
                media_type: "application/json".into(),
                occurred_at_ms: previous.map_or_else(
                    || chrono::Utc::now().timestamp_millis(),
                    |header| header.temporal.observed_at_ms,
                ),
                expected_sequence: None,
            },
            payload: serde_json::to_string(&payload)?,
        };
        let state = self.state.clone();
        let stored = intent.clone();
        tokio::task::spawn_blocking(move || {
            state.put(
                NS_PENDING,
                stored.operation.to_string(),
                serde_json::to_value(stored)?,
            )
        })
        .await??;
        self.commit_intent(intent).await
    }

    async fn commit_intent(&self, intent: HistoryIntent) -> anyhow::Result<WriteReceipt> {
        anyhow::ensure!(
            intent.era == self.database.era_id(),
            "history intent belongs to a retired context era"
        );
        let operation = intent.operation;
        let result = self
            .call(intent.access, move |store| {
                store.append_history(operation, intent.input, intent.payload.as_bytes())
            })
            .await;
        let receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => {
                if rejected_intent(&error) {
                    // A rejected intent was never committed and cannot be made
                    // valid by replaying it. Keep all committed originals.
                    self.state.apply(
                        NS_PENDING,
                        vec![StateMutation::Delete {
                            key: operation.to_string().into_bytes(),
                            expected_revision: None,
                        }],
                    )?;
                }
                return Err(error);
            }
        };
        if self
            .fail_ack
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            anyhow::bail!("injected history acknowledgement loss");
        }
        let state = self.state.clone();
        tokio::task::spawn_blocking(move || {
            state.apply(
                NS_PENDING,
                vec![StateMutation::Delete {
                    key: operation.to_string().into_bytes(),
                    expected_revision: None,
                }],
            )
        })
        .await??;
        Ok(receipt)
    }

    async fn recover_pending_locked(&self) -> anyhow::Result<usize> {
        let state = self.state.clone();
        let pending =
            tokio::task::spawn_blocking(move || state.scan_prefix(NS_PENDING, [], 64)).await??;
        let count = pending.len();
        for entry in pending {
            match self.commit_intent(serde_json::from_value(entry.value)?).await {
                Ok(_) => {}
                Err(error) if rejected_intent(&error) => tracing::warn!("discarded a permanently rejected context intent; committed originals are retained"),
                Err(error) => return Err(error),
            }
        }
        anyhow::ensure!(
            count < 64,
            "context recovery batch exhausted; finish recovery before accepting more input"
        );
        Ok(count)
    }

    /// Only replays storage writes; it never invokes a model or a tool.
    pub async fn recover_pending(&self) -> anyhow::Result<usize> {
        let _guard = self.write.lock().await;
        let history = self.recover_pending_locked().await?;
        let state = self.state.clone();
        let pending = tokio::task::spawn_blocking(move || {
            state.scan_prefix("context.pending_checkpoints", [], 64)
        })
        .await??;
        anyhow::ensure!(pending.len() < 64, "checkpoint recovery batch exhausted");
        let count = pending.len();
        for entry in pending {
            let intent: CheckpointIntent = serde_json::from_value(entry.value)?;
            anyhow::ensure!(
                intent.era == self.database.era_id(),
                "checkpoint intent belongs to a retired era"
            );
            let result = self
                .call(intent.access, move |store| {
                    store.save_checkpoint(intent.operation, intent.input)
                })
                .await;
            match result {
                Ok(_) => {}
                Err(error) if rejected_intent(&error) => {
                    tracing::warn!("discarded an unadopted checkpoint after its inputs changed; original history retained");
                }
                Err(error) => return Err(error),
            }
            self.state.apply(
                "context.pending_checkpoints",
                vec![StateMutation::Delete {
                    key: entry.key,
                    expected_revision: Some(entry.revision),
                }],
            )?;
        }
        Ok(history + count)
    }

    pub async fn begin_turn(
        self: &Arc<Self>,
        run: RunContext,
        parts: Vec<ChatContentPart>,
        turn: ConversationTurnRecord,
        events: Option<broadcast::Sender<ConversationEvent>>,
    ) -> anyhow::Result<Arc<ContextTurn>> {
        let epoch = self.availability_epoch().await?;
        let parts = self.snapshot_parts(parts).await?;
        let receipt = self
            .append(
                &run,
                format!("{}:user", run.run_id),
                HistoryKind::UserMessage,
                serde_json::to_value(UserHistory {
                    parts: parts.clone(),
                    turn: turn.clone(),
                })?,
            )
            .await?;
        let state = self.state.clone();
        let key = run.run_id.clone();
        let value = serde_json::to_value(&receipt)?;
        tokio::task::spawn_blocking(move || state.put(NS_ANCHORS, key, value)).await??;
        let mut turn = turn;
        if let Some(user) = turn.items.first_mut() {
            user.source = Some(receipt.pin.clone());
        }
        self.runtime
            .ensure_chat_session(&run.thread_id, "chat")
            .await?;
        self.runtime.cache_conversation_turn(&turn)?;
        // Task-start boundary: persist the first working-context revision for
        // this run (goal extracted from the real prompt + a real mmdb user-turn
        // ref). Best-effort: a WC fault never fails the user's turn.
        self.wc_task_start(&run, &parts, &receipt).await;
        Ok(ContextTurn::new(
            self.clone(),
            run,
            turn,
            receipt,
            events,
            parts,
            epoch,
        ))
    }

    pub async fn recall(&self, run: &RunContext, text: String) -> anyhow::Result<ContextRecall> {
        let text = bounded_text(&text, 4096).to_owned();
        if text.trim().is_empty() {
            return Ok(ContextRecall {
                hits: Vec::new(),
                candidates_examined: 0,
                edges_examined: 0,
                truncated: false,
            });
        }
        self.call(self.access(Some(run), Actor::Assistant), move |store| {
            store.recall(ContextQuery {
                text,
                seeds: Vec::new(),
                valid_at_ms: Some(chrono::Utc::now().timestamp_millis()),
                budget: RecallBudget::default(),
            })
        })
        .await
    }

    pub async fn request_compaction(&self, session: &str) -> anyhow::Result<bool> {
        let session_owned = session.to_owned();
        let position = self
            .call(self.access(None, Actor::System), move |store| {
                store.history_position(&session_owned)
            })
            .await?;
        if position == 0 {
            return Ok(false);
        }
        self.state
            .put("context.compact", session, serde_json::json!(true))?;
        Ok(true)
    }

    pub async fn availability_epoch(&self) -> anyhow::Result<u64> {
        self.call(self.access(None, Actor::System), |store| {
            store.availability_epoch()
        })
        .await
    }

    pub async fn history(
        &self,
        session: &str,
        after: u64,
        limit: usize,
    ) -> anyhow::Result<HistoryPage> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            store.history(&session, after, limit)
        })
        .await
    }

    pub async fn read_payload(
        &self,
        pin: RecordPin,
        offset: u64,
        limit: usize,
    ) -> anyhow::Result<PayloadPage> {
        self.call(self.access(None, Actor::System), move |store| {
            store.read_payload(&pin, offset, limit)
        })
        .await
    }

    pub async fn read_json(&self, header: &RecordHeader) -> anyhow::Result<Value> {
        anyhow::ensure!(
            header.payload.bytes <= 512 * 1024,
            "original requires paged reading: {:?}",
            header.pin
        );
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let page = self
                .read_payload(header.pin.clone(), offset, MAX_PAYLOAD_PAGE_BYTES)
                .await?;
            bytes.extend(page.bytes);
            match page.next_offset {
                Some(next) => offset = next,
                None => break,
            }
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}

pub fn operation_id(identity: &str) -> OperationId {
    let digest = blake3::hash(identity.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    OperationId(ulid::Ulid(u128::from_be_bytes(bytes)))
}

pub fn bounded_text(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

impl ContextCoordinator {
    async fn snapshot_parts(
        &self,
        mut parts: Vec<ChatContentPart>,
    ) -> anyhow::Result<Vec<ChatContentPart>> {
        use base64::Engine;
        use miumiu_contracts::llm::ImageSource;
        for part in &mut parts {
            if let ChatContentPart::Image {
                source: ImageSource::LocalPath { path },
                alt,
            } = part
            {
                let path = path.clone();
                let (mime_type, data) =
                    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                        use std::io::Read;
                        let file = std::fs::File::open(&path)?;
                        let mut bytes = Vec::new();
                        file.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
                        anyhow::ensure!(
                            bytes.len() <= 32 * 1024 * 1024,
                            "local image exceeds 32 MiB"
                        );
                        let mime = match std::path::Path::new(&path)
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(str::to_lowercase)
                            .as_deref()
                        {
                            Some("jpg" | "jpeg") => "image/jpeg",
                            Some("gif") => "image/gif",
                            Some("webp") => "image/webp",
                            _ => "image/png",
                        };
                        Ok((
                            mime.to_owned(),
                            base64::engine::general_purpose::STANDARD.encode(bytes),
                        ))
                    })
                    .await??;
                *part = ChatContentPart::Image {
                    source: ImageSource::Base64 { mime_type, data },
                    alt: alt.clone(),
                };
            }
        }
        Ok(parts)
    }

    pub async fn frozen_model_parts(
        &self,
        original: &[ChatContentPart],
        frozen: &[ChatContentPart],
        mut model: Vec<ChatContentPart>,
    ) -> anyhow::Result<Vec<ChatContentPart>> {
        use miumiu_contracts::llm::ImageSource;
        for part in &mut model {
            if let ChatContentPart::Image {
                source: ImageSource::LocalPath { path },
                ..
            } = part
            {
                if let Some(index) = original.iter().position(|part| matches!(part, ChatContentPart::Image { source: ImageSource::LocalPath { path: source }, .. } if source == path)) {
                    *part = frozen[index].clone();
                }
            }
        }
        self.snapshot_parts(model).await
    }
}

pub fn rejected_intent(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ContextError>().is_some_and(|error| {
        matches!(
            error,
            ContextError::InvalidInput(_)
                | ContextError::AccessDenied
                | ContextError::Unavailable(_)
                | ContextError::NotFound(_)
                | ContextError::RevisionConflict { .. }
                | ContextError::IdempotencyConflict
                | ContextError::HistoryConflict { .. }
                | ContextError::BudgetExceeded
        )
    })
}

// Bridge: the store's weak back-reference lease (plugin-store) over the
// concrete ContextCoordinator. The store holds Weak<dyn StoreContextLease>;
// this impl satisfies it.
#[async_trait::async_trait]
impl miumiu_storage_contracts::StoreContextLease for ContextCoordinator {
    async fn conversation(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<miumiu_storage_contracts::ConversationTurnRecord>> {
        self.conversation(session_id).await
    }

    async fn set_disposition(
        &self,
        session_id: &str,
        run_id: &str,
        disposition: miumiu_storage_contracts::ConversationDisposition,
    ) -> anyhow::Result<()> {
        self.set_disposition(session_id, run_id, disposition).await
    }

    async fn restore_window(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<miumiu_contracts::llm::ChatMessage>> {
        let rig_messages = self.restore_window(session_id).await?;
        Ok(convert::rig_messages_to_chat(&rig_messages))
    }

    async fn tool_view(
        &self,
        call: plugin_store::ToolCallEntry,
    ) -> anyhow::Result<plugin_store::ToolCallEntry> {
        self.tool_view(call).await
    }

    async fn record_presentation(
        &self,
        turn: &miumiu_storage_contracts::ConversationTurnRecord,
    ) -> anyhow::Result<()> {
        self.record_presentation(turn).await
    }

    async fn clear_session_view(&self, session_id: &str) -> anyhow::Result<()> {
        self.clear_session_view(session_id).await
    }
}

// ---------------------------------------------------------------------------
// Service key + nucleus plugin for the durable context coordinator (migrated
// from root `src/composition/plugins.rs` / `services.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin, ServiceKey};

/// Service key under which the [`ContextCoordinator`] is registered.
pub const CONTEXT: ServiceKey<ContextCoordinator> = ServiceKey::new("miumiu/context");

/// Service key under which the production [`WorkingContextStore`] is registered.
///
/// The store is assembled in the bundle (it needs a filesystem lease rooted at
/// the runtime paths) and optionally attached to the [`ContextCoordinator`] by a
/// small wiring plugin. Lookups are done by the assembly layer; agent loops read
/// the live snapshot through the coordinator, never by reaching for this key.
pub const WORKING_CONTEXT: ServiceKey<working_context::WorkingContextStore> =
    ServiceKey::new("miumiu/working-context");

/// Nucleus plugin opening the mmdb context store and publishing the
/// [`ContextCoordinator`] under [`CONTEXT`].
pub struct ContextPlugin;

#[async_trait::async_trait]
impl Plugin for ContextPlugin {
    fn name(&self) -> &str {
        "miumiu.context"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_config::PATHS.name().to_string(),
                plugin_store::STORE.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let paths = ctx.service_key(plugin_config::PATHS)?;
        let store = ctx.service_key(plugin_store::STORE)?;
        let database = match std::fs::symlink_metadata(&paths.memory_store_dir) {
            Ok(_) => MemoryDatabase::open_context(&paths.memory_store_dir),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                MemoryDatabase::create_context(&paths.memory_store_dir)
            }
            Err(error) => {
                return Err(Error::ApplyFailed(
                    self.name().to_string(),
                    error.to_string(),
                ))
            }
        }
        .map_err(|error| Error::ApplyFailed(self.name().to_string(), error.to_string()))?;
        let coordinator = ContextCoordinator::new(Arc::new(database), store)
            .map_err(|error| Error::ApplyFailed(self.name().to_string(), error.to_string()))?;
        coordinator
            .recover_pending()
            .await
            .map_err(|error| Error::ApplyFailed(self.name().to_string(), error.to_string()))?;
        ctx.provide_key(CONTEXT, coordinator).await
    }
}
