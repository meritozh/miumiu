//! Bounded, human-readable projections. All action hints use the same pure
//! transitions as admission; they do not authorize a later command.
use super::{model::Snapshot, store::numbered, transition, *};
use miumiu_core::{FeatureSnapshot, WorkId};
use mmdb::context::RecordPin;
use serde::{Deserialize, Serialize};

const DETAIL_TEXT_BYTES: usize = 64 * 1024;
const FIELD_TEXT_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkText {
    pub pin: RecordPin,
    pub text: String,
    pub total_bytes: u64,
    pub next_offset: Option<u64>,
    pub unavailable: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkSummary {
    pub work_id: WorkId,
    pub revision: u64,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub goal: WorkText,
    pub phase: WorkPhase,
    pub stop_requested: bool,
    pub updated_at_ms: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkSummaries {
    pub page: Page<WorkSummary>,
    pub sync: WorkSync,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkActionKind {
    ApprovePlan,
    RequestPlanChanges,
    ArchiveEnvironment,
    CleanEnvironment,
    Append,
    Amend,
    Pause,
    Resume,
    Cancel,
    Answer,
    AnswerAndResume,
    Accept,
    Retry,
    Reopen,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkActionHint {
    pub action: WorkActionKind,
    pub available: bool,
    pub reason: Option<String>,
    /// A successful control command can leave these independent blockers.
    pub remaining_recovery: Vec<RecoveryReason>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<WorkText>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<WorkChildSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<super::EnvironmentRecord>,
    pub view: WorkView,
    pub goal: WorkText,
    pub requirements: Vec<WorkText>,
    pub constraints: Vec<WorkText>,
    pub attention: Option<Attention>,
    pub question: Option<WorkText>,
    pub choices: Vec<WorkText>,
    pub delivery: Option<Delivery>,
    pub actions: Vec<WorkActionHint>,
    pub sync: WorkSync,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkChildSummary {
    pub run_id: String,
    pub mode: WorkOrchestration,
    pub status: crate::runtime::graph::GraphRunStatus,
    pub parent_run_id: String,
    pub spec_revision: u64,
    pub plan_revision: u32,
    pub attempt: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkExecutionDetail {
    pub run: crate::runtime::run::RunRecord,
    pub steps: Page<crate::runtime::run::StepRecord, u64>,
    pub report: Option<RecordPin>,
}

impl WorkRuntime {
    pub fn execution_detail(
        &self,
        work: WorkId,
        run: &str,
        after: u64,
        limit: usize,
    ) -> WorkResult<WorkExecutionDetail> {
        if !(1..=200).contains(&limit) {
            return Err(WorkError::Invalid("invalid execution page size"));
        }
        if run.is_empty()
            || run.len() > 128
            || !run
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(WorkError::Invalid("invalid execution id"));
        }
        self.engine.store.work(work)?;
        let round = self
            .engine
            .store
            .require::<super::model::ExecutionRound>(&super::store::round_key(work, run))?
            .value;
        let runs = crate::runtime::run::RunEngine::new(self.engine.runtime.clone());
        let record = runs
            .get_run(run)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?
            .ok_or(WorkError::NotFound)?;
        if record.work != Some(round.binding) || round.binding.work_id != work {
            return Err(WorkError::Unauthorized);
        }
        let (items, next) = runs
            .steps_page(run, after, limit)
            .map_err(|e| WorkError::Corrupt(e.to_string()))?;
        let report = self
            .engine
            .store
            .get::<super::model::ReportProposal>(&super::store::report_key(work, run))?
            .map(|p| p.value.draft.report);
        Ok(WorkExecutionDetail {
            run: record,
            steps: Page { items, next },
            report,
        })
    }

    pub fn summaries(
        &self,
        phase: Option<WorkPhase>,
        after: Option<String>,
        limit: usize,
    ) -> WorkResult<WorkSummaries> {
        // Take the durable lower bound first. Changes during this bounded page
        // remain reachable through Changes even if rows are seen at mixed times.
        let sync = self.sync()?;
        let WorkQueryResult::List(page) = self.query(WorkQuery::List {
            phase,
            after,
            limit,
        })?
        else {
            unreachable!()
        };
        let items = page
            .items
            .into_iter()
            .map(|view| {
                Ok(WorkSummary {
                    work_id: view.work_id,
                    revision: view.revision,
                    cycle_no: view.cycle_no,
                    spec_revision: view.spec.revision,
                    goal: self.text_preview(view.work_id, &view.spec.definition.goal, 512)?,
                    phase: view.phase,
                    stop_requested: view.stop_requested,
                    updated_at_ms: view.updated_at_ms,
                })
            })
            .collect::<WorkResult<_>>()?;
        Ok(WorkSummaries {
            page: Page {
                items,
                next: page.next,
            },
            sync,
        })
    }

    pub fn detail(&self, id: WorkId, features: &FeatureSnapshot) -> WorkResult<WorkDetail> {
        let mut conflict = None;
        for _ in 0..3 {
            let sync = self.sync()?;
            let state = self.engine.store.work(id)?;
            let snapshot = match self.engine.snapshot(id, state.revision) {
                Ok(s) => s,
                Err(e @ WorkError::RevisionConflict { .. }) => {
                    conflict = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let view = self.engine.view(state)?;
            let mut remaining = DETAIL_TEXT_BYTES;
            let mut text = |pin: &RecordPin| -> WorkResult<WorkText> {
                let limit = remaining.min(FIELD_TEXT_BYTES);
                let preview = self.text_preview(id, pin, limit)?;
                remaining = remaining.saturating_sub(preview.text.len());
                Ok(preview)
            };
            let goal = text(&snapshot.spec.definition.goal)?;
            let plan = snapshot
                .spec
                .definition
                .personal_goal
                .as_ref()
                .map(|g| text(&g.plan))
                .transpose()?;
            let requirements = snapshot
                .spec
                .definition
                .requirements
                .iter()
                .map(|r| text(&r.description))
                .collect::<WorkResult<Vec<_>>>()?;
            let constraints = snapshot
                .spec
                .definition
                .constraints
                .iter()
                .map(&mut text)
                .collect::<WorkResult<Vec<_>>>()?;
            let attention = snapshot.attention.as_ref().map(|a| a.value.clone());
            let question = attention.as_ref().map(|a| text(&a.question)).transpose()?;
            let choices = attention
                .as_ref()
                .map(|a| {
                    a.choices
                        .iter()
                        .map(&mut text)
                        .collect::<WorkResult<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default();
            let environment = self.environment(id)?;
            let mut actions = action_hints(&snapshot, &view, features);
            if environment.is_some() && view.current_delivery.is_some() && view.outcome.is_none() {
                if let Some(delivery) = &snapshot.delivery {
                    if super::coding_tools::check_delivery(
                        &self.engine.store,
                        id,
                        &delivery.artifacts,
                    )
                    .is_err()
                    {
                        if let Some(hint) = actions
                            .iter_mut()
                            .find(|h| h.action == WorkActionKind::Accept)
                        {
                            hint.available = false;
                            hint.reason =
                                Some("工作副本或验证结果已变化，请修订并重新验证后再验收".into());
                        }
                    }
                }
            }
            if let Some(env) = &environment {
                for hint in &mut actions {
                    use super::EnvironmentStatus as S;
                    if matches!(hint.action, WorkActionKind::ArchiveEnvironment)
                        && env.status != S::Ready
                        || matches!(hint.action, WorkActionKind::CleanEnvironment)
                            && !matches!(env.status, S::Archived | S::Cleaning)
                    {
                        hint.available = false;
                        hint.reason = Some("当前环境状态不允许此操作".into());
                    }
                }
            }
            let latest = self.engine.store.work(id)?;
            if latest.revision != view.revision {
                conflict = Some(WorkError::RevisionConflict {
                    expected: view.revision,
                    actual: latest.revision,
                });
                continue;
            }
            let children = crate::runtime::graph::GraphStore::new(self.engine.runtime.clone())
                .work_children(id, view.cycle_no)
                .map_err(|e| WorkError::Corrupt(e.to_string()))?
                .into_iter()
                .map(|g| {
                    let owner = g
                        .work_owner
                        .ok_or_else(|| WorkError::Corrupt("work graph lost ownership".into()))?;
                    Ok(WorkChildSummary {
                        run_id: g.run_id,
                        mode: owner.mode,
                        status: g.status,
                        parent_run_id: owner.root_run_id,
                        spec_revision: owner.spec_revision,
                        plan_revision: g.active_plan_revision,
                        attempt: g.suspension.and_then(|s| s.execution_id),
                    })
                })
                .collect::<WorkResult<_>>()?;
            return Ok(WorkDetail {
                plan,
                children,
                environment,
                view,
                goal,
                requirements,
                constraints,
                attention,
                question,
                choices,
                delivery: snapshot.delivery,
                actions,
                sync,
            });
        }
        Err(conflict.unwrap_or(WorkError::Busy))
    }

    /// Exact versions also support notification targets that have since expired.
    pub fn delivery(&self, id: WorkId, version: u64) -> WorkResult<Delivery> {
        self.engine.store.work(id)?;
        Ok(self
            .engine
            .store
            .require::<Delivery>(&numbered(id, "delivery", version))?
            .value)
    }
    pub fn attention_version(&self, id: WorkId, attention: u64) -> WorkResult<Attention> {
        self.engine.store.work(id)?;
        Ok(self
            .engine
            .store
            .require::<Attention>(&numbered(id, "attention", attention))?
            .value)
    }

    pub(super) fn text_preview(
        &self,
        work: WorkId,
        pin: &RecordPin,
        limit: usize,
    ) -> WorkResult<WorkText> {
        if limit == 0 {
            return Ok(WorkText {
                pin: pin.clone(),
                text: String::new(),
                total_bytes: 0,
                next_offset: Some(0),
                unavailable: None,
            });
        }
        // The projection reads domain-owned pins directly; legacy WorkEngine
        // records can predate WorkContext's content ownership index.
        let page = super::text::text_page(&self.engine, pin, 0, limit);
        match page {
            Ok(page) => {
                // A byte boundary can split UTF-8. Leave that suffix for the next
                // read rather than introducing replacement characters into a title.
                let valid =
                    std::str::from_utf8(&page.bytes).map_or_else(|e| e.valid_up_to(), |s| s.len());
                let next_offset = if valid < page.bytes.len() {
                    Some(valid as u64)
                } else {
                    page.next_offset
                };
                Ok(WorkText {
                    pin: pin.clone(),
                    text: String::from_utf8(page.bytes[..valid].to_vec())
                        .map_err(|_| WorkError::Invalid("non UTF-8 work text"))?,
                    total_bytes: page.total_bytes,
                    next_offset,
                    unavailable: None,
                })
            }
            Err(error) => {
                let _ = work; // domain identity checked by each projection caller
                Ok(WorkText {
                    pin: pin.clone(),
                    text: String::new(),
                    total_bytes: 0,
                    next_offset: None,
                    unavailable: Some(error.to_string()),
                })
            }
        }
    }
}

fn action_hints(
    snapshot: &Snapshot,
    view: &WorkView,
    features: &FeatureSnapshot,
) -> Vec<WorkActionHint> {
    let user = UserAuthority::from_local_input(
        snapshot.spec.authorization_source.clone(),
        features.clone(),
    );
    let answer = snapshot.attention.as_ref().map(|a| AttentionVersion {
        attention: a.value.id,
        revision: a.value.revision,
    });
    let candidates = [
        (
            WorkActionKind::Append,
            UserAction::AppendInput {
                source: user.source.clone(),
                purpose: InputPurpose::Material,
            },
        ),
        (
            WorkActionKind::Amend,
            UserAction::Revise {
                spec: Box::new(snapshot.spec.definition.clone()),
            },
        ),
        (
            WorkActionKind::ApprovePlan,
            UserAction::ReviewPlan { approved: true },
        ),
        (
            WorkActionKind::RequestPlanChanges,
            UserAction::ReviewPlan { approved: false },
        ),
        (WorkActionKind::Pause, UserAction::Pause),
        (WorkActionKind::Resume, UserAction::Resume),
        (WorkActionKind::Cancel, UserAction::Cancel),
        (
            WorkActionKind::Answer,
            UserAction::Answer {
                attention: answer.as_ref().map_or(0, |a| a.attention),
                expected_attention_revision: answer.as_ref().map_or(0, |a| a.revision),
            },
        ),
        (
            WorkActionKind::AnswerAndResume,
            UserAction::FollowUp {
                spec: None,
                purpose: InputPurpose::Answer,
                resume: true,
                answer: answer.clone(),
            },
        ),
        (
            WorkActionKind::Accept,
            UserAction::Accept {
                cycle_no: view.cycle_no,
                spec_revision: view.spec.revision,
                delivery_version: view.current_delivery.unwrap_or(0),
            },
        ),
        (
            WorkActionKind::ArchiveEnvironment,
            UserAction::ArchiveEnvironment,
        ),
        (
            WorkActionKind::CleanEnvironment,
            UserAction::CleanEnvironment,
        ),
        (WorkActionKind::Retry, UserAction::Retry),
        (WorkActionKind::Reopen, UserAction::Reopen { spec: None }),
    ];
    candidates
        .into_iter()
        .map(|(action, command)| {
            let result = if action == WorkActionKind::AnswerAndResume && answer.is_none() {
                Err(WorkError::NotFound)
            } else {
                transition::user(snapshot, &command, &user, super::engine::now_ms())
            };
            let mut reason = result.as_ref().err().map(ToString::to_string);
            if reason.is_none()
                && !view.sources_available
                && matches!(
                    action,
                    WorkActionKind::Resume
                        | WorkActionKind::Retry
                        | WorkActionKind::Accept
                        | WorkActionKind::Reopen
                )
            {
                reason = Some("来源已不可用，请先核对资料与授权".into());
            }
            let mut remaining_recovery = result.ok().map_or_else(Vec::new, |change| {
                change.state.recovery.into_iter().collect()
            });
            // Usage/source observations can change without a work revision. Report
            // them honestly without turning the hint into a persisted transition.
            for reason in &view.recovery {
                if matches!(
                    reason,
                    RecoveryReason::BudgetExhausted
                        | RecoveryReason::UsageUncertain
                        | RecoveryReason::SourceUnavailable
                ) && !remaining_recovery.contains(reason)
                {
                    remaining_recovery.push(*reason);
                }
            }
            WorkActionHint {
                action,
                available: reason.is_none(),
                reason,
                remaining_recovery,
            }
        })
        .collect()
}
