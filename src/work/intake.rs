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
use miumiu_core::{TopicId, WorkId};
use mmdb::{context::WriteReceipt, OperationId};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

const NS: &str = "runtime.work_front_intake_v1";
pub(crate) const DIALOGUE_NS: &str = "runtime.work_dialogue_v2";
const MAX_ITEMS: usize = 8;
const MAX_REFERENCES: usize = 32;
/// Why chat may not grant or change what only the owner's own Work form or
/// CLI grants.
const FORM_ONLY: &str = "change shell authorization or personal plans through the authorized Work form or CLI";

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
struct WorkTopicBinding {
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic_id: Option<TopicId>,
    original: mmdb::context::RecordPin,
    epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingWorkNotice {
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic_id: Option<TopicId>,
    work_id: WorkId,
    revision: u64,
    phase: WorkPhase,
    identity: String,
    notice_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attention: Option<AttentionVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery: Option<u64>,
    original: mmdb::context::RecordPin,
    epoch: u64,
    at_ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrozenProposal {
    dialogue_revision: u64,
    session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    topic_id: Option<TopicId>,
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
    pub(super) notice_gate: tokio::sync::Mutex<()>,
}
/// The harness selection a Work created from a chat attempt at `bound` is
/// frozen with: it runs unattended at its default unless the attempt that
/// created it ran stricter, and then no wider than that attempt.
fn within(bound: &miumiu_contracts::permission::EffectiveMode) -> crate::harness::HarnessSelection {
    use miumiu_contracts::permission::InteractionMode;
    crate::harness::HarnessSelection {
        runtime_mode: (bound.runtime < crate::harness::permission::UNATTENDED).then_some(bound.runtime),
        interaction_mode: (bound.interaction == InteractionMode::Plan).then_some(InteractionMode::Plan),
        ..Default::default()
    }
}

impl WorkIntake {
    pub(crate) fn new(runtime: Arc<WorkRuntime>, context: Arc<ContextCoordinator>) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(test)]
            fail_after_command: false.into(),
            runtime,
            context,
            gate: tokio::sync::Mutex::new(()),
            notice_gate: tokio::sync::Mutex::new(()),
        })
    }

    #[cfg(test)]
    pub(crate) async fn submit(
        self: &Arc<Self>,
        handle: &UserTurnHandle,
        proposal: IntakeProposal,
    ) -> anyhow::Result<Vec<IntakeOutcome>> {
        self.submit_from(handle, proposal, None).await
    }

    /// Accepts `proposal` for the human turn `handle`, from a harness attempt
    /// at `attempt_mode` if one made it. A Work it creates runs no wider than
    /// that attempt, and holds its own shell only if that attempt ran
    /// commands without asking.
    pub(crate) async fn submit_from(
        self: &Arc<Self>,
        handle: &UserTurnHandle,
        proposal: IntakeProposal,
        attempt_mode: Option<miumiu_contracts::permission::EffectiveMode>,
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
                    if let Some(bound) = &attempt_mode {
                        // Its shell would run unasked (O1), so only a turn
                        // that runs commands unasked may grant it.
                        anyhow::ensure!(
                            !spec.coding.as_ref().is_some_and(|c| c.shell)
                                || crate::harness::permission::runs_commands_unasked(bound),
                            FORM_ONLY
                        );
                        spec.harness = within(bound);
                    }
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
                    anyhow::bail!(FORM_ONLY);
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
                topic_id: handle.run().topic_id,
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
                    handle.run().topic_id,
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
                        frozen.topic_id,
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
            .get(DIALOGUE_NS, dialogue_key(handle.session_id(), handle.run().topic_id))
            .map_err(WorkError::Storage)?
            .map(|e| serde_json::from_value(e.value))
            .transpose()?
            .unwrap_or_default();
        let mut basis = DialogueBasis::default();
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
            if entry.association && !basis.associated.contains(&entry.reference.work_id) {
                basis.associated.push(entry.reference.work_id);
            }
            basis.presented.push(entry.reference);
        }
        Ok(basis)
    }

    pub(crate) fn presented_work_tags(&self, session: &str) -> HashMap<WorkId, String> {
        let state = &self.runtime.store.state;
        let prefix = format!("session/{}/", operation(session));
        let Ok(entries) = state.scan_prefix(DIALOGUE_NS, prefix.as_bytes(), 64) else {
            return HashMap::new();
        };
        let mut tags = HashMap::new();
        for entry in entries {
            let Ok(list) = serde_json::from_value::<Vec<DialogueEntry>>(entry.value) else {
                continue;
            };
            for item in list {
                let p = item.reference;
                let mut tag = format!("cycle={} spec={}", p.cycle_no, p.spec_revision);
                if let Some(d) = p.delivery {
                    tag.push_str(&format!(" delivery={d}"));
                }
                if let Some(a) = p.attention {
                    tag.push_str(&format!(" attention={}:{}", a.attention, a.revision));
                }
                tags.insert(p.work_id, tag);
            }
        }
        tags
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
            handle.run().topic_id,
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
        topic_id: Option<TopicId>,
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
        turn.topic_id = topic_id;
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
        if let (Some(tid), Some(topics)) = (topic_id, self.context.topics()) {
            let _ = topics.bind_item(session, &turn.items[0].item_id, tid);
            if association {
                let _ = topics.link_work(session, tid, view.work_id);
            }
        }
        let state = &self.runtime.store.state;
        let key = dialogue_key(session, topic_id);
        let old = state.get(DIALOGUE_NS, &key)?;
        let mut entries: Vec<DialogueEntry> = old
            .as_ref()
            .map(|e| serde_json::from_value(e.value.clone()))
            .transpose()?
            .unwrap_or_default();
        let mut mutations = Vec::new();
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
            mutations.push(put(key, &entries, old.map_or(0, |e| e.revision))?);
        }
        if association {
            let origin_key = work_origin_key(view.work_id);
            let old_origin = state.get(DIALOGUE_NS, &origin_key)?;
            mutations.push(put(
                origin_key,
                &WorkTopicBinding {
                    session_id: session.to_string(),
                    topic_id,
                    original: original.clone(),
                    epoch,
                },
                old_origin.map_or(0, |e| e.revision),
            )?);
        }
        if !mutations.is_empty() {
            state.apply(DIALOGUE_NS, mutations)?;
        }
        Ok(())
    }

    /// `notify_work_state_with` for a session whose busyness is already known.
    #[cfg(test)]
    pub(crate) async fn notify_work_state(
        &self,
        work_id: WorkId,
        session_busy: bool,
    ) -> anyhow::Result<bool> {
        self.notify_work_state_with(work_id, |_| async move { session_busy })
            .await
    }

    /// Synchronizes `TopicRecord.pending_attention` when a background `Work`
    /// enters `NeedsAnswer`, `Reviewable`, or `NeedsRecovery`. Evaluates session
    /// busyness under `notice_gate` so busy-to-idle transitions cannot strand a
    /// buffered `PendingWorkNotice` after a foreground flush completes.
    pub(crate) async fn notify_work_state_with<F, Fut>(
        &self,
        work_id: WorkId,
        is_session_busy: F,
    ) -> anyhow::Result<bool>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let _notice_guard = self.notice_gate.lock().await;
        let state = &self.runtime.store.state;
        let Some(entry) = state.get(DIALOGUE_NS, work_origin_key(work_id))? else {
            return Ok(false);
        };
        let binding: WorkTopicBinding = serde_json::from_value(entry.value)?;
        let view = match self.runtime.query(WorkQuery::Get(work_id))? {
            WorkQueryResult::Work(v) => v,
            _ => unreachable!(),
        };

        let is_attention_phase = matches!(
            view.phase,
            WorkPhase::NeedsAnswer | WorkPhase::Reviewable | WorkPhase::NeedsRecovery
        );
        if !is_attention_phase {
            if let (Some(tid), Some(topics)) = (binding.topic_id, self.context.topics()) {
                if let Ok(Some(topic)) = topics.get_topic(&binding.session_id, tid) {
                    if topic
                        .pending_attention
                        .as_ref()
                        .and_then(|a| a.work_id)
                        == Some(work_id)
                    {
                        let _ = topics.set_pending_attention(&binding.session_id, tid, None, None);
                    }
                }
            }
            let pending_key = pending_return_key(&binding.session_id, work_id);
            if let Some(old) = state.get(DIALOGUE_NS, &pending_key)? {
                state.apply(
                    DIALOGUE_NS,
                    vec![mmdb::StateMutation::Delete {
                        key: pending_key.into_bytes(),
                        expected_revision: Some(old.revision),
                    }],
                )?;
            }
            return Ok(false);
        }

        let (attention_version, prompt, notice_text) = self.build_return_notice(&view)?;
        if let (Some(tid), Some(topics)) = (binding.topic_id, self.context.topics()) {
            let _ = topics.set_pending_attention(
                &binding.session_id,
                tid,
                Some(miumiu_contracts::topic::TopicAttention {
                    work_id: Some(work_id),
                    attention_version: attention_version.clone(),
                    delivery_version: view.current_delivery,
                    prompt: prompt.clone(),
                }),
                Some(miumiu_contracts::topic::TopicStatus::WaitingUser),
            );
        }

        let identity = format!(
            "work-return-{}",
            operation(&format!(
                "{}/{}/{:?}/{:?}/{:?}",
                work_id, view.revision, view.phase, view.current_delivery, view.attention
            ))
        );
        let at_ts = super::runtime::now_ms();
        let session_busy = is_session_busy(binding.session_id.clone()).await;

        if session_busy {
            let pending_key = pending_return_key(&binding.session_id, work_id);
            let old = state.get(DIALOGUE_NS, &pending_key)?;
            let pending = PendingWorkNotice {
                session_id: binding.session_id,
                topic_id: binding.topic_id,
                work_id,
                revision: view.revision,
                phase: view.phase,
                identity,
                notice_text,
                attention: attention_version,
                delivery: view.current_delivery,
                original: binding.original,
                epoch: binding.epoch,
                at_ts,
            };
            state.apply(
                DIALOGUE_NS,
                vec![put(pending_key, &pending, old.map_or(0, |e| e.revision))?],
            )?;
            return Ok(false);
        }

        let current_epoch = self.context.availability_epoch().await?;
        self.present_original(
            &binding.session_id,
            binding.topic_id,
            &binding.original,
            current_epoch,
            &identity,
            &view,
            notice_text,
            false,
            at_ts,
            attention_version,
        )
        .await?;
        Ok(true)
    }

    /// Delivers all buffered work return notices for `session_id` after a busy
    /// foreground turn releases its active guards and transitions to idle.
    pub(crate) async fn flush_pending_notices(&self, session_id: &str) -> anyhow::Result<usize> {
        let _notice_guard = self.notice_gate.lock().await;
        self.flush_pending_notices_locked(session_id).await
    }

    pub(crate) async fn flush_pending_notices_if_idle(
        &self,
        session_id: &str,
        is_busy: impl FnOnce() -> bool,
    ) -> anyhow::Result<usize> {
        let _notice_guard = self.notice_gate.lock().await;
        if is_busy() {
            return Ok(0);
        }
        self.flush_pending_notices_locked(session_id).await
    }

    async fn flush_pending_notices_locked(&self, session_id: &str) -> anyhow::Result<usize> {
        let state = &self.runtime.store.state;
        let prefix = pending_return_prefix(session_id);
        let entries = state.scan_prefix(DIALOGUE_NS, prefix.as_bytes(), 32)?;
        let mut delivered = 0usize;
        for entry in entries {
            let pending: PendingWorkNotice = serde_json::from_value(entry.value)?;
            let view = match self.runtime.query(WorkQuery::Get(pending.work_id)) {
                Ok(WorkQueryResult::Work(v)) => v,
                _ => {
                    let _ = state.apply(
                        DIALOGUE_NS,
                        vec![mmdb::StateMutation::Delete {
                            key: entry.key,
                            expected_revision: Some(entry.revision),
                        }],
                    );
                    continue;
                }
            };
            let current_epoch = self.context.availability_epoch().await?;
            self.present_original(
                &pending.session_id,
                pending.topic_id,
                &pending.original,
                current_epoch,
                &pending.identity,
                &view,
                pending.notice_text,
                false,
                pending.at_ts,
                pending.attention,
            )
            .await?;
            let _ = state.apply(
                DIALOGUE_NS,
                vec![mmdb::StateMutation::Delete {
                    key: entry.key,
                    expected_revision: Some(entry.revision),
                }],
            );
            delivered += 1;
        }
        Ok(delivered)
    }

    fn build_return_notice(
        &self,
        view: &WorkView,
    ) -> anyhow::Result<(Option<AttentionVersion>, String, String)> {
        let work_id = view.work_id;
        match view.phase {
            WorkPhase::NeedsAnswer => {
                let mut attention_version = None;
                let mut prompt = format!("Work {work_id} needs your answer");
                let mut text = format!(
                    "工作 {work_id} 等待回复\n{}\ncycle={} spec={}",
                    view.spec.definition.goal, view.cycle_no, view.spec.revision
                );
                if let Some(id) = view.attention {
                    if let Some(attention) = self.runtime.store.get::<Attention>(
                        &super::store::numbered(work_id, "attention", id),
                    )? {
                        prompt = attention.question.clone();
                        attention_version = Some(AttentionVersion {
                            attention: attention.id,
                            revision: attention.revision,
                        });
                        text.push_str(&format!(
                            "\n待回答：{}\n{}\n{work_id} attention={} revision={}",
                            attention.question,
                            attention.choices.join("\n"),
                            attention.id,
                            attention.revision
                        ));
                    }
                }
                Ok((attention_version, prompt, text))
            }
            WorkPhase::Reviewable => {
                let delivery_v = view.current_delivery.unwrap_or(0);
                let prompt = format!("Work {work_id} delivery v{delivery_v} is ready for review");
                let mut text = format!(
                    "工作 {work_id} 已产出交付待验收\n{}\n{work_id} cycle={} spec={} delivery={}",
                    view.spec.definition.goal, view.cycle_no, view.spec.revision, delivery_v
                );
                if let Some(version) = view.current_delivery {
                    if let Some(report) = self.runtime.store.get::<Delivery>(
                        &super::store::numbered(work_id, "delivery", version),
                    )? {
                        if let Ok(body) = self.read_text(work_id, &report.report) {
                            let excerpt = crate::runtime::topic::truncate_utf8_bytes(&body, 512);
                            text.push_str(&format!("\n交付摘要：\n{excerpt}"));
                        }
                    }
                }
                Ok((None, prompt, text))
            }
            WorkPhase::NeedsRecovery => {
                let reasons: Vec<String> =
                    view.recovery.iter().map(|r| format!("{r:?}")).collect();
                let prompt = format!("Work {work_id} needs recovery ({})", reasons.join(", "));
                let text = format!(
                    "工作 {work_id} 需要恢复确认\n{}\ncycle={} spec={} revision={}\n原因：{}",
                    view.spec.definition.goal,
                    view.cycle_no,
                    view.spec.revision,
                    view.revision,
                    reasons.join("、")
                );
                Ok((None, prompt, text))
            }
            _ => Ok((None, String::new(), String::new())),
        }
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

/// Drops what Work intake keeps of a purged chat session: its frozen
/// proposals (they quote the owner's messages), its dialogue bindings, the
/// notices waiting to be shown there, and the return channel of the Works it
/// started, which can no longer write into it.
pub(crate) fn forget_session(state: &mmdb::StateStore, session: &str) -> anyhow::Result<()> {
    use mmdb::{NamespacedStateMutation, StateMutation};
    let delete = |ns: &str, key: Vec<u8>| NamespacedStateMutation::new(ns, StateMutation::Delete { key, expected_revision: None });
    let mut deletes = Vec::new();
    for entry in state.scan_prefix(NS, "message/", usize::MAX)? {
        if entry.value.get("session").and_then(serde_json::Value::as_str) == Some(session) {
            deletes.push(delete(NS, entry.key));
        }
    }
    if state.get(NS, session_index(session))?.is_some() {
        deletes.push(delete(NS, session_index(session).into_bytes()));
    }
    for entry in state.scan_prefix(DIALOGUE_NS, "origin/", usize::MAX)? {
        if entry.value.get("session_id").and_then(serde_json::Value::as_str) == Some(session) {
            deletes.push(delete(DIALOGUE_NS, entry.key));
        }
    }
    if !deletes.is_empty() {
        state.apply_namespaced(deletes)?;
    }
    state.replace_prefix(DIALOGUE_NS, format!("session/{}/", operation(session)), Vec::new())?;
    state.replace_prefix(DIALOGUE_NS, pending_return_prefix(session), Vec::new())?;
    Ok(())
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

fn dialogue_key(session: &str, topic_id: Option<TopicId>) -> String {
    match topic_id {
        Some(tid) => format!("session/{}/topic/{tid}", operation(session)),
        None => format!("session/{}/default", operation(session)),
    }
}
fn work_origin_key(work_id: WorkId) -> String {
    format!("origin/{work_id}")
}
fn pending_return_prefix(session: &str) -> String {
    format!("pending_return/{}/", operation(session))
}
fn pending_return_key(session: &str, work_id: WorkId) -> String {
    format!("pending_return/{}/{work_id}", operation(session))
}
fn session_index(session: &str) -> String {
    format!("session/{}", operation(session))
}
