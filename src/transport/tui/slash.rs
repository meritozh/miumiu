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

const DEFAULT_COMMANDS: &[(&str, &str, SlashCommand, bool)] = &[
    ("help", "Show slash command help", SlashCommand::Help, false),
    ("harness", "Inspect or select the execution harness", SlashCommand::Harness, true),
    ("model", "Choose the chat model", SlashCommand::Model, true),
    ("abort", "Abort the current turn", SlashCommand::Abort, false),
    ("panel", "Toggle runtime details", SlashCommand::Panel, false),
    ("details", "Toggle runtime details", SlashCommand::Panel, false),
    ("status", "Show runtime status", SlashCommand::Status, false),
    ("memory", "Recall memories or retract one by typed id", SlashCommand::Memory, true),
    ("logs", "Show recent turns or tool calls", SlashCommand::Logs, true),
    ("reload", "Hot-reload config, standing orders, and MCP servers", SlashCommand::Reload, false),
    ("tasks", "Show background task snapshot", SlashCommand::Tasks, false),
    ("sessions", "Browse and resume conversations", SlashCommand::Sessions, false),
    ("resume", "Browse and resume conversations", SlashCommand::Sessions, false),
    ("continue", "Browse and resume conversations", SlashCommand::Sessions, false),
    ("export", "Export the current transcript as Markdown", SlashCommand::Export, true),
    ("undo", "Undo the last visible user turn", SlashCommand::Undo, false),
    ("redo", "Redo the last undone user turn", SlashCommand::Redo, false),
    ("compact", "Compact older conversation context", SlashCommand::Compact, false),
    ("thinking", "Toggle reasoning blocks in the transcript", SlashCommand::Thinking, false),
    ("exit", "Leave the TUI", SlashCommand::Exit, false),
    ("quit", "Leave the TUI", SlashCommand::Exit, false),
    ("q", "Leave the TUI", SlashCommand::Exit, false),
    ("clear", "Clear transcript and reset agent history", SlashCommand::Clear, false),
    ("new", "Start a fresh session", SlashCommand::New, false),
    ("session", "Show, switch, or create a session", SlashCommand::Session, true),
    ("tools", "List available tools", SlashCommand::Tools, false),
    ("tool", "Inspect a tool schema", SlashCommand::Tool, true),
    ("agents", "List available agents", SlashCommand::Agents, false),
    ("agent", "Set the active @agent", SlashCommand::Agent, true),
    ("skills", "List available skills", SlashCommand::Skills, false),
    ("skill", "Set the active skill", SlashCommand::Skill, true),
    ("providers", "List providers with key source", SlashCommand::Providers, false),
    ("models", "List catalog models (optionally filtered by provider)", SlashCommand::Models, true),
    ("workflows", "List available Rhai workflow scripts", SlashCommand::Workflows, false),
    ("workflow", "Run a Rhai workflow script by name", SlashCommand::Workflow, true),
    ("history", "List original history positions for this session", SlashCommand::History, true),
    ("source", "Read an original: /source <sequence> [offset]", SlashCommand::Source, true),
    ("graph", "Plan, inspect, and control durable graph runs", SlashCommand::Graph, true),
    ("template", "List or run published graph workflow templates", SlashCommand::Template, true),
];

impl SlashRegistry {
    pub(crate) fn new() -> Self {
        Self { entries: Vec::new() }
    }

    pub(crate) fn register_defaults(mut self, skills: &[SkillEntry]) -> Self {
        for &(name, description, command, accepts_argument) in DEFAULT_COMMANDS {
            self.entries.push(SlashEntry {
                name: name.to_string(),
                description: description.to_string(),
                kind: SlashEntryKind::Command(command),
                accepts_argument,
                source: "Command",
            });
        }
        for skill in skills {
            self.entries.push(SlashEntry {
                name: skill.name.clone(),
                description: skill.preview.clone(),
                kind: SlashEntryKind::Skill { skill_name: skill.name.clone() },
                accepts_argument: true,
                source: "Skill",
            });
        }
        self.entries.sort_by(|left, right| left.name.cmp(&right.name));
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
