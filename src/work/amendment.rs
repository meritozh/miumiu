//! Incremental specifications preserve every field the human did not change.
use super::context::SaveContent;
use super::*;
use mmdb::{context::RecordPin, native_memory::OperationId};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextAmendment {
    Add { text: String },
    Replace { reference: RecordPin, text: String },
    Remove { reference: RecordPin },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BudgetAmendment {
    #[default]
    Keep,
    Set(u64),
    Clear,
}
impl BudgetAmendment {
    fn apply(&self, value: &mut Option<u64>) {
        match self {
            Self::Keep => {}
            Self::Set(v) => *value = Some(*v),
            Self::Clear => *value = None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecAmendment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<GoalPlanInput>,
    pub base_spec_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<bool>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub requirements: Vec<TextAmendment>,
    #[serde(default)]
    pub constraints: Vec<TextAmendment>,
    #[serde(default)]
    pub add_directories: Vec<PathBuf>,
    #[serde(default)]
    pub remove_directories: Vec<PathBuf>,
    #[serde(default)]
    pub add_web_origins: Vec<String>,
    #[serde(default)]
    pub remove_web_origins: Vec<String>,
    #[serde(default)]
    pub completion: Option<CompletionPolicy>,
    #[serde(default)]
    pub max_model_calls: BudgetAmendment,
    #[serde(default)]
    pub max_tokens: BudgetAmendment,
    #[serde(default)]
    pub max_active_ms: BudgetAmendment,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttentionVersion {
    pub attention: u64,
    pub revision: u64,
}

impl WorkRuntime {
    /// Validate all references and resource changes before freezing an intent.
    pub(super) fn normalize_amendment(
        &self,
        work: miumiu_core::WorkId,
        mut patch: SpecAmendment,
        features: &miumiu_core::FeatureSnapshot,
    ) -> WorkResult<SpecAmendment> {
        let base = self.engine.store.spec(work, patch.base_spec_revision)?;
        let state = self.engine.store.work(work)?;
        if let Some(plan) = &patch.personal_goal {
            plan.validate()?;
            self.engine
                .runtime
                .assert_chat_session(&plan.session)
                .map_err(|_| WorkError::Invalid("a personal goal requires a chat session"))?;
        }
        if state.spec_revision != patch.base_spec_revision {
            return Err(WorkError::RevisionConflict {
                expected: patch.base_spec_revision,
                actual: state.spec_revision,
            });
        }
        if patch.goal.as_ref().is_some_and(|s| s.trim().is_empty())
            || patch.requirements.len() > 32
            || patch.constraints.len() > 64
        {
            return Err(WorkError::Invalid("empty goal or too many text amendments"));
        }
        validate_text_changes(
            &patch.requirements,
            base.definition.requirements.iter().map(|r| &r.description),
        )?;
        validate_text_changes(&patch.constraints, base.definition.constraints.iter())?;
        if patch.add_directories.len()
            + patch.remove_directories.len()
            + patch.add_web_origins.len()
            + patch.remove_web_origins.len()
            > 64
        {
            return Err(WorkError::LimitExceeded);
        }
        for path in &mut patch.add_directories {
            if !features.contains_feature_id(crate::features::WORKSPACE_READ)
                || !base
                    .definition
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
                || !base
                    .definition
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
            if !base
                .definition
                .mandate
                .resources
                .iter()
                .any(|r| matches!(r, WorkResource::Directory {path: p, ..} if p == path))
            {
                return Err(WorkError::Invalid(
                    "removed directory does not name an existing grant",
                ));
            }
        }
        for origin in &patch.remove_web_origins {
            if !base
                .definition
                .mandate
                .resources
                .iter()
                .any(|r| matches!(r, WorkResource::WebOrigin {origin: o} if o == origin))
            {
                return Err(WorkError::Invalid(
                    "removed origin does not name an existing grant",
                ));
            }
        }
        let retained_requirements = base.definition.requirements.len()
            + patch
                .requirements
                .iter()
                .filter(|v| matches!(v, TextAmendment::Add { .. }))
                .count()
            - patch
                .requirements
                .iter()
                .filter(|v| matches!(v, TextAmendment::Remove { .. }))
                .count();
        if retained_requirements == 0 || retained_requirements > MAX_DELIVERABLES {
            return Err(WorkError::Invalid(
                "a bounded delivery agreement must remain",
            ));
        }
        Ok(patch)
    }

    pub(super) fn amend_spec(
        &self,
        operation: OperationId,
        work: miumiu_core::WorkId,
        patch: &SpecAmendment,
        user: &UserAuthority,
        linked: &mut Vec<RecordPin>,
    ) -> WorkResult<SpecDraft> {
        let mut spec = self
            .engine
            .store
            .spec(work, patch.base_spec_revision)?
            .definition;
        let save = |key: &str, text: &str| -> WorkResult<RecordPin> {
            Ok(self
                .context
                .save(SaveContent {
                    identity: format!("intake/{operation}/amend/{key}"),
                    work_id: Some(work),
                    binding: None,
                    run_id: None,
                    kind: ContentKind::Note,
                    body: text.into(),
                    sources: vec![user.source.clone()],
                })?
                .pin)
        };
        if let Some(plan) = &patch.personal_goal {
            let pin = save("goal-plan", &plan.plan)?;
            linked.push(pin.clone());
            spec.personal_goal = Some(plan.pinned(pin));
        }
        if let Some(goal) = &patch.goal {
            spec.goal = save("goal", goal)?;
            linked.push(spec.goal.clone());
        }
        for (index, change) in patch.requirements.iter().enumerate() {
            let key = format!("requirement-{operation}-{index}");
            match change {
                TextAmendment::Add { text } => {
                    let pin = save(&key, text)?;
                    linked.push(pin.clone());
                    spec.requirements.push(DeliveryRequirement {
                        key,
                        description: pin,
                    });
                }
                TextAmendment::Replace { reference, text } => {
                    let item = spec
                        .requirements
                        .iter_mut()
                        .find(|r| &r.description == reference)
                        .ok_or(WorkError::Invalid("requirement reference changed"))?;
                    item.description = save(&key, text)?;
                    linked.push(item.description.clone());
                }
                TextAmendment::Remove { reference } => {
                    spec.requirements.retain(|r| &r.description != reference)
                }
            }
        }
        for (index, change) in patch.constraints.iter().enumerate() {
            let key = format!("constraint-{index}");
            match change {
                TextAmendment::Add { text } => {
                    let pin = save(&key, text)?;
                    linked.push(pin.clone());
                    spec.constraints.push(pin);
                }
                TextAmendment::Replace { reference, text } => {
                    let pin = spec
                        .constraints
                        .iter_mut()
                        .find(|r| *r == reference)
                        .ok_or(WorkError::Invalid("constraint reference changed"))?;
                    *pin = save(&key, text)?;
                    linked.push(pin.clone());
                }
                TextAmendment::Remove { reference } => spec.constraints.retain(|r| r != reference),
            }
        }
        spec.mandate.resources.retain(|r| match r {
            WorkResource::Directory { path, .. } => !patch.remove_directories.contains(path),
            WorkResource::WebOrigin { origin } => !patch.remove_web_origins.contains(origin),
            _ => true,
        });
        for resource in patch
            .add_directories
            .iter()
            .map(|p| WorkResource::Directory {
                path: p.clone(),
                writable: false,
            })
            .chain(
                patch
                    .add_web_origins
                    .iter()
                    .map(|o| WorkResource::WebOrigin { origin: o.clone() }),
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
                && (!user
                    .features
                    .contains_feature_id(crate::features::PROCESS_SHELL)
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

fn validate_text_changes<'a>(
    changes: &[TextAmendment],
    original: impl Iterator<Item = &'a RecordPin>,
) -> WorkResult<()> {
    let existing: BTreeSet<_> = original.collect();
    let mut edited = BTreeSet::new();
    for change in changes {
        let (reference, text) = match change {
            TextAmendment::Add { text } => (None, Some(text)),
            TextAmendment::Replace { reference, text } => (Some(reference), Some(text)),
            TextAmendment::Remove { reference } => (Some(reference), None),
        };
        if text.is_some_and(|s| s.trim().is_empty() || s.len() > 32 * 1024) {
            return Err(WorkError::Invalid("invalid amendment text"));
        }
        if let Some(pin) = reference {
            if !existing.contains(pin) || !edited.insert(pin) {
                return Err(WorkError::Invalid(
                    "amendment needs a unique exact prior reference",
                ));
            }
        }
    }
    Ok(())
}
