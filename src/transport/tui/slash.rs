use super::state::SkillEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SlashCommand {
    Help,
    Model,
    Exit,
    Clear,
    New,
    Session,
    Tools,
    Tool,
    Agents,
    Agent,
    Skills,
    Skill,
    Providers,
    Models,
    Workflows,
    Workflow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SlashEntryKind {
    Command(SlashCommand),
    Skill { skill_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SlashEntry {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) kind: SlashEntryKind,
    pub(super) accepts_argument: bool,
    pub(super) source: &'static str,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SlashRegistry {
    entries: Vec<SlashEntry>,
}

impl SlashRegistry {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub(super) fn register_command(
        &mut self,
        name: &str,
        description: &str,
        command: SlashCommand,
        accepts_argument: bool,
    ) {
        self.entries.push(SlashEntry {
            name: name.to_string(),
            description: description.to_string(),
            kind: SlashEntryKind::Command(command),
            accepts_argument,
            source: "Command",
        });
    }

    pub(super) fn register_skill(&mut self, skill: &SkillEntry) {
        self.entries.push(SlashEntry {
            name: skill.name.clone(),
            description: skill.preview.clone(),
            kind: SlashEntryKind::Skill {
                skill_name: skill.name.clone(),
            },
            accepts_argument: true,
            source: "Skill",
        });
    }

    pub(super) fn register_defaults(mut self, skills: &[SkillEntry]) -> Self {
        self.register_command("help", "Show slash command help", SlashCommand::Help, false);
        self.register_command(
            "model",
            "Inspect or switch the chat model",
            SlashCommand::Model,
            true,
        );
        self.register_command("exit", "Leave the TUI", SlashCommand::Exit, false);
        self.register_command("quit", "Leave the TUI", SlashCommand::Exit, false);
        self.register_command(
            "clear",
            "Clear transcript and reset agent history",
            SlashCommand::Clear,
            false,
        );
        self.register_command("new", "Start a fresh session", SlashCommand::New, false);
        self.register_command(
            "session",
            "Show the current session id",
            SlashCommand::Session,
            false,
        );
        self.register_command("tools", "List available tools", SlashCommand::Tools, false);
        self.register_command("tool", "Inspect a tool schema", SlashCommand::Tool, true);
        self.register_command(
            "agents",
            "List available agents",
            SlashCommand::Agents,
            false,
        );
        self.register_command("agent", "Set the active @agent", SlashCommand::Agent, true);
        self.register_command(
            "skills",
            "List available skills",
            SlashCommand::Skills,
            false,
        );
        self.register_command("skill", "Set the active skill", SlashCommand::Skill, true);
        self.register_command(
            "providers",
            "List providers with key source",
            SlashCommand::Providers,
            false,
        );
        self.register_command(
            "models",
            "List catalog models (optionally filtered by provider)",
            SlashCommand::Models,
            true,
        );
        self.register_command(
            "workflows",
            "List available Rhai workflow scripts",
            SlashCommand::Workflows,
            false,
        );
        self.register_command(
            "workflow",
            "Run a Rhai workflow script by name",
            SlashCommand::Workflow,
            true,
        );

        for skill in skills {
            self.register_skill(skill);
        }

        self.entries
            .sort_by(|left, right| left.name.cmp(&right.name));
        self
    }

    pub(super) fn find_exact(&self, name: &str) -> Option<&SlashEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    pub(super) fn suggestions(&self, query: &str) -> Vec<SlashEntry> {
        let normalized = query.trim();
        let mut results: Vec<SlashEntry> = self
            .entries
            .iter()
            .filter(|entry| {
                normalized.is_empty()
                    || entry.name.starts_with(normalized)
                    || entry.name.contains(normalized)
                    || entry
                        .description
                        .to_lowercase()
                        .contains(&normalized.to_lowercase())
            })
            .cloned()
            .collect();

        results.sort_by(|left, right| {
            let left_prefix = left.name.starts_with(normalized);
            let right_prefix = right.name.starts_with(normalized);
            right_prefix
                .cmp(&left_prefix)
                .then_with(|| left.name.cmp(&right.name))
        });
        results
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_suggests_prefix_matches_first() {
        let registry = SlashRegistry::new().register_defaults(&[]);
        let results = registry.suggestions("he");
        assert_eq!(
            results.first().map(|entry| entry.name.as_str()),
            Some("help")
        );
    }

    #[test]
    fn registry_can_find_exact_entry() {
        let registry = SlashRegistry::new().register_defaults(&[]);
        let entry = registry
            .find_exact("exit")
            .expect("exit slash should exist");
        assert!(matches!(
            entry.kind,
            SlashEntryKind::Command(SlashCommand::Exit)
        ));
    }
}
