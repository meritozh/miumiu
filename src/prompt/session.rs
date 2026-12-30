//! Stable inputs to a builtin session head. Time and other turn-specific
//! context belong in entries. The owner card is a separate head field.
use super::{PromptRequest, PromptRuntime, PromptTarget, MEMORY_PROMPT_GUIDANCE};
use crate::skills::SkillCatalog;
use miumiu_core::workspace::ProjectRecord;
use miumiu_core::profiles::{FeatureId, FeatureSnapshot, KNOWLEDGE_MEMORY};
use std::path::Path;

pub struct SessionPrompts(PromptRuntime);

impl SessionPrompts {
    pub fn new(orders: &[serde_json::Value], skills: &SkillCatalog) -> anyhow::Result<Self> {
        let prompts = PromptRuntime::new();
        prompts.register_base(orders)?;
        prompts.register_project(PromptTarget::System)?;
        if !skills.packages.is_empty() {
            prompts.register_skills(skills)?;
        }
        prompts.add(
            "feature/memory-guidance",
            25,
            PromptTarget::System,
            Some(FeatureId::new(KNOWLEDGE_MEMORY)?),
            |_| MEMORY_PROMPT_GUIDANCE.into(),
        )?;
        Ok(Self(prompts))
    }

    /// Use the resolved workspace supplied to OpenSession, including when
    /// the project has no workspace of its own. The kernel allocates the id.
    pub fn system(
        &self,
        features: &FeatureSnapshot,
        cwd: &Path,
        project: Option<&ProjectRecord>,
        agents: &str,
    ) -> String {
        let request = PromptRequest {
            session_id: String::new(),
            project: project.cloned(),
        };
        let base = self.0.render(features, &request).system;
        let mut system = format!("{base}\n\nContext:\n- Workspace: {}", cwd.display());
        if !agents.is_empty() {
            system.push_str("\n\n");
            system.push_str(agents);
        }
        system
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_core::profiles::standard_snapshot;
    use serde_json::json;

    #[test]
    fn session_system_uses_only_stable_granted_instructions() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("SKILL.md"),
            "---\nname: Demo\ndescription: Check citations\n---\nprivate body",
        )
        .unwrap();
        let report = crate::skills::load_skill_roots(&[tmp.path().display().to_string()]);
        let skills = SkillCatalog::new(report, false);
        let prompts = SessionPrompts::new(&[json!("Be precise")], &skills).unwrap();
        let mut project = ProjectRecord {
            id: "demo".into(),
            name: "Example".into(),
            workspace_root: None,
            instructions: Some("Use local sources".into()),
            created_at_ts: 1,
            updated_at_ts: 1,
        };
        let full = standard_snapshot();
        let cwd = tmp.path();
        let frozen = prompts.system(&full, cwd, Some(&project), "local instructions");
        assert_eq!(
            prompts.system(&full, cwd, Some(&project), "local instructions"),
            frozen
        );
        assert!(frozen.ends_with(&format!("Workspace: {}\n\nlocal instructions", cwd.display())));
        assert!(frozen.contains("Be precise") && frozen.contains("Use local sources"));
        assert!(frozen.contains("web_search") && frozen.contains("Demo: Check citations"));
        assert!(frozen.contains("opening memory card") && frozen.contains("call recall"));
        assert!(frozen.contains("recalled memories"));
        for omitted in [
            "private body",
            "Current time",
            "search_history",
            "RecordPins",
        ] {
            assert!(!frozen.contains(omitted));
        }
        project.instructions = Some("Changed instructions".into());
        let limited = prompts.system(&FeatureSnapshot::default(), cwd, Some(&project), "");
        assert!(limited.ends_with(&format!("Workspace: {}", cwd.display())));
        assert!(limited.contains("Be precise") && limited.contains("Changed instructions"));
        assert!(!frozen.contains("Changed instructions"));
        for omitted in ["web_search", "Demo", "skill_read", "call recall", "recalled memories"] {
            assert!(!limited.contains(omitted));
        }
        let empty = SessionPrompts::new(&[], &SkillCatalog::default())
            .unwrap()
            .system(&full, cwd, None, "");
        assert!(!empty.contains("skill_read") && !empty.contains("Project:"));
    }
}
