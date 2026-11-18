use super::state::SkillEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlashCommand {
    Help,
    Model,
    Harness,
    Abort,
    Panel,
    Status,
    Memory,
    Logs,
    Reload,
    Tasks,
    Sessions,
    Export,
    Undo,
    Redo,
    Compact,
    Thinking,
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
    History,
    Source,
    Graph,
    Template,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlashEntryKind {
    Command(SlashCommand),
    Skill { skill_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlashEntry {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) kind: SlashEntryKind,
    pub(crate) accepts_argument: bool,
    pub(crate) source: &'static str,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SlashRegistry {
    entries: Vec<SlashEntry>,
}

impl SlashRegistry {
    pub(crate) fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub(crate) fn register_command(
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

    pub(crate) fn register_skill(&mut self, skill: &SkillEntry) {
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

    pub(crate) fn register_defaults(mut self, skills: &[SkillEntry]) -> Self {
        self.register_command("help", "Show slash command help", SlashCommand::Help, false);
        self.register_command(
            "harness",
            "Inspect or select the execution harness",
            SlashCommand::Harness,
            true,
        );
        self.register_command("model", "Choose the chat model", SlashCommand::Model, true);
        self.register_command(
            "abort",
            "Abort the current turn",
            SlashCommand::Abort,
            false,
        );
        self.register_command(
            "panel",
            "Toggle runtime details",
            SlashCommand::Panel,
            false,
        );
        self.register_command(
            "details",
            "Toggle runtime details",
            SlashCommand::Panel,
            false,
        );
        self.register_command("status", "Show runtime status", SlashCommand::Status, false);
        self.register_command(
            "memory",
            "Recall memories or retract one by typed id",
            SlashCommand::Memory,
            true,
        );
        self.register_command(
            "logs",
            "Show recent turns or tool calls",
            SlashCommand::Logs,
            true,
        );
        self.register_command(
            "reload",
            "Hot-reload config, standing orders, and MCP servers",
            SlashCommand::Reload,
            false,
        );
        self.register_command(
            "tasks",
            "Show background task snapshot",
            SlashCommand::Tasks,
            false,
        );
        self.register_command(
            "sessions",
            "Browse and resume conversations",
            SlashCommand::Sessions,
            false,
        );
        self.register_command(
            "resume",
            "Browse and resume conversations",
            SlashCommand::Sessions,
            false,
        );
        self.register_command(
            "continue",
            "Browse and resume conversations",
            SlashCommand::Sessions,
            false,
        );
        self.register_command(
            "export",
            "Export the current transcript as Markdown",
            SlashCommand::Export,
            true,
        );
        self.register_command(
            "undo",
            "Undo the last visible user turn",
            SlashCommand::Undo,
            false,
        );
        self.register_command(
            "redo",
            "Redo the last undone user turn",
            SlashCommand::Redo,
            false,
        );
        self.register_command(
            "compact",
            "Compact older conversation context",
            SlashCommand::Compact,
            false,
        );
        self.register_command(
            "thinking",
            "Toggle reasoning blocks in the transcript",
            SlashCommand::Thinking,
            false,
        );
        self.register_command("exit", "Leave the TUI", SlashCommand::Exit, false);
        self.register_command("quit", "Leave the TUI", SlashCommand::Exit, false);
        self.register_command("q", "Leave the TUI", SlashCommand::Exit, false);
        self.register_command(
            "clear",
            "Clear transcript and reset agent history",
            SlashCommand::Clear,
            false,
        );
        self.register_command("new", "Start a fresh session", SlashCommand::New, false);
        self.register_command(
            "session",
            "Show, switch, or create a session",
            SlashCommand::Session,
            true,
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
        self.register_command(
            "history",
            "List original history positions for this session",
            SlashCommand::History,
            true,
        );
        self.register_command(
            "source",
            "Read an original: /source <sequence> [offset]",
            SlashCommand::Source,
            true,
        );
        self.register_command(
            "graph",
            "Plan, inspect, and control durable graph runs",
            SlashCommand::Graph,
            true,
        );
        self.register_command(
            "template",
            "List or run published graph workflow templates",
            SlashCommand::Template,
            true,
        );

        for skill in skills {
            self.register_skill(skill);
        }

        self.entries
            .sort_by(|left, right| left.name.cmp(&right.name));
        self
    }

    pub(crate) fn find_exact(&self, name: &str) -> Option<&SlashEntry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    pub(crate) fn entries(&self) -> &[SlashEntry] {
        &self.entries
    }

    pub(crate) fn suggestions(&self, query: &str) -> Vec<SlashEntry> {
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
            let left_exact = left.name == normalized;
            let right_exact = right.name == normalized;
            let left_prefix = left.name.starts_with(normalized);
            let right_prefix = right.name.starts_with(normalized);
            right_exact
                .cmp(&left_exact)
                .then_with(|| right_prefix.cmp(&left_prefix))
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

    #[test]
    fn registry_suggestions_prioritize_exact_match() {
        let registry = SlashRegistry::new().register_defaults(&[]);
        let results = registry.suggestions("q");
        assert_eq!(results.first().map(|entry| entry.name.as_str()), Some("q"));
    }

    #[test]
    fn registry_includes_interactive_control_commands() {
        let registry = SlashRegistry::new().register_defaults(&[]);
        for command in [
            "abort", "compact", "details", "graph", "logs", "memory", "q", "redo", "reload",
            "status", "template", "thinking", "undo",
        ] {
            assert!(
                registry.find_exact(command).is_some(),
                "{command} slash should exist"
            );
        }
    }
}
