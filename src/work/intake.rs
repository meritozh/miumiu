//! One frozen proposal per human message. Each item owns its own atomic work
//! command and receipt; there is deliberately no cross-work transaction.
use super::environment::ResolveCodingProject;
use super::*;
use super::{
    context::{operation, put},
    runtime::IntakeRequest,
};
use crate::runtime::context::{ContextCoordinator, UserTurnHandle};
use miumiu_core::WorkId;
use mmdb::native_memory::OperationId;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};

const NS: &str = "runtime.work_front_intake_v1";
const MAX_ITEMS: usize = 8;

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
    #[serde(default)]
    pub source_clarification: Option<String>,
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
    #[serde(default)]
    source_references: Vec<Vec<mmdb::context::RecordPin>>,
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
        let state = self.runtime.engine.store.state.clone();
        let old = state.get(NS, &key)?;
        let (mut frozen, mut revision) = if let Some(entry) = old {
            let frozen: FrozenProposal = serde_json::from_value(entry.value)?;
            anyhow::ensure!(
                matches!(frozen.version, 1 | 2),
                "unsupported proposal version"
            );
            anyhow::ensure!(frozen.digest == digest && &frozen.original == handle.original(), "this message already froze a different proposal; corrections need a new human message");
            (frozen, entry.revision)
        } else {
            let mut targeted = BTreeSet::new();
            let mut resolved = Vec::new();
            let mut source_references = Vec::new();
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
                    anyhow::ensure!(
                        related_artifacts.len() <= MAX_DELIVERABLES,
                        "too many related artifacts"
                    );
                    if let Some(related) = related_work {
                        anyhow::ensure!(
                            !related_artifacts.is_empty(),
                            "related work needs exact prior artifact references"
                        );
                        for pin in related_artifacts {
                            self.runtime.context.owned(*related, pin)?;
                        }
                    } else {
                        anyhow::ensure!(
                            related_artifacts.is_empty(),
                            "artifact relation needs related_work"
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
                    if let Some(project) = &spec.coding {
                        project.authorize_chat(handle.text())?;
                    }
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
                    let action = match &item.action {
                        IntakeAction::FollowUp {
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
                        IntakeAction::Pause => WorkUserAction::Pause,
                        IntakeAction::Resume => WorkUserAction::Resume,
                        IntakeAction::Cancel => WorkUserAction::Cancel,
                        IntakeAction::Retry => WorkUserAction::Retry,
                        IntakeAction::Accept {
                            cycle_no,
                            spec_revision,
                            delivery_version,
                        } => WorkUserAction::Accept {
                            cycle_no: *cycle_no,
                            spec_revision: *spec_revision,
                            delivery_version: *delivery_version,
                        },
                        IntakeAction::Create { .. } => unreachable!(),
                    };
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
                // Full shape, references and resource bounds are checked before
                // any item is frozen or submitted. CAS is still checked at commit.
                if matches!(&request, IntakeRequest::Command(_,WorkCommandRequest{action:WorkUserAction::FollowUp{amendment:Some(a),..},..}) if a.shell.is_some() || a.personal_goal.is_some())
                {
                    anyhow::bail!("change shell authorization or personal plans through the authorized Work form or CLI");
                }
                let request = self.runtime.normalize(request, handle.features())?;
                source_references.push(self.source_authority(
                    handle,
                    &basis,
                    item.source_clarification.as_deref(),
                    &request,
                )?);
                resolved.push(request);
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
                source_references,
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
            self.runtime.engine.store.persist_intent(
                NS,
                vec![
                    put(key.clone(), &frozen, 0)?,
                    put(index_key, &messages, previous.map_or(0, |e| e.revision))?,
                ],
                frozen.resolved.iter().any(IntakeRequest::coding),
            )?;
            (frozen, 1)
        };
        for index in 0..frozen.resolved.len() {
            if matches!(
                frozen.outcomes[index],
                IntakeOutcome::NotSubmitted { .. } | IntakeOutcome::Unknown { .. }
            ) {
                handle.validate(handle.scope(), Some(handle.run())).await?;
                anyhow::ensure!(frozen.version == 2, "this legacy proposal has no source-scope proof; only existing receipts may be recovered, new actions need a new human message");
                let references = frozen
                    .source_references
                    .get(index)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("missing source-scope proof"))?;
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
                            references,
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
                    Ok(receipt) => {
                        let view = match self.runtime.query(WorkQuery::Get(receipt.work_id))? {
                            WorkQueryResult::Work(view) => view,
                            _ => unreachable!(),
                        };
                        let notice = self.receipt_text(&view, &receipt)?;
                        IntakeOutcome::Succeeded {
                            operation_id,
                            receipt,
                            view: Box::new(view),
                            notice,
                            at_ms: super::engine::now_ms(),
                        }
                    }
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
                self.present(
                    handle,
                    &format!("work-receipt-{}", frozen.resolved[index].operation()),
                    view,
                    notice.clone(),
                    true,
                    if frozen.version >= 2 {
                        *at_ms
                    } else {
                        *at_ms / 1000
                    },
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
        let state = &self.runtime.engine.store.state;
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
        let state = &self.runtime.engine.store.state;
        let Some(entry) = state.get(NS, key)? else {
            return Ok(vec![]);
        };
        let mut frozen: FrozenProposal = serde_json::from_value(entry.value)?;
        anyhow::ensure!(
            matches!(frozen.version, 1 | 2),
            "unsupported proposal version"
        );
        let mut changed = false;
        for (index, request) in frozen.resolved.iter().enumerate() {
            if !matches!(
                frozen.outcomes[index],
                IntakeOutcome::Succeeded { .. } | IntakeOutcome::Failed { .. }
            ) {
                if let Some(receipt) = self.runtime.accepted_receipt(request.operation())? {
                    let view = match self.runtime.query(WorkQuery::Get(receipt.work_id))? {
                        WorkQueryResult::Work(v) => v,
                        _ => unreachable!(),
                    };
                    let notice = self.receipt_text(&view, &receipt)?;
                    frozen.outcomes[index] = IntakeOutcome::Succeeded {
                        operation_id: request.operation(),
                        receipt,
                        view: Box::new(view),
                        notice,
                        at_ms: super::engine::now_ms(),
                    };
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
                        if frozen.version >= 2 {
                            *at_ms
                        } else {
                            *at_ms / 1000
                        },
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
        let goal = self
            .read_text(view.work_id, &view.spec.definition.goal)
            .unwrap_or_else(|_| "原目标文本暂不可读".into());
        let requirements = view
            .spec
            .definition
            .requirements
            .iter()
            .map(|r| {
                self.read_text(view.work_id, &r.description)
                    .unwrap_or_else(|_| "交付要求原文暂不可读".into())
            })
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
    pub(super) fn read_text(
        &self,
        work: WorkId,
        pin: &mmdb::context::RecordPin,
    ) -> WorkResult<String> {
        let page = self.runtime.read_text(work, pin, 0, 32 * 1024)?;
        String::from_utf8(page.bytes).map_err(|_| WorkError::Invalid("work text is not UTF-8"))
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

fn session_index(session: &str) -> String {
    format!("session/{}", operation(session))
}
