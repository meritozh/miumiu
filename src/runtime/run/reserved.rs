//! Work start reservations participate in the owning work transaction. Claiming
//! is a separate CAS and returns the only process-local RunGuard for that ID.
use super::*;
use crate::runtime::execution::ExecutionInput;
use miumiu_core::WorkId;
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};

const NS_STARTS: &str = "runtime.work_starts";
const NS_WORK_SESSIONS: &str = "runtime.work_sessions";

#[derive(Clone, Serialize, Deserialize)]
struct StartRecord {
    input: ExecutionInput,
    claimed: bool,
}

pub(crate) struct ReservedRunCommit {
    state: Arc<StateStore>,
    mutations: Vec<NamespacedStateMutation>,
}
impl ReservedRunCommit {
    pub(crate) fn apply_with(
        &self,
        state: &Arc<StateStore>,
        mut mutations: Vec<NamespacedStateMutation>,
    ) -> mmdb::core::Result<()> {
        if !Arc::ptr_eq(state, &self.state)
            || mutations
                .iter()
                .any(|m| matches!(m.namespace(), NS_RUNS | NS_STARTS | NS_WORK_SESSIONS))
        {
            return Err(mmdb::core::Error::InvalidArgument(
                "run reservation belongs to another store or namespace".into(),
            ));
        }
        mutations.extend(self.mutations.clone());
        state.apply_namespaced(mutations)
    }
}

pub(crate) enum ReservedStart {
    Started(RunGuard),
    Existing(RunRecord),
}

impl RunEngine {
    pub(crate) fn shares_state(&self, state: &Arc<StateStore>) -> bool {
        Arc::ptr_eq(&self.store.shared_state(), state)
    }
    pub(crate) fn reserve_work(&self, input: &ExecutionInput) -> anyhow::Result<ReservedRunCommit> {
        input.model_text()?;
        let run = &input.run;
        anyhow::ensure!(
            run.step_id == 0 && run.parent_run_id.is_none(),
            "root work reservation requires a root run"
        );
        let work = run.work.expect("validated work input");
        let state = self.store.shared_state();
        let mut mutations = Vec::new();
        if let Some(owner) = self.work_session_owner(&run.thread_id)? {
            anyhow::ensure!(owner == work.work_id, "session belongs to another work");
        } else {
            anyhow::ensure!(
                state.get(NS_WORK_SESSIONS, &run.thread_id)?.is_none(),
                "session is already claimed by chat"
            );
            // A work cannot take over an existing ordinary chat session.
            anyhow::ensure!(
                state
                    .get("runtime.chat_sessions", &run.thread_id)?
                    .is_none(),
                "session already belongs to chat"
            );
            mutations.push(put(NS_WORK_SESSIONS, &run.thread_id, &work.work_id, 0)?);
        }
        mutations.push(put(NS_RUNS, &run.run_id, &initial_record(run), 0)?);
        mutations.push(put(
            NS_STARTS,
            &run.run_id,
            &StartRecord {
                input: input.clone(),
                claimed: false,
            },
            0,
        )?);
        Ok(ReservedRunCommit { state, mutations })
    }

    pub(crate) fn work_session_owner(&self, session: &str) -> anyhow::Result<Option<WorkId>> {
        self.store.work_session_owner(session)
    }

    pub(crate) fn interrupt_unclaimed(&self, input: &ExecutionInput) -> anyhow::Result<()> {
        let state = self.store.shared_state();
        let id = &input.run.run_id;
        let row = state
            .get(NS_STARTS, id)?
            .ok_or_else(|| anyhow::anyhow!("missing reservation"))?;
        let start: StartRecord = serde_json::from_value(row.value)?;
        anyhow::ensure!(start.input == *input, "invalid unclaimed run identity");
        if start.claimed {
            return Ok(());
        }
        let run = state
            .get(NS_RUNS, id)?
            .ok_or_else(|| anyhow::anyhow!("missing reserved run"))?;
        let mut rec: RunRecord = serde_json::from_value(run.value)?;
        if rec.status != RunStatus::Running {
            return Ok(());
        }
        // CAS the unchanged claim together with the terminal run: competing
        // claimers must re-read it, and the ledger still says never started.
        rec.status = RunStatus::Interrupted;
        rec.updated_at_ts = now_u64();
        rec.completed_at_ts = Some(rec.updated_at_ts);
        rec.error = Some("admission ended before execution started".into());
        state.apply_namespaced(vec![
            put(NS_STARTS, id, &start, row.revision)?,
            put(NS_RUNS, id, &rec, run.revision)?,
        ])?;
        Ok(())
    }
    pub(crate) fn work_claimed(&self, input: &ExecutionInput) -> anyhow::Result<bool> {
        let entry = self
            .store
            .shared_state()
            .get(NS_STARTS, &input.run.run_id)?
            .ok_or_else(|| anyhow::anyhow!("work reservation missing"))?;
        let start: StartRecord = serde_json::from_value(entry.value)?;
        anyhow::ensure!(start.input == *input, "run manifest conflict");
        self.store.shared_state().confirm_durable()?;
        Ok(start.claimed)
    }

    pub(crate) fn reserved_input(&self, run_id: &str) -> anyhow::Result<ExecutionInput> {
        let entry = self
            .store
            .shared_state()
            .get(NS_STARTS, run_id)?
            .ok_or_else(|| anyhow::anyhow!("run has no work reservation"))?;
        Ok(serde_json::from_value::<StartRecord>(entry.value)?.input)
    }

    pub(crate) fn begin_reserved(
        &self,
        input: &ExecutionInput,
        mut owner_mutations: Vec<NamespacedStateMutation>,
    ) -> anyhow::Result<ReservedStart> {
        let state = self.store.shared_state();
        let entry = state
            .get(NS_STARTS, &input.run.run_id)?
            .ok_or_else(|| anyhow::anyhow!("run has no work reservation"))?;
        let mut start: StartRecord = serde_json::from_value(entry.value)?;
        anyhow::ensure!(
            start.input == *input,
            "run reservation identity or input manifest conflict"
        );
        let record = self
            .get_run(&input.run.run_id)?
            .ok_or_else(|| anyhow::anyhow!("reserved run is missing"))?;
        anyhow::ensure!(
            record.work == input.run.work
                && record.thread_id == input.run.thread_id
                && record.feature_digest == input.run.feature_digest,
            "reserved run identity is inconsistent"
        );
        state.confirm_durable()?;
        if start.claimed || record.status != RunStatus::Running {
            return Ok(ReservedStart::Existing(record));
        }
        start.claimed = true;
        anyhow::ensure!(
            owner_mutations
                .iter()
                .all(|m| !matches!(m.namespace(), NS_STARTS | NS_RUNS | NS_WORK_SESSIONS)),
            "claim owner mutation overlaps run namespace"
        );
        owner_mutations.push(put(NS_STARTS, &input.run.run_id, &start, entry.revision)?);
        match state.apply_namespaced(owner_mutations) {
            Ok(()) => Ok(ReservedStart::Started(RunGuard {
                engine: self.clone(),
                context: input.run.clone(),
                record,
                active_step: None,
                next_step_id: 1,
                finalized: false,
            })),
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => Ok(ReservedStart::Existing(
                self.get_run(&input.run.run_id)?
                    .ok_or_else(|| anyhow::anyhow!("claimed run disappeared"))?,
            )),
            // No guard is returned following an uncertain claim. Recovery must
            // reconcile this identity instead of dispatching it again.
            Err(error) => Err(error.into()),
        }
    }
}

fn put(
    namespace: &str,
    key: &str,
    value: &impl Serialize,
    expected: u64,
) -> anyhow::Result<NamespacedStateMutation> {
    Ok(NamespacedStateMutation::new(
        namespace,
        StateMutation::Put {
            key: key.as_bytes().to_vec(),
            value: serde_json::to_value(value)?,
            expected_revision: Some(expected),
        },
    ))
}
