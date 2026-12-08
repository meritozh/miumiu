//! One frozen proposal per human message. Each item owns its own atomic work
//! command and receipt; there is deliberately no cross-work transaction.
use super::*;
use super::{
    context::{operation, put},
    runtime::IntakeRequest,
};
use crate::runtime::{
    context::{ContextCoordinator, UserTurnHandle},
    conversation::*,
};
use miumiu_core::WorkId;
use mmdb::{context::WriteReceipt, native_memory::OperationId};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};

const NS: &str = "runtime.work_front_intake_v1";
const DIALOGUE_NS: &str = "runtime.work_dialogue_v1";
const MAX_ITEMS: usize = 8;
const MAX_REFERENCES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PresentedWork {
    pub work_id: WorkId,
    pub revision: u64,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub delivery: Option<u64>,
    pub attention: Option<AttentionVersion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DialogueEntry {
    dialogue_revision: u64,
    original: mmdb::context::RecordPin,
    epoch: u64,
    presentation: WriteReceipt,
    reference: PresentedWork,
    association: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct DialogueBasis {
    pub associated: Vec<WorkId>,
    pub presented: Vec<PresentedWork>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeProposal {
    pub items: Vec<IntakeItem>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeItem {
    /// Explanation tied to this input, not an authorization flag.
    pub basis: String,
    pub action: IntakeAction,
    #[serde(default)]
    pub work_id: Option<WorkId>,
    #[serde(default)]
    pub expected_revision: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum IntakeAction {
    Create {
        spec: ResearchSpec,
        #[serde(default)]
        related_work: Option<WorkId>,
        #[serde(default)]
        related_artifacts: Vec<mmdb::context::RecordPin>,
    },
    FollowUp {
        #[serde(default)]
        amendment: Option<SpecAmendment>,
        purpose: InputPurpose,
        resume: bool,
        #[serde(default)]
        answer: Option<AttentionVersion>,
    },
    Pause,
    Resume,
    Cancel,
    Retry,
    Accept {
        cycle_no: u64,
        spec_revision: u64,
        delivery_version: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum IntakeOutcome {
    NotSubmitted {
        operation_id: OperationId,
    },
    Succeeded {
        operation_id: OperationId,
        receipt: WorkReceipt,
        view: Box<WorkView>,
        notice: String,
        at_ms: u64,
    },
    Failed {
        operation_id: OperationId,
        error: String,
    },
    Unknown {
        operation_id: OperationId,
        error: String,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrozenProposal {
    dialogue_revision: u64,
    session: String,
    epoch: u64,
    version: u32,
    digest: String,
    original: mmdb::context::RecordPin,
    proposal: IntakeProposal,
    resolved: Vec<IntakeRequest>,
    outcomes: Vec<IntakeOutcome>,
}

pub(crate) struct WorkIntake {
    #[cfg(test)]
    pub(super) fail_after_command: std::sync::atomic::AtomicBool,
    pub(super) runtime: Arc<WorkRuntime>,
    pub(super) context: Arc<ContextCoordinator>,
    pub(super) gate: tokio::sync::Mutex<()>,
}
impl WorkIntake {
    pub(crate) fn new(runtime: Arc<WorkRuntime>, context: Arc<ContextCoordinator>) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(test)]
            fail_after_command: false.into(),
            runtime,
            context,
            gate: tokio::sync::Mutex::new(()),
        })
    }

    pub(crate) async fn submit(
        self: &Arc<Self>,
        handle: &UserTurnHandle,
        proposal: IntakeProposal,
    ) -> anyhow::Result<Vec<IntakeOutcome>> {
        let _gate = self.gate.lock().await;
        handle.validate(handle.scope(), Some(handle.run())).await?;
        let basis = self.basis(handle)?;
        let encoded = serde_json::to_vec(&proposal)?;
        anyhow::ensure!(
            encoded.len() <= MAX_COMMAND_BYTES
                && !proposal.items.is_empty()
                && proposal.items.len() <= MAX_ITEMS,
            "proposal must contain 1..=8 bounded items"
        );
        let digest = blake3::hash(&encoded).to_hex().to_string();
        let key = message_key(handle.session_id(), handle.message_id());
        let state = self.runtime.store.state.clone();
        let old = state.get(NS, &key)?;
        let (mut frozen, mut revision) = if let Some(entry) = old {
            let frozen: FrozenProposal = serde_json::from_value(entry.value)?;
            anyhow::ensure!(frozen.version == 2, "unsupported proposal version");
            anyhow::ensure!(frozen.digest == digest && &frozen.original == handle.original(), "this message already froze a different proposal; corrections need a new human message");
            (frozen, entry.revision)
        } else {
            let mut targeted = BTreeSet::new();
            let mut resolved = Vec::new();
            for (index, item) in proposal.items.iter().enumerate() {
                anyhow::ensure!(
                    !item.basis.trim().is_empty() && item.basis.len() <= 8192,
                    "each item needs its interpretation of the human instruction"
                );
                let op = item_operation(handle.session_id(), handle.message_id(), index);
                let request = if let IntakeAction::Create {
                    spec,
                    related_work,
                    related_artifacts,
                } = &item.action
                {
                    anyhow::ensure!(
                        item.work_id.is_none() && item.expected_revision.is_none(),
                        "create cannot also target existing work"
                    );
                    if related_work.is_some() {
                        anyhow::ensure!(
                            !related_artifacts.is_empty(),
                            "related work needs exact prior artifact references"
                        );
                    }
                    anyhow::ensure!(
                        spec.personal_goal.is_none(),
                        "a personal goal and schedule require a user-supplied plan"
                    );
                    anyhow::ensure!(
                        spec.harness.is_default(),
                        "select a Work harness through the authorized Work form or CLI"
                    );
                    let mut spec = spec.clone();
                    // Natural source URLs name their origin, never all of the web.
                    for origin in &mut spec.web_origins {
                        *origin = source_origin(origin)?;
                    }
                    IntakeRequest::Create(WorkCreateRequest {
                        related_artifacts: related_artifacts.clone(),
                        operation_id: op,
                        spec,
                        related_work: *related_work,
                    })
                } else {
                    let work = item
                        .work_id
                        .or_else(|| (basis.associated.len() == 1).then(|| basis.associated[0]))
                        .ok_or_else(|| {
                            anyhow::anyhow!("work target is ambiguous; ask which work")
                        })?;
                    anyhow::ensure!(
                        targeted.insert(work),
                        "one action item per work; combine follow-up changes"
                    );
                    self.validate_version(handle, &basis, work, &item.action)?;
                    let expected_revision = item.expected_revision.ok_or_else(|| {
                        anyhow::anyhow!("existing work needs its observed revision")
                    })?;
                    let action = item.action.user_action();
                    IntakeRequest::Command(
                        work,
                        WorkCommandRequest {
                            operation_id: op,
                            expected_revision,
                            text: handle.text().into(),
                            action,
                        },
                    )
                };
                if matches!(&request, IntakeRequest::Command(_,WorkCommandRequest{action:WorkUserAction::FollowUp{amendment:Some(a),..},..}) if a.shell.is_some() || a.personal_goal.is_some())
                {
                    anyhow::bail!("change shell authorization or personal plans through the authorized Work form or CLI");
                }
                resolved.push(self.runtime.normalize(request, handle.features())?);
            }
            let outcomes = resolved
                .iter()
                .map(|r| IntakeOutcome::NotSubmitted {
                    operation_id: r.operation(),
                })
                .collect();
            let frozen = FrozenProposal {
                dialogue_revision: handle.dialogue_revision(),
                session: handle.session_id().into(),
                epoch: handle.epoch(),
                version: 2,
                digest,
                original: handle.original().clone(),
                proposal,
                resolved,
                outcomes,
            };
            let index_key = session_index(handle.session_id());
            let previous = state.get(NS, &index_key)?;
            let mut messages: Vec<String> = previous
                .as_ref()
                .map(|e| serde_json::from_value(e.value.clone()))
                .transpose()?
                .unwrap_or_default();
            messages.retain(|k| k != &key);
            messages.push(key.clone());
            if messages.len() > 32 {
                messages.drain(..messages.len() - 32);
            }
            self.runtime.store.persist_intent(
                NS,
                vec![
                    put(key.clone(), &frozen, 0)?,
                    put(index_key, &messages, previous.map_or(0, |e| e.revision))?,
                ],
            )?;
            (frozen, 1)
        };
        for index in 0..frozen.resolved.len() {
            if matches!(
                frozen.outcomes[index],
                IntakeOutcome::NotSubmitted { .. } | IntakeOutcome::Unknown { .. }
            ) {
                handle.validate(handle.scope(), Some(handle.run())).await?;
                let runtime = self.runtime.clone();
                let request = frozen.resolved[index].clone();
                let operation_id = request.operation();
                let handle_owned = handle.clone();
                let result = self
                    .runtime
                    .blocking(move || {
                        Ok(runtime.submit_front(
                            handle_owned.features().clone(),
                            &handle_owned,
                            request,
                        ))
                    })
                    .await?;
                #[cfg(test)]
                if result.is_ok()
                    && self
                        .fail_after_command
                        .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    anyhow::bail!("injected loss after command commit");
                }
                frozen.outcomes[index] = match result {
                    Ok(receipt) => self.hydrate_receipt(operation_id, receipt)?,
                    Err(
                        error @ (WorkError::CommitUnknown { .. }
                        | WorkError::Storage(_)
                        | WorkError::Busy),
                    ) => IntakeOutcome::Unknown {
                        operation_id,
                        error: error.to_string(),
                    },
                    Err(error) => IntakeOutcome::Failed {
                        operation_id,
                        error: error.to_string(),
                    },
                };
                state.apply(NS, vec![put(key.clone(), &frozen, revision)?])?;
                revision += 1;
            }
            if let IntakeOutcome::Succeeded {
                view,
                notice,
                at_ms,
                ..
            } = &frozen.outcomes[index]
            {
                self.present_original(
                    handle.session_id(),
                    handle.original(),
                    handle.epoch(),
                    &format!("work-receipt-{}", frozen.resolved[index].operation()),
                    view,
                    notice.clone(),
                    true,
                    *at_ms,
                    None,
                )
                .await?;
            }
            // Unknown effects block later unsubmitted items in this attempt.
            if matches!(frozen.outcomes[index], IntakeOutcome::Unknown { .. }) {
                break;
            }
        }
        Ok(frozen.outcomes)
    }

    /// Reconcile only already accepted commands. Unsubmitted items are never
    /// advanced by reconnect, startup, or ordinary conversation reads.
    pub(crate) async fn repair_session(&self, session: &str) -> anyhow::Result<()> {
        let _gate = self.gate.lock().await;
        let state = &self.runtime.store.state;
        let messages: Vec<String> = state
            .get(NS, session_index(session))?
            .map(|e| serde_json::from_value(e.value))
            .transpose()?
            .unwrap_or_default();
        anyhow::ensure!(messages.len() <= 32, "dialogue repair index exceeds bound");
        for key in messages {
            self.repair_frozen(&key).await?;
        }
        Ok(())
    }

    async fn repair_frozen(&self, key: &str) -> anyhow::Result<Vec<IntakeOutcome>> {
        let state = &self.runtime.store.state;
        let Some(entry) = state.get(NS, key)? else {
            return Ok(vec![]);
        };
        let mut frozen: FrozenProposal = serde_json::from_value(entry.value)?;
        anyhow::ensure!(frozen.version == 2, "unsupported proposal version");
        let mut changed = false;
        for (index, request) in frozen.resolved.iter().enumerate() {
            if !matches!(
                frozen.outcomes[index],
                IntakeOutcome::Succeeded { .. } | IntakeOutcome::Failed { .. }
            ) {
                if let Some(receipt) = self.runtime.accepted_receipt(request.operation())? {
                    frozen.outcomes[index] =
                        self.hydrate_receipt(request.operation(), receipt)?;
                    changed = true;
                }
            }
        }
        if changed {
            state.apply(NS, vec![put(key.to_string(), &frozen, entry.revision)?])?;
        }
        // A cleared/undone original must not reappear as a fresh presentation.
        if self.runtime.context.validate(&frozen.original).is_ok()
            && self.context.availability_epoch().await? == frozen.epoch
            && self.context.dialogue_revision(&frozen.session)? == frozen.dialogue_revision
        {
            for (index, outcome) in frozen.outcomes.iter().enumerate() {
                if let IntakeOutcome::Succeeded {
                    view,
                    notice,
                    at_ms,
                    ..
                } = outcome
                {
                    self.present_original(
                        &frozen.session,
                        &frozen.original,
                        frozen.epoch,
                        &format!("work-receipt-{}", frozen.resolved[index].operation()),
                        view,
                        notice.clone(),
                        true,
                        *at_ms,
                        None,
                    )
                    .await?;
                }
            }
        }
        Ok(frozen.outcomes)
    }

    pub(crate) async fn receipts(
        &self,
        session: &str,
        message: &str,
    ) -> anyhow::Result<Vec<IntakeOutcome>> {
        let _gate = self.gate.lock().await;
        self.repair_frozen(&message_key(session, message)).await
    }

    pub(super) fn receipt_text(
        &self,
        view: &WorkView,
        receipt: &WorkReceipt,
    ) -> WorkResult<String> {
        let goal = view.spec.definition.goal.as_str();
        let requirements = view
            .spec
            .definition
            .requirements
            .iter()
            .map(|r| r.description.as_str())
            .collect::<Vec<_>>();
        let resources = view
            .spec
            .definition
            .mandate
            .resources
            .iter()
            .filter_map(|r| match r {
                WorkResource::Directory { path, .. } => Some(path.display().to_string()),
                WorkResource::WebOrigin { origin } => Some(origin.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let active_time = view
            .spec
            .definition
            .mandate
            .budget
            .max_active_ms
            .map(|ms| {
                if ms % 1000 == 0 {
                    format!("\n累计活跃时间上限：{} 秒", ms / 1000)
                } else {
                    format!("\n累计活跃时间上限：{ms} 毫秒")
                }
            })
            .unwrap_or_default();
        Ok(format!("已受理工作 {}\n{}\n资料：{}\n交付要求：{}\n完成约定：{}{active_time}\n当前状态：{:?}\n受理版本：{}；cycle={} spec={}{}",
            view.work_id,goal,resources.join("、"),requirements.join("；"),
            if view.spec.definition.completion==CompletionPolicy::HumanReview {"人工验收"}else{"交付即完成"},view.phase,receipt.revision,
            view.cycle_no,view.spec.revision,view.current_delivery.map(|v|format!(" delivery={v}")).unwrap_or_default()))
    }
    fn hydrate_receipt(
        &self,
        operation_id: OperationId,
        receipt: WorkReceipt,
    ) -> WorkResult<IntakeOutcome> {
        let view = match self.runtime.query(WorkQuery::Get(receipt.work_id))? {
            WorkQueryResult::Work(v) => v,
            _ => unreachable!(),
        };
        let notice = self.receipt_text(&view, &receipt)?;
        Ok(IntakeOutcome::Succeeded {
            operation_id,
            receipt,
            view: Box::new(view),
            notice,
            at_ms: super::runtime::now_ms(),
        })
    }

    pub(super) fn basis(&self, handle: &UserTurnHandle) -> WorkResult<DialogueBasis> {
        let state = &self.runtime.store.state;
        let entries: Vec<DialogueEntry> = state
            .get(DIALOGUE_NS, dialogue_key(handle.session_id()))
            .map_err(WorkError::Storage)?
            .map(|e| serde_json::from_value(e.value))
            .transpose()?
            .unwrap_or_default();
        let mut basis = DialogueBasis::default();
        let mut associated_original = None;
        for entry in entries {
            if entry.dialogue_revision != handle.dialogue_revision()
                || entry.epoch != handle.epoch()
                || entry.presentation.history_sequence.unwrap_or(u64::MAX)
                    > handle.presentation_boundary()
                || self
                    .runtime
                    .context
                    .validate(&entry.presentation.pin)
                    .is_err()
            {
                continue;
            }
            if entry.association {
                if associated_original.as_ref() != Some(&entry.original) {
                    basis.associated.clear();
                    associated_original = Some(entry.original.clone());
                }
                if !basis.associated.contains(&entry.reference.work_id) {
                    basis.associated.push(entry.reference.work_id);
                }
            }
            basis.presented.push(entry.reference);
        }
        Ok(basis)
    }

    pub(super) async fn present_query(
        &self,
        handle: &UserTurnHandle,
        identity: &str,
        view: &WorkView,
        text: String,
        attention: Option<AttentionVersion>,
    ) -> anyhow::Result<()> {
        self.present_original(
            handle.session_id(),
            handle.original(),
            handle.epoch(),
            identity,
            view,
            text,
            false,
            super::runtime::now_ms(),
            attention,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn present_original(
        &self,
        session: &str,
        original: &mmdb::context::RecordPin,
        epoch: u64,
        identity: &str,
        view: &WorkView,
        text: String,
        association: bool,
        at_ts: u64,
        attention: Option<AttentionVersion>,
    ) -> anyhow::Result<()> {
        let reference = PresentedWork {
            work_id: view.work_id,
            revision: view.revision,
            cycle_no: view.cycle_no,
            spec_revision: view.spec.revision,
            delivery: view.current_delivery,
            attention,
        };
        let mut turn =
            ConversationTurnRecord::new(session, identity, crate::runtime::run::RunKind::Task, "");
        turn.started_at_ts = at_ts;
        turn.completed_at_ts = Some(at_ts);
        turn.status = ConversationStatus::Completed;
        turn.items[0].started_at_ts = at_ts;
        turn.items[0].completed_at_ts = Some(at_ts);
        turn.items[0].content = ConversationItemContent::Notice {
            level: NoticeLevel::Info,
            text,
        };
        let source = self
            .context
            .present_receipt(&turn, vec![original.clone()])
            .await?;
        let state = &self.runtime.store.state;
        let key = dialogue_key(session);
        let old = state.get(DIALOGUE_NS, &key)?;
        let mut entries: Vec<DialogueEntry> = old
            .as_ref()
            .map(|e| serde_json::from_value(e.value.clone()))
            .transpose()?
            .unwrap_or_default();
        if !entries.iter().any(|e| e.presentation.pin == source.pin) {
            entries.push(DialogueEntry {
                dialogue_revision: self.context.dialogue_revision(session)?,
                original: original.clone(),
                epoch,
                presentation: source,
                reference,
                association,
            });
            if entries.len() > MAX_REFERENCES {
                entries.drain(..entries.len() - MAX_REFERENCES);
            }
            state.apply(
                DIALOGUE_NS,
                vec![put(key, &entries, old.map_or(0, |e| e.revision))?],
            )?;
        }
        Ok(())
    }

    fn validate_version(
        &self,
        handle: &UserTurnHandle,
        basis: &DialogueBasis,
        work: WorkId,
        action: &IntakeAction,
    ) -> WorkResult<()> {
        match action {
            IntakeAction::Accept {
                cycle_no,
                spec_revision,
                delivery_version,
            } => {
                let presented = basis.presented.iter().any(|p| {
                    p.work_id == work
                        && p.cycle_no == *cycle_no
                        && p.spec_revision == *spec_revision
                        && p.delivery == Some(*delivery_version)
                });
                let exact = format!(
                    "{work} cycle={cycle_no} spec={spec_revision} delivery={delivery_version}"
                );
                if !presented && !handle.text().contains(&exact) {
                    return Err(WorkError::Invalid("acceptance needs a delivery presented before this message or its exact explicit reference"));
                }
            }
            IntakeAction::FollowUp {
                answer: Some(answer),
                ..
            } => {
                let presented = basis.presented.iter().any(|p| {
                    p.work_id == work
                        && p.attention.as_ref().is_some_and(|a| {
                            a.attention == answer.attention && a.revision == answer.revision
                        })
                });
                let exact = format!(
                    "{work} attention={} revision={}",
                    answer.attention, answer.revision
                );
                if !presented && !handle.text().contains(&exact) {
                    return Err(WorkError::Invalid("answer needs the question version presented before this message or its exact explicit reference"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn read_text(
        &self,
        work: WorkId,
        pin: &mmdb::context::RecordPin,
    ) -> WorkResult<String> {
        let page = self.runtime.read(work, pin, 0, 32 * 1024)?;
        String::from_utf8(page.bytes).map_err(|_| WorkError::Invalid("work text is not UTF-8"))
    }
}
impl IntakeAction {
    fn user_action(&self) -> WorkUserAction {
        match self {
            Self::FollowUp {
                amendment,
                purpose,
                resume,
                answer,
            } => WorkUserAction::FollowUp {
                amendment: amendment.clone(),
                purpose: *purpose,
                resume: *resume,
                answer: answer.clone(),
            },
            Self::Pause => WorkUserAction::Pause,
            Self::Resume => WorkUserAction::Resume,
            Self::Cancel => WorkUserAction::Cancel,
            Self::Retry => WorkUserAction::Retry,
            Self::Accept {
                cycle_no,
                spec_revision,
                delivery_version,
            } => WorkUserAction::Accept {
                cycle_no: *cycle_no,
                spec_revision: *spec_revision,
                delivery_version: *delivery_version,
            },
            Self::Create { .. } => unreachable!(),
        }
    }
}

fn message_key(session: &str, message: &str) -> String {
    format!(
        "message/{}",
        operation(&serde_json::to_string(&(session, message)).expect("string tuple"))
    )
}
fn item_operation(session: &str, message: &str, index: usize) -> OperationId {
    operation(&serde_json::to_string(&("front", session, message, index)).expect("string tuple"))
}
pub(super) fn source_origin(value: &str) -> WorkResult<String> {
    let url = reqwest::Url::parse(value).map_err(|_| WorkError::Invalid("invalid source URL"))?;
    crate::tools::implementations::search_tools::web_origin(&url)
        .map_err(|_| WorkError::Invalid("invalid HTTP source URL"))
}

fn dialogue_key(session: &str) -> String {
    format!("session/{}", operation(session))
}
fn session_index(session: &str) -> String {
    format!("session/{}", operation(session))
}
