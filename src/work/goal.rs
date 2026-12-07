//! A personal goal binds a reviewed plan to a Work. All actual execution,
//! pause, input consumption and delivery still belong to that Work.
use super::{contracts::*, model::WorkState, *};
use mmdb::context::RecordPin;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub use miumiu_contracts::work::{GoalPlan, GoalSchedule, MissedTrigger};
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalTodo {
    pub requirement: String,
    pub text: String,
    pub delivered: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionGoal {
    pub work_id: miumiu_core::WorkId,
    pub revision: u64,
    pub state: GoalState,
    pub work_phase: WorkPhase,
    pub goal: String,
    pub completion: CompletionPolicy,
    pub plan: String,
    pub schedule: Option<GoalSchedule>,
    pub todo: Vec<GoalTodo>,
}
impl WorkRuntime {
    pub fn session_goals(
        &self,
        session: &str,
        after: Option<&str>,
        limit: usize,
        _features: &miumiu_core::FeatureSnapshot,
    ) -> WorkResult<Page<SessionGoal>> {
        let limit = if limit == 0 {
            DEFAULT_PAGE_SIZE
        } else {
            limit
        }
        .min(32);
        let mut cursor = after.map(str::to_owned);
        let mut items = Vec::new();
        loop {
            let page = self.store.list(cursor.as_deref(), 32)?;
            for work in page.items {
                let Some(state) = work.personal_goal.clone() else {
                    continue;
                };
                if state.session != session {
                    continue;
                }
                let spec = self.store.spec(work.work_id, work.spec_revision)?;
                let Some(goal) = spec.definition.personal_goal.as_ref() else {
                    continue;
                };
                let delivery = work
                    .current_delivery
                    .map(|number| {
                        self.store
                            .require::<Delivery>(&super::store::numbered(
                                work.work_id,
                                "delivery",
                                number,
                            ))
                            .map(|v| v.value)
                    })
                    .transpose()?;
                if self.store.work(work.work_id)?.revision != work.revision {
                    continue;
                }
                let delivered: BTreeSet<_> = delivery
                    .iter()
                    .filter(|d| d.spec_revision == work.spec_revision)
                    .flat_map(|d| d.artifacts.iter().map(|a| a.requirement.as_str()))
                    .collect();
                let todo = spec
                    .definition
                    .requirements
                    .iter()
                    .map(|r| GoalTodo {
                        requirement: r.key.clone(),
                        text: r.description.clone(),
                        delivered: delivered.contains(r.key.as_str()),
                    })
                    .collect();
                items.push(SessionGoal {
                    work_id: work.work_id,
                    revision: work.revision,
                    state,
                    work_phase: work.phase(),
                    goal: spec.definition.goal,
                    completion: spec.definition.completion,
                    schedule: goal.schedule.clone(),
                    plan: goal.plan.clone(),
                    todo,
                });
                if items.len() >= limit {
                    return Ok(Page {
                        items,
                        next: page.next,
                    });
                }
            }
            if page.next.is_none() {
                return Ok(Page { items, next: None });
            }
            cursor = page.next;
        }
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
        let page = self.store.list(after, 32)?;
        for work in page.items {
            let Some(due) = work.scheduled_at() else {
                continue;
            };
            if due > now {
                continue;
            }
            let spec = self.store.spec(work.work_id, work.spec_revision)?;
            if spec
                .definition
                .mandate
                .features
                .ensure_attenuates(features)
                .is_err()
            {
                continue;
            }
            if work
                .personal_goal
                .as_ref()
                .and_then(|g| g.review_source.as_ref())
                .is_none()
            {
                continue;
            }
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
            let result = self.internal(
                work.work_id,
                work.revision,
                operation_id,
                InternalAction::DeliverScheduled {
                    due_ms: due,
                    observed_at_ms: now,
                    running_since_ms,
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
