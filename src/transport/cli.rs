mod chat;
pub use chat::run_chat;

use clap::{Parser, Subcommand, ValueEnum};
use uuid::Uuid;

#[derive(Parser)]
#[command(name = "miumiu", version = "0.1.0")]
#[command(about = "MiuMiu — fully local personal AI agent")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Inspect configured agent profiles and available drivers.
    Harness {
        #[arg(long)]
        data_root: Option<std::path::PathBuf>,
        #[command(subcommand)]
        subcommand: HarnessCommands,
    },
    /// Start an interactive plain-text chat session, or send a targeted turn.
    Chat {
        /// Continue this session. Omit to open a new one. Busy sessions reject the input.
        #[arg(long)]
        session: Option<Uuid>,
        /// Send a single message non-interactively and exit.
        #[arg(long)]
        message: Option<String>,
    },
    /// Open the native NSH desktop app.
    Desktop,
    Config,
    /// Retire all sessions, memories, projects and layout. Stop the daemon first.
    Reset,
    Service {
        #[command(subcommand)]
        subcommand: ServiceCommands,
    },
    /// List, show, write, rewrite and forget memories.
    Memory {
        #[command(subcommand)]
        subcommand: MemoryCommands,
    },
    /// List open gates, answer a question or approval, or resolve an uncertain effect.
    Inbox {
        #[command(subcommand)]
        subcommand: Option<InboxCommands>,
    },
    /// Manage chat sessions.
    Session {
        #[command(subcommand)]
        subcommand: SessionCommands,
    },
    Mcp {
        #[command(subcommand)]
        subcommand: McpCommands,
    },
    Skills {
        #[command(subcommand)]
        subcommand: SkillsCommands,
    },
    /// Manage the model catalog (capabilities, context length, modalities, cost).
    Catalog {
        #[command(subcommand)]
        subcommand: CatalogCommands,
    },
}

#[derive(Subcommand)]
pub enum HarnessCommands {
    Profiles,
    Candidates,
}

#[derive(Subcommand)]
pub enum InboxCommands {
    /// Show open gates as JSON, including their IDs and current revisions.
    List,
    /// Answer at the displayed revision. Use --text for a question.
    Answer {
        gate: Uuid,
        #[arg(long)]
        revision: u64,
        #[arg(value_enum, required_unless_present = "text")]
        decision: Option<DecisionArg>,
        #[arg(long, conflicts_with = "decision")]
        text: Option<String>,
    },
    /// Record the outcome of an uncertain effect with supporting evidence.
    Resolve {
        gate: Uuid,
        #[arg(value_enum)]
        resolution: ResolutionArg,
        #[arg(long)]
        evidence: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum DecisionArg {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ResolutionArg {
    Applied,
    Absent,
    AbandonedWithRisk,
}

#[derive(Subcommand)]
pub enum SessionCommands {
    /// Show all sessions as JSON.
    List,
    /// Show the session and a page of entries, optionally before a sequence number.
    Show {
        session: Uuid,
        #[arg(long)]
        before: Option<u64>,
    },
    /// Fork through a closed turn boundary, retaining the original bindings.
    Fork {
        session: Uuid,
        #[arg(long)]
        at: u64,
    },
    /// Change mode within the ceiling frozen when this session was opened.
    Mode {
        session: Uuid,
        /// How far a turn acts before it asks. Default restores the session's initial runtime mode.
        /// An external agent may act without asking in any mode.
        #[arg(value_enum)]
        mode: SessionModeArg,
        /// Only read and plan. MiuMiu refuses every change it is asked
        /// about. An external agent may still edit files or run commands
        /// without asking, even with --plan.
        #[arg(long)]
        plan: bool,
    },
    /// Purge a chat session: preview what goes, then confirm. Its history and
    /// every memory taken from it are erased; forks keep their copies.
    Purge {
        session: Uuid,
        /// Confirm without the prompt (still refused if the session changed).
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SessionModeArg {
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
    Default,
}

impl SessionModeArg {
    /// The runtime mode the session asks for; none for `default`.
    pub fn runtime_mode(self) -> Option<miumiu_core::permission::RuntimeMode> {
        use miumiu_core::permission::RuntimeMode;
        match self {
            Self::ApprovalRequired => Some(RuntimeMode::ApprovalRequired),
            Self::AutoAcceptEdits => Some(RuntimeMode::AutoAcceptEdits),
            Self::Auto => Some(RuntimeMode::Auto),
            Self::FullAccess => Some(RuntimeMode::FullAccess),
            Self::Default => None,
        }
    }
}

#[derive(Subcommand)]
pub enum ServiceCommands {
    Status,
    Start {
        #[arg(long)]
        foreground: bool,
    },
    Stop,
}

#[derive(Subcommand)]
pub enum MemoryCommands {
    /// List active memories: personal first, newest revision first.
    List {
        #[arg(long, value_enum)]
        class: Option<MemoryClassArg>,
        /// Emit the memories as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List pending observed and inferred memories, newest first.
    Review {
        #[arg(long, value_enum)]
        class: Option<MemoryClassArg>,
        #[arg(long)]
        json: bool,
    },
    /// Confirm the proposal you reviewed, optionally editing its text.
    Confirm {
        id: Uuid,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long)]
        text: Option<String>,
    },
    /// Show one memory and what became of the conversations it came from.
    Show {
        id: Uuid,
        #[arg(long)]
        json: bool,
    },
    /// Write a memory yourself.
    Add {
        #[arg(long, value_enum)]
        class: MemoryClassArg,
        /// Scope this memory to a project ID. Required for the project class.
        #[arg(long, required_if_eq("class", "project"))]
        project: Option<String>,
        text: String,
    },
    /// Rewrite a memory: the new revision is yours and has no sources.
    Edit {
        id: Uuid,
        text: String,
        /// Refuse unless this is still the memory's latest revision.
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// Forget a memory: it is no longer listed or recalled.
    Forget {
        id: Uuid,
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// Clear unconfirmed suggestions. They may be proposed again.
    Clear {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MemoryClassArg {
    /// About you. Eligible for trusted new builtin sessions.
    Personal,
    /// Corrections and preferred practices.
    Feedback,
    /// Conventions specific to a project.
    Project,
    /// About the world.
    Knowledge,
}

impl From<MemoryClassArg> for miumiu_client::MemoryClass {
    fn from(class: MemoryClassArg) -> Self {
        match class {
            MemoryClassArg::Personal => Self::Personal,
            MemoryClassArg::Feedback => Self::Feedback,
            MemoryClassArg::Project => Self::Project,
            MemoryClassArg::Knowledge => Self::Knowledge,
        }
    }
}

#[derive(Subcommand)]
pub enum McpCommands {
    Status,
}

#[derive(Subcommand)]
pub enum SkillsCommands {
    List,
}

#[derive(Subcommand)]
pub enum CatalogCommands {
    /// Print the effective catalog (counts per provider and full entries).
    Show {
        /// Limit output to a single provider.
        #[arg(long)]
        provider: Option<String>,
    },
    /// Fetch models.dev, transform, and atomically write the user catalog
    /// file at `~/.miumiu/catalog/catalog.json`.
    Refresh,
    /// Restore the bundled default catalog, overwriting the user file.
    Reset,
    /// Show models that would be added/updated/removed if you ran `refresh`,
    /// without writing anything.
    Diff,
}

/// Parses the command line. A bare `miumiu` prints the full help and returns `None`;
/// `--help` and `--version` print and exit 0; anything clap rejects (an unknown or
/// retired subcommand, a bad flag) prints clap's error to stderr and exits 2.
pub fn parse_args_help() -> Option<Cli> {
    use clap::error::ErrorKind;
    use clap::CommandFactory;
    match Cli::try_parse() {
        Ok(cli) => Some(cli),
        Err(e)
            if std::env::args_os().len() <= 1
                && matches!(
                    e.kind(),
                    ErrorKind::MissingSubcommand
                        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                ) =>
        {
            let mut buf = Vec::new();
            let _ = Cli::command().write_long_help(&mut buf);
            println!("{}", String::from_utf8(buf).unwrap_or_default());
            None
        }
        Err(e) => e.exit(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};

    const ID: &str = "01940101-0000-7000-8000-000000000001";

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).unwrap()
    }

    #[test]
    fn command_definition_and_operator_commands_parse() {
        Cli::command().debug_assert();
        assert!(matches!(
            parse(&["miumiu", "chat"]).command,
            Commands::Chat {
                session: None,
                message: None,
            }
        ));
        assert!(matches!(
            parse(&[
                "miumiu",
                "chat",
                "--session",
                ID,
                "--message",
                "Continue this session"
            ])
            .command,
            Commands::Chat {
                session: Some(s),
                message: Some(m),
            } if s.to_string() == ID
                && m == "Continue this session"
        ));
        assert!(Cli::try_parse_from(["miumiu", "chat", "--topic", "x"]).is_err());
        assert!(Cli::try_parse_from(["miumiu", "chat", "--reply-to", "item"]).is_err());
        assert!(Cli::try_parse_from(["miumiu", "context", "topics", "sess-1"]).is_err());
        assert!(matches!(
            parse(&["miumiu", "desktop"]).command,
            Commands::Desktop
        ));
        for cmd in ["approvals", "approve", "context", "log"] {
            assert!(Cli::command().find_subcommand(cmd).is_none());
        }
        let cli = Cli::command();
        let harness = cli.find_subcommand("harness").unwrap();
        assert_eq!(
            harness
                .get_subcommands()
                .map(|c| c.get_name())
                .collect::<Vec<_>>(),
            ["profiles", "candidates"]
        );
        parse(&["miumiu", "session", "list"]);
        parse(&["miumiu", "session", "show", ID, "--before", "10"]);
        parse(&["miumiu", "session", "fork", ID, "--at", "4"]);
    }

    #[test]
    fn gate_commands_require_an_explicit_revision_or_evidence() {
        parse(&["miumiu", "inbox"]);
        parse(&["miumiu", "inbox", "list"]);
        for choice in ["accept", "accept-for-session", "decline", "cancel"] {
            parse(&["miumiu", "inbox", "answer", ID, choice, "--revision", "3"]);
        }
        parse(&[
            "miumiu",
            "inbox",
            "answer",
            ID,
            "--text",
            "yes",
            "--revision",
            "2",
        ]);
        parse(&[
            "miumiu",
            "inbox",
            "resolve",
            ID,
            "absent",
            "--evidence",
            "file missing",
        ]);
        for args in [
            &["answer", ID, "accept"][..],
            &["answer", ID, "--revision", "3"],
            &["answer", ID, "--revision", "3", "accept", "--text", "yes"],
            &["resolve", ID, "applied"],
        ] {
            assert!(Cli::try_parse_from(["miumiu", "inbox"].iter().chain(args)).is_err());
        }
    }

    #[test]
    fn session_purge_parses() {
        assert!(matches!(
            parse(&["miumiu", "session", "purge", ID]).command,
            Commands::Session { subcommand: SessionCommands::Purge { session, yes: false } } if session.to_string() == ID
        ));
        assert!(Cli::try_parse_from(["miumiu", "session", "purge"]).is_err());
    }

    #[test]
    fn session_mode_parses_each_runtime_mode_and_plan() {
        use miumiu_core::permission::RuntimeMode;
        let mode = |args: &[&str]| match parse(args).command {
            Commands::Session {
                subcommand:
                    SessionCommands::Mode {
                        session,
                        mode,
                        plan,
                    },
            } => (session, mode.runtime_mode(), plan),
            _ => panic!("{args:?}"),
        };
        assert_eq!(
            mode(&[
                "miumiu",
                "session",
                "mode",
                ID,
                "auto-accept-edits",
                "--plan"
            ]),
            (
                ID.parse().unwrap(),
                Some(RuntimeMode::AutoAcceptEdits),
                true
            )
        );
        for (name, runtime) in [
            ("approval-required", Some(RuntimeMode::ApprovalRequired)),
            ("auto", Some(RuntimeMode::Auto)),
            ("full-access", Some(RuntimeMode::FullAccess)),
            ("default", None),
        ] {
            assert_eq!(
                mode(&["miumiu", "session", "mode", ID, name]),
                (ID.parse().unwrap(), runtime, false),
                "{name}"
            );
        }
        for invalid in [
            &["miumiu", "session", "mode", ID, "plan"][..],
            &["miumiu", "session", "mode", ID],
            &["miumiu", "session", "mode", ID, "full_access"],
        ] {
            assert!(
                Cli::try_parse_from(invalid.iter().copied()).is_err(),
                "{invalid:?}"
            );
        }
    }

    /// The CLI's mode picker says what the desktop's does: MiuMiu's rule
    /// binds only what an external agent asks, in the mode and with --plan.
    #[test]
    fn session_mode_help_says_an_external_agent_may_act_without_asking() {
        let cli = Cli::command();
        let mode = cli
            .find_subcommand("session")
            .and_then(|s| s.find_subcommand("mode"))
            .unwrap();
        for id in ["mode", "plan"] {
            let help = mode
                .get_arguments()
                .find(|a| a.get_id() == id)
                .and_then(|a| a.get_help())
                .unwrap()
                .to_string();
            assert!(
                help.contains("An external agent") && help.contains("without asking"),
                "{id}: {help}"
            );
        }
    }

    #[test]
    fn memory_owner_commands_parse() {
        let id = "00000000-0000-4000-8000-000000000001";
        assert!(Cli::try_parse_from(["miumiu", "memory", "confirm", id]).is_err());
        assert!(
            Cli::try_parse_from(["miumiu", "memory", "add", "--class", "project", "tabs"]).is_err()
        );
        assert!(matches!(
            parse(&["miumiu", "memory", "confirm", id, "--expected-revision", "7", "--text", "tabs"]).command,
            Commands::Memory { subcommand: MemoryCommands::Confirm { expected_revision: 7, text: Some(text), .. } } if text == "tabs"
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "add", "--class", "project", "--project", "notes", "tabs"]).command,
            Commands::Memory { subcommand: MemoryCommands::Add { class: MemoryClassArg::Project, project: Some(id), .. } } if id == "notes"
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "review", "--class", "feedback", "--json"]).command,
            Commands::Memory {
                subcommand: MemoryCommands::Review {
                    class: Some(MemoryClassArg::Feedback),
                    json: true
                }
            }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "add", "--class", "personal", "I am vegetarian"]).command,
            Commands::Memory { subcommand: MemoryCommands::Add { class: MemoryClassArg::Personal, project: None, text } } if text == "I am vegetarian"
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "list", "--class", "knowledge", "--json"]).command,
            Commands::Memory {
                subcommand: MemoryCommands::List {
                    class: Some(MemoryClassArg::Knowledge),
                    json: true
                }
            }
        ));
        assert!(matches!(
            parse(&[
                "miumiu",
                "memory",
                "edit",
                ID,
                "new text",
                "--expected-revision",
                "2"
            ])
            .command,
            Commands::Memory {
                subcommand: MemoryCommands::Edit {
                    expected_revision: Some(2),
                    ..
                }
            }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "forget", ID]).command,
            Commands::Memory {
                subcommand: MemoryCommands::Forget {
                    expected_revision: None,
                    ..
                }
            }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "show", ID]).command,
            Commands::Memory {
                subcommand: MemoryCommands::Show { json: false, .. }
            }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "clear", "--yes"]).command,
            Commands::Memory {
                subcommand: MemoryCommands::Clear { yes: true }
            }
        ));
    }

    #[test]
    fn rejects_invalid_and_retired_commands() {
        for invalid in [
            &["miumiu", "memory", "maintain"][..],
            &["miumiu", "memory", "add", "no class"],
            &["miumiu", "memory", "list", "--class", "evidence"],
            &["miumiu", "memory", "artifacts", "search", "oolong", "--collection", "artifact-collection:01ARZ3NDEKTSV4RRFFQ69G5FAV"],
            &["miumiu", "memory", "artifacts", "snapshot-export", "artifact-snapshot:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--output", "book.txt"],
            &["miumiu", "memory", "proposals", "list", "--queue", "awaiting-adjudication"],
            &["miumiu", "memory", "jobs", "retry", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "run-1", "--expected-revision", "4"],
            &["miumiu", "memory", "search", "乌龙茶"],
            &["miumiu", "memory", "remember", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--domain", "preference", "I prefer tea"],
            &["miumiu", "memory", "inspect", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV"],
            &["miumiu", "memory", "correct", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--expected-revision", "2", "Correction text", "--proposition", "Replacement proposition"],
            &["miumiu", "memory", "retract", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--expected-revision", "1"],
            &["miumiu", "memory", "purge", "preview", "evidence:01ARZ3NDEKTSV4RRFFQ69G5FAV"],
            &["miumiu", "memory", "feedback", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-revision", "1", "--kind", "relevant"],
            &["miumiu", "memory", "source-export", "evidence:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--output", "canonical.txt"],
            &["miumiu", "memory", "reset"],
            &["miumiu", "evolution", "history"],
            &["miumiu", "evolution", "dream"],
            &["miumiu", "setup"],
            &["miumiu", "chat", "--plain"],
            &["miumiu", "plugins", "list"],
            &["miumiu", "work", "list"],
            &["miumiu", "workflow", "graph", "list"],
            &["miumiu", "workflow", "template", "run", "research", "--latest"],
            &["miumiu", "workflow", "plan-run", "--goal", "research"],
            &["miumiu", "context", "source", "session", "-1"],
        ] {
            assert!(Cli::try_parse_from(invalid.iter().copied()).is_err(), "{invalid:?}");
        }
    }
}
