//! A personal goal binds a reviewed plan to a Work. All actual execution,
//! pause, input consumption and delivery still belong to that Work.
use super::{contracts::*, model::WorkState, *};
use chrono::{DateTime, FixedOffset};
use mmdb::context::RecordPin;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalPlanInput {
    pub session: String,
    pub plan: String,
    pub max_rounds: u64,
    #[serde(default)]
    pub schedule: Option<GoalSchedule>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalSchedule {
    /// Absolute trigger with its explicit time zone offset. Repetition uses
    /// elapsed seconds, so no ambiguous local clock time is reinterpreted.
    pub first_at: DateTime<FixedOffset>,
    #[serde(default)]
    pub interval_seconds: Option<u32>,
    pub missed: MissedTrigger,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissedTrigger {
    Skip,
    Latest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalPlan {
    pub session: String,
    pub plan: RecordPin,
    pub max_rounds: u64,
    pub schedule: Option<GoalSchedule>,
}
impl GoalPlanInput {
    pub(super) fn pinned(&self, plan: RecordPin) -> GoalPlan {
        GoalPlan {
            session: self.session.clone(),
            plan,
            max_rounds: self.max_rounds,
            schedule: self.schedule.clone(),
        }
    }
    pub(super) fn validate(&self) -> WorkResult<()> {
        if self.session.trim().is_empty()
            || self.session.len() > 128
            || self.session.chars().any(char::is_control)
            || self.plan.trim().is_empty()
            || self.plan.len() > 16 * 1024
            || self.max_rounds == 0
            || self
                .schedule
                .as_ref()
                .is_some_and(|s| s.first_at.timestamp_millis() < 0 || s.interval_seconds == Some(0))
        {
            return Err(WorkError::Invalid(
                "a goal needs a session, plan, positive round allowance and valid schedule",
            ));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanReview {
    Pending,
    Approved,
    ChangesRequested,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalState {
    pub session: String,
    pub review: PlanReview,
    pub review_source: Option<RecordPin>,
    pub rounds_used: u64,
    pub max_rounds: u64,
    #[serde(default)]
    pub eligible_since_ms: u64,
    pub next_trigger_ms: Option<u64>,
    pub last_trigger_ms: Option<u64>,
    pub waiting_for_trigger: bool,
}
impl GoalState {
    pub(super) fn pending(plan: &GoalPlan, old: Option<&Self>) -> Self {
        let previous = old.and_then(|s| s.last_trigger_ms);
        let next = plan.schedule.as_ref().and_then(|s| {
            let first = u64::try_from(s.first_at.timestamp_millis()).ok()?;
            match previous {
                Some(last) if first <= last => s.interval_seconds.and_then(|n| {
                    let step = u64::from(n) * 1000;
                    first.checked_add((1 + (last - first) / step).checked_mul(step)?)
                }),
                _ => Some(first),
            }
        });
        Self {
            session: plan.session.clone(),
            review: PlanReview::Pending,
            review_source: None,
            rounds_used: old.map_or(0, |s| s.rounds_used),
            max_rounds: plan.max_rounds,
            last_trigger_ms: previous,
            eligible_since_ms: 0,
            next_trigger_ms: next,
            waiting_for_trigger: next.is_some(),
        }
    }
    pub(super) fn can_reserve(&self) -> bool {
        self.review == PlanReview::Approved
            && self.review_source.is_some()
            && self.rounds_used < self.max_rounds
            && !self.waiting_for_trigger
    }
}
impl WorkState {
    pub(super) fn scheduled_at(&self) -> Option<u64> {
        let g = self.personal_goal.as_ref()?;
        (g.review == PlanReview::Approved
            && g.review_source.is_some()
            && g.waiting_for_trigger
            && g.rounds_used < g.max_rounds
            && self.outcome.is_none()
            && self.pause.is_none()
            && self.recovery.is_empty()
            && self.attention.is_none()
            && self.active_run.is_none()
            && self.current_delivery.is_none())
        .then_some(g.next_trigger_ms)
        .flatten()
    }
}
impl GoalSchedule {
    pub(super) fn occurrence(
        &self,
        due: u64,
        now: u64,
        eligible_since_ms: u64,
    ) -> WorkResult<(u64, Option<u64>, bool)> {
        let elapsed = now
            .checked_sub(due)
            .ok_or(WorkError::Blocked("trigger is not due"))?;
        let step = self.interval_seconds.map(|n| u64::from(n) * 1000);
        let latest = step.map_or(due, |n| now - elapsed % n);
        let next = step
            .map(|n| latest.checked_add(n).ok_or(WorkError::LimitExceeded))
            .transpose()?;
        let deliver = self.missed == MissedTrigger::Latest || latest >= eligible_since_ms;
        Ok((latest, next, deliver))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalTodo {
    pub requirement: String,
    pub text: WorkText,
    pub delivered: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionGoal {
    pub work_id: miumiu_core::WorkId,
    pub revision: u64,
    pub state: GoalState,
    pub work_phase: WorkPhase,
    pub goal: WorkText,
    pub completion: CompletionPolicy,
    pub plan: WorkText,
    pub schedule: Option<GoalSchedule>,
    pub todo: Vec<GoalTodo>,
}
pub(super) fn session_prefix(session: &str) -> String {
    format!(
        "goals/session/{}/",
        blake3::hash(session.as_bytes()).to_hex()
    )
}
impl WorkRuntime {
    pub fn session_goals(
        &self,
        session: &str,
        after: Option<&str>,
        limit: usize,
        features: &miumiu_core::FeatureSnapshot,
    ) -> WorkResult<Page<SessionGoal>> {
        let page = self
            .engine
            .store
            .index_page(&session_prefix(session), after, limit.min(32))?;
        let mut items = Vec::new();
        for work in page.items {
            let state = work.personal_goal.clone().ok_or(WorkError::NotFound)?;
            let spec = self.engine.store.spec(work.work_id, work.spec_revision)?;
            let goal = spec
                .definition
                .personal_goal
                .as_ref()
                .ok_or(WorkError::NotFound)?;
            let detail = self.detail(work.work_id, features)?;
            if detail.view.revision != work.revision {
                continue;
            }
            let delivered: BTreeSet<_> = detail
                .delivery
                .iter()
                .filter(|d| d.spec_revision == work.spec_revision)
                .flat_map(|d| d.artifacts.iter().map(|a| a.requirement.as_str()))
                .collect();
            let todo = spec
                .definition
                .requirements
                .iter()
                .zip(detail.requirements)
                .map(|(r, text)| GoalTodo {
                    requirement: r.key.clone(),
                    text,
                    delivered: delivered.contains(r.key.as_str()),
                })
                .collect();
            items.push(SessionGoal {
                work_id: work.work_id,
                revision: work.revision,
                state,
                work_phase: work.phase(),
                goal: detail.goal,
                completion: spec.definition.completion,
                schedule: goal.schedule.clone(),
                plan: self.text_preview(work.work_id, &goal.plan, 4096)?,
                todo,
            });
        }
        Ok(Page {
            items,
            next: page.next,
        })
    }

    /// A trigger and its cursor advancement share the normal Work transaction.
    /// The stable operation identity can never append the same input twice.
    pub(crate) fn deliver_due_goals(
        &self,
        features: &miumiu_core::FeatureSnapshot,
        after: Option<&str>,
        running_since_ms: u64,
    ) -> WorkResult<Option<String>> {
        let now = super::engine::now_ms();
        let page = self.engine.store.index_page("goals/due/", after, 32)?;
        for work in page.items {
            let Some(due) = work.scheduled_at() else {
                continue;
            };
            if due > now {
                return Ok(None);
            }
            let spec = self.engine.store.spec(work.work_id, work.spec_revision)?;
            if spec
                .definition
                .mandate
                .features
                .ensure_attenuates(features)
                .is_err()
            {
                continue;
            }
            let Some(grant) = work
                .personal_goal
                .as_ref()
                .and_then(|g| g.review_source.clone())
            else {
                continue;
            };
            let schedule = spec
                .definition
                .personal_goal
                .as_ref()
                .and_then(|p| p.schedule.as_ref())
                .ok_or(WorkError::Corrupt("scheduled Work lost its plan".into()))?;
            let (occurrence, _, _) = schedule.occurrence(due, now, running_since_ms)?;
            let operation_id = super::context::operation(&format!(
                "goal/{}/{}/{occurrence}",
                work.work_id, work.spec_revision
            ));
            let user = UserAuthority::from_local_input(grant, features.clone());
            let result = self.engine.command(
                &user,
                WorkCommand {
                    operation_id,
                    work_id: work.work_id,
                    expected_revision: work.revision,
                    action: UserAction::DeliverScheduled {
                        due_ms: due,
                        observed_at_ms: now,
                        running_since_ms,
                    },
                },
            );
            match result {
                Ok(_) => self.wake.notify_one(),
                Err(WorkError::RevisionConflict { .. } | WorkError::StaleExecution) => {}
                Err(error) => {
                    tracing::warn!(work_id=%work.work_id,%error,"scheduled input remains pending")
                }
            }
        }
        Ok(page.next)
    }
}
