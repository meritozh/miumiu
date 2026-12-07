//! Incremental specifications preserve every field the human did not change.
use super::*;
use std::collections::BTreeSet;

pub use miumiu_contracts::work::{AttentionVersion, BudgetAmendment, SpecAmendment, TextAmendment};

impl WorkRuntime {
    pub(super) fn apply_amendment(
        &self,
        work: miumiu_core::WorkId,
        mut patch: SpecAmendment,
        features: &miumiu_core::FeatureSnapshot,
    ) -> WorkResult<SpecDraft> {
        let mut spec = self.store.spec(work, patch.base_spec_revision)?.definition;
        let state = self.store.work(work)?;
        if state.spec_revision != patch.base_spec_revision {
            return Err(WorkError::RevisionConflict {
                expected: patch.base_spec_revision,
                actual: state.spec_revision,
            });
        }
        if let Some(plan) = &patch.personal_goal {
            plan.validate()?;
            self.runtime
                .assert_chat_session(&plan.session)
                .map_err(|_| WorkError::Invalid("a personal goal requires a chat session"))?;
        }
        if patch
            .goal
            .as_ref()
            .is_some_and(|s| s.trim().is_empty() || s.len() > 32 * 1024)
            || patch.requirements.len() > 32
            || patch.constraints.len() > 64
        {
            return Err(WorkError::Invalid("empty goal or too many text amendments"));
        }
        if patch.add_directories.len()
            + patch.remove_directories.len()
            + patch.add_web_origins.len()
            + patch.remove_web_origins.len()
            > 64
        {
            return Err(WorkError::LimitExceeded);
        }
        validate_amendment_targets(
            &patch.requirements,
            &spec.requirements,
            |r, target| r.key == target || r.description == target,
        )?;
        validate_amendment_targets(&patch.constraints, &spec.constraints, |c, target| {
            c == target
        })?;
        for path in &mut patch.add_directories {
            if !features.contains_feature_id(crate::features::WORKSPACE_READ)
                || !spec
                    .mandate
                    .features
                    .contains_feature_id(crate::features::WORKSPACE_READ)
            {
                return Err(WorkError::Unauthorized);
            }
            *path = self
                .sandbox()
                .jail(
                    path.to_str()
                        .ok_or(WorkError::Invalid("non UTF-8 directory"))?,
                )
                .map_err(|_| WorkError::Invalid("directory is outside daemon sandbox"))?;
            if !path.is_dir() {
                return Err(WorkError::Invalid("source directory does not exist"));
            }
        }
        for origin in &mut patch.add_web_origins {
            if !features.contains_feature_id(crate::features::NETWORK_WEB)
                || !spec
                    .mandate
                    .features
                    .contains_feature_id(crate::features::NETWORK_WEB)
            {
                return Err(WorkError::Unauthorized);
            }
            *origin = super::runtime::exact_origin(origin)?;
        }
        for origin in &mut patch.remove_web_origins {
            *origin = super::runtime::exact_origin(origin)?;
        }
        for path in &patch.remove_directories {
            if !spec
                .mandate
                .resources
                .iter()
                .any(|r| matches!(r, WorkResource::Directory { path: p, .. } if p == path))
            {
                return Err(WorkError::Invalid(
                    "removed directory does not name an existing grant",
                ));
            }
        }
        for origin in &patch.remove_web_origins {
            if !spec
                .mandate
                .resources
                .iter()
                .any(|r| matches!(r, WorkResource::WebOrigin { origin: o } if o == origin))
            {
                return Err(WorkError::Invalid(
                    "removed origin does not name an existing grant",
                ));
            }
        }
        if let Some(plan) = patch.personal_goal {
            spec.personal_goal = Some(plan);
        }
        if let Some(goal) = patch.goal {
            spec.goal = goal;
        }
        let mut next_requirement_id = spec.requirements.len() + 1;
        for change in patch.requirements {
            match change {
                TextAmendment::Add { text } => {
                    while spec
                        .requirements
                        .iter()
                        .any(|r| r.key == format!("requirement-{next_requirement_id}"))
                    {
                        next_requirement_id += 1;
                    }
                    let key = format!("requirement-{next_requirement_id}");
                    next_requirement_id += 1;
                    spec.requirements.push(DeliveryRequirement {
                        key,
                        description: text,
                    });
                }
                TextAmendment::Replace { target, text } => {
                    let item = spec
                        .requirements
                        .iter_mut()
                        .find(|r| r.key == target || r.description == target)
                        .ok_or(WorkError::Invalid("requirement target not found"))?;
                    item.description = text;
                }
                TextAmendment::Remove { target } => {
                    spec.requirements
                        .retain(|r| r.key != target && r.description != target);
                }
            }
        }
        if spec.requirements.is_empty() || spec.requirements.len() > MAX_DELIVERABLES {
            return Err(WorkError::Invalid(
                "a bounded delivery agreement must remain",
            ));
        }
        for change in patch.constraints {
            match change {
                TextAmendment::Add { text } => spec.constraints.push(text),
                TextAmendment::Replace { target, text } => {
                    let item = spec
                        .constraints
                        .iter_mut()
                        .find(|c| **c == target)
                        .ok_or(WorkError::Invalid("constraint target not found"))?;
                    *item = text;
                }
                TextAmendment::Remove { target } => spec.constraints.retain(|c| c != &target),
            }
        }
        if spec.constraints.len() > 64 {
            return Err(WorkError::Invalid("too many constraints"));
        }
        spec.mandate.resources.retain(|r| match r {
            WorkResource::Directory { path, .. } => !patch.remove_directories.contains(path),
            WorkResource::WebOrigin { origin } => !patch.remove_web_origins.contains(origin),
            _ => true,
        });
        for resource in patch
            .add_directories
            .into_iter()
            .map(|p| WorkResource::Directory {
                path: p,
                writable: false,
            })
            .chain(
                patch
                    .add_web_origins
                    .into_iter()
                    .map(|o| WorkResource::WebOrigin { origin: o }),
            )
        {
            if !spec.mandate.resources.contains(&resource) {
                spec.mandate.resources.push(resource);
            }
        }
        if !spec.mandate.resources.iter().any(|r| {
            matches!(
                r,
                WorkResource::Directory { .. }
                    | WorkResource::WebOrigin { .. }
                    | WorkResource::CodingProject(_)
            )
        }) {
            return Err(WorkError::Invalid("bounded research sources must remain"));
        }
        if let Some(shell) = patch.shell {
            let project = spec
                .mandate
                .resources
                .iter_mut()
                .find_map(|r| match r {
                    WorkResource::CodingProject(p) => Some(p),
                    _ => None,
                })
                .ok_or(WorkError::Invalid("no coding environment"))?;
            if shell
                && (!features.contains_feature_id(crate::features::PROCESS_SHELL)
                    || !spec
                        .mandate
                        .features
                        .contains_feature_id(crate::features::PROCESS_SHELL))
            {
                return Err(WorkError::Unauthorized);
            }
            project.shell = shell;
            if shell {
                spec.mandate.actions.insert(WorkAction::ExecuteShell);
            } else {
                spec.mandate.actions.remove(&WorkAction::ExecuteShell);
            }
        }
        if let Some(policy) = patch.completion {
            spec.completion = policy;
        }
        patch
            .max_model_calls
            .apply(&mut spec.mandate.budget.max_model_calls);
        patch.max_tokens.apply(&mut spec.mandate.budget.max_tokens);
        patch
            .max_active_ms
            .apply(&mut spec.mandate.budget.max_active_ms);
        Ok(spec)
    }
}

fn validate_amendment_targets<T>(
    changes: &[TextAmendment],
    existing: &[T],
    matches: impl Fn(&T, &str) -> bool,
) -> WorkResult<()> {
    let mut edited = BTreeSet::new();
    for change in changes {
        let (target, text) = match change {
            TextAmendment::Add { text } => (None, Some(text)),
            TextAmendment::Replace { target, text } => (Some(target), Some(text)),
            TextAmendment::Remove { target } => (Some(target), None),
        };
        if text.is_some_and(|s| s.trim().is_empty() || s.len() > 32 * 1024) {
            return Err(WorkError::Invalid("invalid amendment text"));
        }
        if let Some(target) = target {
            let Some(index) = existing.iter().position(|item| matches(item, target)) else {
                return Err(WorkError::Invalid(
                    "amendment needs a unique exact prior reference",
                ));
            };
            if !edited.insert(index) {
                return Err(WorkError::Invalid(
                    "amendment needs a unique exact prior reference",
                ));
            }
        }
    }
    Ok(())
}
