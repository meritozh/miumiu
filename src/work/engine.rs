use super::execution::WorkControl;
use super::{contracts::*, model::*, store::*, transition};
use crate::runtime::store::RuntimeStore;
use base64::Engine as _;
use miumiu_core::WorkId;
use mmdb::context::{ContextAccess, HistoryKind, InformationKind, RecordPin, MAX_CONTEXT_SOURCES};
use mmdb::native_memory::{Actor, MemoryDatabase, OperationId};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

/// Synchronous work commands and bounded queries. Call from a blocking thread
/// when used by an async transport. Only this module writes work records.
pub struct WorkEngine {
    pub(crate) store: WorkStore,
    pub(super) runtime: Arc<RuntimeStore>,
    pub(super) context: Arc<MemoryDatabase>,
    pub(super) access: ContextAccess,
    pub(super) control: Mutex<std::collections::HashMap<WorkId, Arc<Mutex<WorkControl>>>>,
    defaults: WorkBudget,
    pub(super) activity: Arc<crate::runtime::blocking::BlockingTasks>,
}

#[derive(Serialize, Deserialize)]
struct ListCursor {
    phase: Option<WorkPhase>,
    key: String,
}

impl WorkEngine {
    pub fn new(
        runtime: Arc<RuntimeStore>,
        context: Arc<MemoryDatabase>,
        owner: &str,
    ) -> WorkResult<Self> {
        Self::with_budget(runtime, context, owner, WorkBudget::default())
    }

    pub fn with_budget(
        runtime: Arc<RuntimeStore>,
        context: Arc<MemoryDatabase>,
        owner: &str,
        defaults: WorkBudget,
    ) -> WorkResult<Self> {
        let access = ContextAccess::new(owner, Actor::System);
        context
            .context(access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let store = WorkStore::open(runtime.shared_state(), owner)?;
        Ok(Self {
            store,
            runtime,
            context,
            access,
            control: Mutex::new(Default::default()),
            defaults,
            activity: Arc::default(),
        })
    }

    pub fn create(&self, user: &UserAuthority, request: CreateWork) -> WorkResult<WorkReceipt> {
        let digest = digest(&("create", &user.source, &request))?;
        if let Some(receipt) = self.store.replay(request.operation_id, &digest)? {
            return Ok(receipt);
        }
        self.verify_user(user)?;
        if let Some(related) = request.related_work {
            self.store.work(related)?;
        }
        let mut request = request;
        request.spec.mandate.budget.inherit(&self.defaults);
        let change = transition::create(&request, user, now_ms())?;
        self.commit(None, &change, request.operation_id, &digest)
    }

    pub fn command(&self, user: &UserAuthority, request: WorkCommand) -> WorkResult<WorkReceipt> {
        let gate = self.gate(request.work_id);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let operation = request.operation_id;
        let result = self.command_locked(user, request);
        self.refresh_control(&mut control, operation, &result);
        result
    }

    fn command_locked(
        &self,
        user: &UserAuthority,
        request: WorkCommand,
    ) -> WorkResult<WorkReceipt> {
        let digest = digest(&("user_command", &user.source, &request))?;
        if let Some(receipt) = self.store.replay(request.operation_id, &digest)? {
            return Ok(receipt);
        }
        self.verify_user(user)?;
        let snapshot = self.snapshot(request.work_id, request.expected_revision)?;
        let mut change = transition::user(&snapshot, &request.action, user, now_ms())?;
        let mut reconciliation = match &request.action {
            UserAction::ReconcileChild { child, observation } => {
                Some((child.clone(), observation.clone()))
            }
            _ => None,
        };
        for record in &mut change.records {
            if let RecordChange::Attention(attention) = record {
                if let (Some(child), AttentionStatus::Answered { source, .. }) =
                    (&attention.value.child, &attention.value.status)
                {
                    let answer = super::graphs::read_decision(self, source, child)?;
                    attention.value.child_answer = Some(answer);
                    if child.reason
                        == crate::runtime::graph::model::GraphSuspensionReason::EffectUnknown
                    {
                        reconciliation = Some((
                            child.clone(),
                            if answer {
                                ChildEffectObservation::Occurred
                            } else {
                                ChildEffectObservation::Absent
                            },
                        ));
                    }
                }
            }
        }
        if change.state.spec_revision != snapshot.state.spec_revision
            || matches!(request.action, UserAction::Cancel)
        {
            self.retire_withdrawn_children(&mut change)?;
        }
        if let Some((child, observation)) = reconciliation {
            change.child_checkpoint = crate::runtime::graph::engine::reconcile_work_child(
                &crate::runtime::graph::GraphStore::new(self.runtime.clone()),
                snapshot.state.work_id,
                snapshot.state.cycle_no,
                &child,
                &observation,
                &user.source,
            )
            .map_err(|_| {
                WorkError::Invalid("child no longer matches the unresolved work attempt")
            })?;
            if change
                .state
                .recovery
                .contains(&RecoveryReason::UnknownEffects)
                && self.child_explains_unknown(&snapshot.state, &child)?
            {
                change
                    .state
                    .recovery
                    .remove(&RecoveryReason::UnknownEffects);
            }
        }
        if matches!(
            request.action,
            UserAction::ArchiveEnvironment | UserAction::CleanEnvironment
        ) {
            self.check_child_settlement(&snapshot.state)?;
            self.maintain_environment(
                request.work_id,
                matches!(request.action, UserAction::CleanEnvironment),
            )?;
        }
        if matches!(request.action, UserAction::Accept { .. })
            && super::CodingProject::from_resources(&snapshot.spec.definition.mandate.resources)
                .is_some()
        {
            let delivery = snapshot.delivery.as_ref().ok_or(WorkError::NotFound)?;
            super::coding_tools::check_delivery(&self.store, request.work_id, &delivery.artifacts)?;
        }
        self.commit(
            Some(&snapshot.state),
            &change,
            request.operation_id,
            &digest,
        )
    }

    /// Runtime facts, never a user/model-deserializable command surface. The
    /// execution adapter must supply the durable owning binding; A2 connects
    /// the corresponding non-serializable dispatch authority.
    pub(crate) fn internal(&self, request: InternalCommand) -> WorkResult<WorkReceipt> {
        let gate = self.gate(request.work_id);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let operation = request.operation_id;
        let result = self.internal_locked(request);
        self.refresh_control(&mut control, operation, &result);
        result
    }

    pub(super) fn internal_locked(&self, request: InternalCommand) -> WorkResult<WorkReceipt> {
        let digest = if matches!(request.action, InternalAction::Report { .. }) {
            // A report's stable invocation owns its content. A retry may read
            // a later work revision after the original acknowledgement was lost.
            digest(&(
                "runtime_report",
                request.operation_id,
                request.work_id,
                &request.action,
            ))?
        } else {
            digest(&("runtime_fact", &request))?
        };
        if let Some(receipt) = self.store.replay(request.operation_id, &digest)? {
            return Ok(receipt);
        }
        let mut snapshot = self.snapshot(request.work_id, request.expected_revision)?;
        self.load_execution(&mut snapshot, &request.action)?;
        self.verify_execution_sources(&snapshot, &request.action)?;
        if matches!(&request.action,InternalAction::Report{proposal,..} if !matches!(proposal.next,ReportNext::NeedDecision{child:Some(_),..}))
        {
            self.check_child_settlement(&snapshot.state)?;
        }
        let mut current = true;
        if super::CodingProject::from_resources(&snapshot.spec.definition.mandate.resources)
            .is_some()
        {
            if let InternalAction::Report { proposal, .. } = &request.action {
                if matches!(proposal.next, ReportNext::Deliver) {
                    super::coding_tools::check_delivery(
                        &self.store,
                        request.work_id,
                        &proposal.artifacts,
                    )?;
                }
            }
            if matches!(&request.action, InternalAction::FinishRound { .. }) {
                if let Some(report) = &snapshot.report {
                    if matches!(report.draft.next, ReportNext::Deliver) {
                        current = super::coding_tools::check_delivery(
                            &self.store,
                            request.work_id,
                            &report.draft.artifacts,
                        )
                        .is_ok();
                    }
                }
            }
        }
        let mut change = transition::internal(&snapshot, &request.action, now_ms(), current)?;
        if matches!(request.action, InternalAction::FinishRound { .. }) {
            self.retire_withdrawn_children(&mut change)?;
        }
        if !current
            && change
                .state
                .recovery
                .remove(&RecoveryReason::SourceUnavailable)
        {
            change
                .state
                .recovery
                .insert(RecoveryReason::EnvironmentChanged);
        }
        let result = self.commit(
            Some(&snapshot.state),
            &change,
            request.operation_id,
            &digest,
        );
        // Actual termination remains a fact if a source was withdrawn after
        // report submission. Settle the round without publishing its delivery.
        if matches!(request.action, InternalAction::FinishRound { .. })
            && matches!(
                result,
                Err(WorkError::SourceUnavailable(_) | WorkError::LimitExceeded)
            )
        {
            let change = transition::internal(&snapshot, &request.action, now_ms(), false)?;
            return self.commit(
                Some(&snapshot.state),
                &change,
                request.operation_id,
                &digest,
            );
        }
        result
    }

    pub fn query(&self, query: WorkQuery) -> WorkResult<WorkQueryResult> {
        match query {
            WorkQuery::PendingAttention { after, limit } => {
                let page = self
                    .store
                    .index_page("attention/", after.as_deref(), limit)?;
                let items = page
                    .items
                    .into_iter()
                    .map(|s| self.view(s))
                    .collect::<WorkResult<Vec<_>>>()?;
                Ok(WorkQueryResult::List(Page {
                    items,
                    next: page.next,
                }))
            }
            WorkQuery::Get(id) => Ok(WorkQueryResult::Work(self.view(self.store.work(id)?)?)),
            WorkQuery::List {
                phase,
                after,
                limit,
            } => {
                let after = after
                    .map(|token| {
                        if token.len() > 1024 {
                            return Err(WorkError::LimitExceeded);
                        }
                        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(token)
                            .map_err(|_| WorkError::Invalid("invalid list cursor"))?;
                        let cursor: ListCursor = serde_json::from_slice(&bytes)
                            .map_err(|_| WorkError::Invalid("invalid list cursor"))?;
                        if cursor.phase != phase {
                            return Err(WorkError::Invalid("cursor belongs to another query"));
                        }
                        Ok(cursor.key)
                    })
                    .transpose()?;
                // Source availability can change without a work mutation. Apply
                // phase filtering to the same live projection as Get, within
                // one bounded all-work page; an empty page may have a cursor.
                let page = self.store.list(after.as_deref(), limit)?;
                let mut items = Vec::new();
                for state in page.items {
                    let view = self.view(state)?;
                    if phase.is_none_or(|phase| phase == view.phase) {
                        items.push(view);
                    }
                }
                let next = page
                    .next
                    .map(|key| {
                        serde_json::to_vec(&ListCursor { phase, key }).map(|bytes| {
                            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
                        })
                    })
                    .transpose()?;
                Ok(WorkQueryResult::List(Page { items, next }))
            }
            WorkQuery::Changes { after, limit } => {
                let cursor = format!("change/{after:020}");
                Ok(WorkQueryResult::Events(sequence_page(self.store.page(
                    "change/",
                    Some(&cursor),
                    limit,
                )?)?))
            }
            WorkQuery::Events {
                work_id,
                after,
                limit,
            } => {
                self.store.work(work_id)?;
                Ok(WorkQueryResult::Events(
                    self.numbered_page(work_id, "event", after, limit)?,
                ))
            }
            WorkQuery::Inputs {
                work_id,
                after,
                limit,
            } => {
                self.store.work(work_id)?;
                Ok(WorkQueryResult::Inputs(
                    self.numbered_page(work_id, "input", after, limit)?,
                ))
            }
            WorkQuery::Deliveries {
                work_id,
                after,
                limit,
            } => {
                self.store.work(work_id)?;
                Ok(WorkQueryResult::Deliveries(
                    self.numbered_page(work_id, "delivery", after, limit)?,
                ))
            }
            WorkQuery::Cycles {
                work_id,
                after,
                limit,
            } => {
                self.store.work(work_id)?;
                Ok(WorkQueryResult::Cycles(
                    self.numbered_page(work_id, "cycle", after, limit)?,
                ))
            }
            WorkQuery::Attention {
                work_id,
                after,
                limit,
            } => {
                self.store.work(work_id)?;
                Ok(WorkQueryResult::Attention(self.numbered_page(
                    work_id,
                    "attention",
                    after,
                    limit,
                )?))
            }
        }
    }

    pub(crate) fn ready(&self, after: Option<&str>, limit: usize) -> WorkResult<Page<WorkView>> {
        let page = self.store.ready(after, limit)?;
        let mut items = Vec::new();
        for state in page.items {
            let view = self.view(state)?;
            if view.sources_available && view.recovery.is_empty() {
                items.push(view);
            }
        }
        Ok(Page {
            items,
            next: page.next,
        })
    }

    fn numbered_page<T: serde::de::DeserializeOwned>(
        &self,
        id: WorkId,
        kind: &str,
        after: u64,
        limit: usize,
    ) -> WorkResult<Page<T, u64>> {
        let prefix = format!("work/{id}/{kind}/");
        sequence_page(
            self.store
                .page(&prefix, Some(&numbered(id, kind, after)), limit)?,
        )
    }

    pub(super) fn snapshot(&self, id: WorkId, expected_revision: u64) -> WorkResult<Snapshot> {
        let state = self.store.work(id)?;
        if state.revision != expected_revision {
            return Err(WorkError::RevisionConflict {
                expected: expected_revision,
                actual: state.revision,
            });
        }
        let spec = self.store.spec(id, state.spec_revision)?;
        let cycle: Stored<WorkCycle> =
            self.store.require(&numbered(id, "cycle", state.cycle_no))?;
        let attention = state
            .attention
            .map(|number| self.store.require(&numbered(id, "attention", number)))
            .transpose()?;
        let delivery = state
            .current_delivery
            .map(|number| {
                self.store
                    .require::<Delivery>(&numbered(id, "delivery", number))
                    .map(|v| v.value)
            })
            .transpose()?;
        Ok(Snapshot {
            state,
            spec,
            cycle,
            attention,
            delivery,
            round: None,
            report: None,
            inputs: Vec::new(),
            seen_evidence: BTreeSet::new(),
        })
    }

    pub(super) fn load_execution(
        &self,
        snapshot: &mut Snapshot,
        action: &InternalAction,
    ) -> WorkResult<()> {
        let id = snapshot.state.work_id;
        let (run, requested_inputs) = match action {
            InternalAction::ReserveRound { run_id, inputs, .. } => (run_id, Some(inputs)),
            InternalAction::DeliverInputs { run_id, .. }
            | InternalAction::Report { run_id, .. }
            | InternalAction::RetireUnclaimed { run_id, .. }
            | InternalAction::ParkRecoveredChild { run_id, .. }
            | InternalAction::FinishRound { run_id, .. } => (run_id, None),
            _ => return Ok(()),
        };
        transition::valid_identity(run)?;
        snapshot.round = self.store.get(&round_key(id, run))?;
        snapshot.report = self
            .store
            .get::<ReportProposal>(&report_key(id, run))?
            .map(|stored| stored.value);
        let inputs = requested_inputs.or_else(|| snapshot.round.as_ref().map(|r| &r.value.inputs));
        if let Some(inputs) = inputs {
            transition::bounded_unique(inputs, MAX_ROUND_INPUTS)?;
            snapshot.inputs = inputs
                .iter()
                .map(|n| self.store.require(&numbered(id, "input", *n)))
                .collect::<WorkResult<_>>()?;
        }
        if let (Some(round), Some(report)) = (&snapshot.round, &snapshot.report) {
            if round.value.binding != report.binding
                || round.value.spec_revision != report.spec_revision
                || round.value.run_id != report.run_id
            {
                return Err(WorkError::Corrupt(
                    "report does not belong to its round".into(),
                ));
            }
            let mut candidates = report
                .draft
                .new_sources
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            candidates.extend(report.draft.artifacts.iter().map(|a| a.artifact.clone()));
            if candidates.len() > MAX_CONTEXT_SOURCES {
                return Err(WorkError::LimitExceeded);
            }
            for pin in candidates {
                if self
                    .store
                    .get::<ProgressEvidence>(&evidence_key(
                        id,
                        round.value.binding.cycle_no,
                        &pin,
                    )?)?
                    .is_some()
                {
                    snapshot.seen_evidence.insert(pin);
                }
            }
        }
        Ok(())
    }

    fn verify_user(&self, user: &UserAuthority) -> WorkResult<()> {
        let context = self
            .context
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let header = context
            .inspect_header(&user.source)
            .map_err(WorkError::SourceUnavailable)?;
        let is_user_message = header
            .history
            .as_ref()
            .is_some_and(|h| h.kind == HistoryKind::UserMessage)
            && matches!(
                header.provenance.actor,
                Actor::System | Actor::User | Actor::Operator
            );
        let is_user_instruction = header.information == InformationKind::Instruction
            && matches!(header.provenance.actor, Actor::User | Actor::Operator);
        if !is_user_message && !is_user_instruction {
            return Err(WorkError::Unauthorized);
        }
        Ok(())
    }

    pub(super) fn verify_execution_sources(
        &self,
        snapshot: &Snapshot,
        action: &InternalAction,
    ) -> WorkResult<()> {
        let context = self
            .context
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        match action {
            InternalAction::ReserveRound { binding, .. } => {
                let assignment: Assignment = self
                    .store
                    .require::<Assignment>(&format!(
                        "work/{}/assignment/{}",
                        binding.work_id, binding.assignment_id
                    ))?
                    .value;
                if assignment.binding != *binding
                    || assignment.feature_digest != snapshot.spec.definition.mandate.features.digest
                {
                    return Err(WorkError::StaleExecution);
                }
            }
            InternalAction::DeliverInputs {
                binding,
                run_id,
                history,
            } => {
                let header = context
                    .inspect_header(history)
                    .map_err(WorkError::SourceUnavailable)?;
                let assignment: Assignment = self
                    .store
                    .require::<Assignment>(&format!(
                        "work/{}/assignment/{}",
                        binding.work_id, binding.assignment_id
                    ))?
                    .value;
                if assignment.binding != *binding
                    || header.provenance.run.as_deref() != Some(run_id)
                    || !header.history.as_ref().is_some_and(|h| {
                        h.kind == HistoryKind::Notice && h.session == assignment.session_id
                    })
                    || snapshot
                        .inputs
                        .iter()
                        .any(|input| !header.sources.contains(&input.value.source))
                {
                    return Err(WorkError::Invalid(
                        "input history does not match this execution manifest",
                    ));
                }
            }
            InternalAction::Report {
                run_id, proposal, ..
            } => {
                let header = context
                    .inspect_header(&proposal.report)
                    .map_err(WorkError::SourceUnavailable)?;
                if header.provenance.run.as_deref() != Some(run_id) {
                    return Err(WorkError::Invalid("report was not saved by this execution"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn commit(
        &self,
        previous: Option<&WorkState>,
        change: &Change,
        operation: OperationId,
        digest: &str,
    ) -> WorkResult<WorkReceipt> {
        self.commit_reserved(previous, change, operation, digest, None)
    }

    pub(super) fn commit_reserved(
        &self,
        previous: Option<&WorkState>,
        change: &Change,
        operation: OperationId,
        digest: &str,
        reservation: Option<&crate::runtime::run::ReservedRunCommit>,
    ) -> WorkResult<WorkReceipt> {
        if change.required_sources.len() > MAX_CONTEXT_SOURCES {
            return Err(WorkError::LimitExceeded);
        }
        let sources = change.required_sources.iter().cloned().collect::<Vec<_>>();
        for _ in 0..8 {
            // Never hold a state write lock while entering context. All payload
            // inspection happened before this short guarded transaction.
            let context = self
                .context
                .context(self.access.clone())
                .map_err(WorkError::SourceUnavailable)?;
            let guard = context
                .validate_current_guard(&sources, None, None)
                .map_err(WorkError::SourceUnavailable)?;
            let result = self
                .store
                .commit(previous, change, operation, digest, reservation)?;
            drop(guard);
            match result {
                CommitResult::Committed(receipt) => return Ok(receipt),
                CommitResult::CursorConflict => continue,
                CommitResult::OperationConflict => {
                    return self.store.replay(operation, digest)?.ok_or_else(|| {
                        WorkError::Corrupt("committed operation receipt disappeared".into())
                    });
                }
            }
        }
        Err(WorkError::Busy)
    }

    pub(super) fn view(&self, state: WorkState) -> WorkResult<WorkView> {
        let spec = self.store.spec(state.work_id, state.spec_revision)?;
        let mut sources: BTreeSet<RecordPin> = spec.sources();
        sources.extend(
            state
                .personal_goal
                .iter()
                .filter_map(|g| g.review_source.clone()),
        );
        if let Some(version) = state.current_delivery {
            let delivery: Delivery = self
                .store
                .require::<Delivery>(&numbered(state.work_id, "delivery", version))?
                .value;
            sources.extend(delivery.sources());
        }
        let mut view = state.view(spec);
        view.usage = self.store.usage(state.work_id)?;
        let mut usage = view.usage.clone();
        if state.active_run.is_some() {
            usage.open_segments = 0;
        }
        // Exhausted execution allowance blocks the next dispatch. It must not
        // conceal an already-produced delivery or an outstanding human question.
        if state.outcome.is_none()
            && state.active_run.is_none()
            && state.current_delivery.is_none()
            && state.attention.is_none()
        {
            if let Some(reason) = usage.blocked(&view.spec.definition.mandate.budget) {
                view.recovery.insert(reason);
                if view.pause.is_none() {
                    view.phase = WorkPhase::NeedsRecovery;
                }
            }
        }
        let context = self
            .context
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        match context.validate_current(&sources.into_iter().collect::<Vec<_>>(), None) {
            Ok(()) => {}
            Err(
                mmdb::context::ContextError::Unavailable(_)
                | mmdb::context::ContextError::NotFound(_)
                | mmdb::context::ContextError::AccessDenied,
            ) => {
                view.sources_available = false;
                if view.outcome.is_none() {
                    view.recovery.insert(RecoveryReason::SourceUnavailable);
                    if view.pause.is_none() {
                        view.phase = WorkPhase::NeedsRecovery;
                    }
                }
            }
            Err(error) => return Err(WorkError::SourceUnavailable(error)),
        }
        Ok(view)
    }
}

pub(super) fn digest<T: Serialize>(value: &T) -> WorkResult<String> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_COMMAND_BYTES {
        return Err(WorkError::LimitExceeded);
    }
    let mut hash = blake3::Hasher::new();
    hash.update(b"miumiu.work.command.v1\0");
    hash.update(&bytes);
    Ok(hash.finalize().to_hex().to_string())
}

pub(super) fn now_ms() -> u64 {
    mmdb::now_ms().max(0) as u64
}

fn sequence_page<T>(page: Page<T>) -> WorkResult<Page<T, u64>> {
    let next = page
        .next
        .map(|key| {
            key.rsplit('/')
                .next()
                .unwrap_or("")
                .parse::<u64>()
                .map_err(|_| WorkError::Corrupt("invalid sequence cursor".into()))
        })
        .transpose()?;
    Ok(Page {
        items: page.items,
        next,
    })
}
