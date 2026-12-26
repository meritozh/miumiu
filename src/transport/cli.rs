use clap::{ArgAction, Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "miumiu", version = "0.1.0")]
#[command(about = "MiuMiu — fully local personal AI agent")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Select execution harnesses and follow or control durable attempts.
    Harness {
        #[arg(long)]
        data_root: Option<std::path::PathBuf>,
        #[command(subcommand)]
        subcommand: super::harness::HarnessCommands,
    },
    /// Create, observe and control persistent research work.
    Work {
        /// Select an isolated daemon data root; defaults to ~/.miumiu.
        #[arg(long)]
        data_root: Option<std::path::PathBuf>,
        #[command(subcommand)]
        subcommand: super::work::WorkCommands,
    },
    /// Start an interactive plain-text chat session, or send a targeted turn.
    Chat {
        /// Target session ID (defaults to the daemon's default session).
        #[arg(long)]
        session: Option<String>,
        /// Explicit Topic ID (UUID) to pin this chat or message to.
        #[arg(long)]
        topic: Option<String>,
        /// Explicit message item ID to reply to within the session.
        #[arg(long)]
        reply_to: Option<String>,
        /// Send a single message non-interactively and exit.
        #[arg(long)]
        message: Option<String>,
    },
    /// Open the native NSH desktop app.
    Desktop,
    Config,
    /// Set all conversation, run and context state aside so the next start begins
    /// empty, e.g. after an upgrade changed a store format. Requires a stopped daemon.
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
    /// List what waits for your answer: approvals of running turns and Work
    /// rounds, and graph runs stopped at an approval step.
    Approvals {
        /// Emit the approvals as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Answer a waiting approval by the id `miumiu approvals` shows. Accepts
    /// by default.
    Approve {
        id: String,
        /// Accept, and accept the same request for the rest of the session.
        #[arg(long, conflicts_with_all = ["decline", "cancel"])]
        for_session: bool,
        /// Decline: the effect does not run and the turn goes on, unless an
        /// external agent ends it there (agy does).
        #[arg(long, conflicts_with = "cancel")]
        decline: bool,
        /// Decline and stop the turn that asked.
        #[arg(long)]
        cancel: bool,
    },
    /// Manage chat sessions.
    Session {
        #[command(subcommand)]
        subcommand: SessionCommands,
    },
    /// Read full, source-addressed session history.
    Context {
        #[command(subcommand)]
        subcommand: ContextCommands,
    },
    Workflow {
        #[command(subcommand)]
        subcommand: WorkflowCommands,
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
    /// View audit logs (recent chat turns).
    Log {
        #[command(subcommand)]
        subcommand: LogCommands,
    },
}

#[derive(Subcommand)]
pub enum SessionCommands {
    /// Set the modes the session's turns run at when they name none; the
    /// profile it prefers stays.
    Mode {
        session: String,
        /// How far a turn acts before it asks; `default` leaves it to each
        /// harness (the builtin runs full access, an external agent
        /// auto-accept-edits). An external agent decides which of its
        /// actions to ask about and may edit files or run commands without
        /// asking, in any mode; MiuMiu answers only what it asks, by this
        /// mode.
        #[arg(value_enum)]
        mode: SessionModeArg,
        /// Only read and plan: MiuMiu refuses every change it is asked
        /// about. An external agent may still edit files or run commands
        /// without asking, even with --plan.
        #[arg(long)]
        plan: bool,
    },
    /// Purge a chat session: preview what goes, then confirm. Its history and
    /// every memory taken from it are erased; forks keep their copies.
    Purge {
        session: String,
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
    pub fn runtime_mode(self) -> Option<miumiu_contracts::permission::RuntimeMode> {
        use miumiu_contracts::permission::RuntimeMode;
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
pub enum ContextCommands {
    /// List original history headers; use source to read an entry.
    History {
        session: String,
        #[arg(long, default_value = "0")]
        after: u64,
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Read original bytes by sequence and offset; JSON bytes are lossless across UTF-8 boundaries.
    Source {
        session: String,
        sequence: u64,
        #[arg(long, default_value = "0")]
        offset: u64,
        #[arg(long, default_value = "8192")]
        limit: usize,
    },
    /// List active, suspended, and resolved topics for a session.
    Topics {
        session: String,
        /// Emit the raw JSON response instead of a formatted summary.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum LogCommands {
    /// Show recent chat turns.
    Turns {
        /// Maximum number of turns to show.
        #[arg(long, default_value = "20")]
        limit: usize,
    },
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
    /// Show one memory and what became of the conversations it came from.
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Write a memory yourself.
    Add {
        #[arg(long, value_enum)]
        class: MemoryClassArg,
        text: String,
    },
    /// Rewrite a memory: the new revision is yours and has no sources.
    Edit {
        id: String,
        text: String,
        /// Refuse unless this is still the memory's latest revision.
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// Forget a memory: it is no longer listed or recalled.
    Forget {
        id: String,
        #[arg(long)]
        expected_revision: Option<u64>,
    },
    /// Forget every distilled memory; the ones you wrote or rewrote stay.
    Clear {
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MemoryClassArg {
    /// About you: put ahead of every chat.
    Personal,
    /// About the world: recalled when it matches the conversation.
    Knowledge,
}

impl From<MemoryClassArg> for miumiu_contracts::memory::MemoryClass {
    fn from(class: MemoryClassArg) -> Self {
        match class {
            MemoryClassArg::Personal => Self::Personal,
            MemoryClassArg::Knowledge => Self::Knowledge,
        }
    }
}

#[derive(Subcommand)]
pub enum WorkflowCommands {
    /// Inspect and operate durable graph runs.
    Graph {
        #[command(subcommand)]
        subcommand: GraphCommands,
    },
}

#[derive(Subcommand)]
pub enum GraphCommands {
    /// List recent graph runs.
    List {
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Print a graph run with its plans, node executions, effects, and events.
    Inspect {
        run_id: String,
        #[arg(long, default_value = "200")]
        event_limit: usize,
    },
    /// Cancel an active graph run.
    Cancel { run_id: String },
    /// Manually suspend an idle active graph run.
    Suspend {
        run_id: String,
        /// JSON value recorded as the suspension reason payload.
        #[arg(long, default_value = "{}")]
        reason: String,
    },
    /// Resume a manually or administratively suspended graph run.
    Resume { run_id: String },
    /// Resolve an approval node. Approval is the default; pass --reject to reject.
    Approve {
        run_id: String,
        #[arg(long, action = ArgAction::SetTrue)]
        reject: bool,
        /// JSON value stored with the approval decision.
        #[arg(long, default_value = "{}")]
        payload: String,
    },
    /// Resolve an external effect whose commit outcome is unknown.
    Effect {
        run_id: String,
        #[command(subcommand)]
        resolution: EffectCommands,
    },
}

#[derive(Subcommand)]
pub enum EffectCommands {
    /// Confirm that the effect committed and provide its durable output.
    Committed {
        #[arg(long)]
        output: String,
        #[arg(long)]
        external_receipt_id: Option<String>,
    },
    /// Confirm that the effect did not commit.
    NotCommitted {
        /// Requeue the node after recording that the prior effect did not commit.
        #[arg(long, action = ArgAction::SetTrue)]
        retry: bool,
    },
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
    use clap::CommandFactory;
    use clap::error::ErrorKind;
    match Cli::try_parse() {
        Ok(cli) => Some(cli),
        Err(e) if std::env::args_os().len() <= 1
            && matches!(e.kind(), ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand) =>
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
                topic: None,
                reply_to: None,
                message: None,
            }
        ));
        assert!(matches!(
            parse(&[
                "miumiu",
                "chat",
                "--session",
                "sess-1",
                "--topic",
                "11111111-1111-4111-8111-111111111111",
                "--reply-to",
                "item-42",
                "--message",
                "Continue this topic"
            ])
            .command,
            Commands::Chat {
                session: Some(s),
                topic: Some(t),
                reply_to: Some(r),
                message: Some(m),
            } if s == "sess-1"
                && t == "11111111-1111-4111-8111-111111111111"
                && r == "item-42"
                && m == "Continue this topic"
        ));
        assert!(matches!(
            parse(&["miumiu", "context", "topics", "sess-1", "--json"]).command,
            Commands::Context {
                subcommand: ContextCommands::Topics { session, json: true }
            } if session == "sess-1"
        ));
        assert!(matches!(parse(&["miumiu", "desktop"]).command, Commands::Desktop));
        assert!(matches!(
            parse(&["miumiu", "workflow", "graph", "inspect", "run-1", "--event-limit", "25"]).command,
            Commands::Workflow { subcommand: WorkflowCommands::Graph { subcommand: GraphCommands::Inspect { run_id, event_limit: 25 } } } if run_id == "run-1"
        ));
        assert!(matches!(
            parse(&["miumiu", "workflow", "graph", "effect", "run-1", "not-committed", "--retry"]).command,
            Commands::Workflow { subcommand: WorkflowCommands::Graph { subcommand: GraphCommands::Effect { resolution: EffectCommands::NotCommitted { retry: true }, .. } } }
        ));
        assert!(matches!(
            parse(&["miumiu", "context", "source", "research-session", "7", "--offset", "8191", "--limit", "8192"]).command,
            Commands::Context { subcommand: ContextCommands::Source { session, sequence: 7, offset: 8191, limit: 8192 } } if session == "research-session"
        ));
    }

    #[test]
    fn approval_commands_parse_one_answer() {
        assert!(matches!(parse(&["miumiu", "approvals"]).command, Commands::Approvals { json: false }));
        assert!(matches!(parse(&["miumiu", "approvals", "--json"]).command, Commands::Approvals { json: true }));
        assert!(matches!(
            parse(&["miumiu", "approve", "1a2b3c4d5e6f"]).command,
            Commands::Approve { id, for_session: false, decline: false, cancel: false } if id == "1a2b3c4d5e6f"
        ));
        for (flag, expected) in [("--for-session", (true, false, false)), ("--decline", (false, true, false)), ("--cancel", (false, false, true))] {
            let Commands::Approve { for_session, decline, cancel, .. } = parse(&["miumiu", "approve", "a", flag]).command else {
                panic!("{flag}");
            };
            assert_eq!((for_session, decline, cancel), expected, "{flag}");
        }
        for both in [["--for-session", "--decline"], ["--decline", "--cancel"], ["--for-session", "--cancel"]] {
            assert!(Cli::try_parse_from(["miumiu", "approve", "a", both[0], both[1]]).is_err(), "{both:?}");
        }
        assert!(Cli::try_parse_from(["miumiu", "approve"]).is_err());
    }

    /// The owner's exits from a reply that waits to be saved take the
    /// attempt's key; a queued message is withdrawn by the id it was sent
    /// with, which `submit` now takes as `--message-id`, and `receipt` too.
    #[test]
    fn held_reply_and_queued_message_commands_parse() {
        use super::super::harness::{AttemptArgs, HarnessCommands};
        let harness = |args: &[&str]| match parse(args).command {
            Commands::Harness { subcommand, .. } => subcommand,
            _ => panic!("{args:?}"),
        };
        let key = |args: &AttemptArgs| (args.run.clone(), args.attempt.clone(), args.fence);
        let HarnessCommands::RetryProjection(args) = harness(&["miumiu", "harness", "retry-projection", "run-1", "a-1", "--fence", "2"]) else {
            panic!("retry-projection");
        };
        assert_eq!(key(&args), ("run-1".into(), "a-1".into(), 2));
        let HarnessCommands::AbandonProjection(args) = harness(&["miumiu", "harness", "abandon-projection", "run-1", "a-1", "--fence", "2"]) else {
            panic!("abandon-projection");
        };
        assert_eq!(key(&args), ("run-1".into(), "a-1".into(), 2));
        assert!(matches!(
            harness(&["miumiu", "harness", "withdraw", "chat-1", "msg-1"]),
            HarnessCommands::Withdraw { session, message_id } if session == "chat-1" && message_id == "msg-1"
        ));
        assert!(matches!(
            harness(&["miumiu", "harness", "submit", "chat-1", "hello", "--message-id", "msg-1"]),
            HarnessCommands::Submit { message_id: Some(id), .. } if id == "msg-1"
        ));
        assert!(matches!(
            harness(&["miumiu", "harness", "receipt", "chat-1", "msg-1"]),
            HarnessCommands::Receipt { message_id, .. } if message_id == "msg-1"
        ));
        for invalid in [
            &["miumiu", "harness", "abandon-projection", "run-1", "a-1"][..],
            &["miumiu", "harness", "retry-projection", "run-1"],
            &["miumiu", "harness", "withdraw", "chat-1"],
            &["miumiu", "harness", "submit", "chat-1", "hello", "--request-id", "msg-1"],
        ] {
            assert!(Cli::try_parse_from(invalid.iter().copied()).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn session_purge_parses() {
        assert!(matches!(
            parse(&["miumiu", "session", "purge", "chat-1"]).command,
            Commands::Session { subcommand: SessionCommands::Purge { session, yes: false } } if session == "chat-1"
        ));
        assert!(Cli::try_parse_from(["miumiu", "session", "purge"]).is_err());
    }

    #[test]
    fn session_mode_parses_each_runtime_mode_and_plan() {
        use miumiu_contracts::permission::RuntimeMode;
        let mode = |args: &[&str]| match parse(args).command {
            Commands::Session { subcommand: SessionCommands::Mode { session, mode, plan } } => (session, mode.runtime_mode(), plan),
            _ => panic!("{args:?}"),
        };
        assert_eq!(mode(&["miumiu", "session", "mode", "s1", "auto-accept-edits", "--plan"]), ("s1".into(), Some(RuntimeMode::AutoAcceptEdits), true));
        for (name, runtime) in [
            ("approval-required", Some(RuntimeMode::ApprovalRequired)),
            ("auto", Some(RuntimeMode::Auto)),
            ("full-access", Some(RuntimeMode::FullAccess)),
            ("default", None),
        ] {
            assert_eq!(mode(&["miumiu", "session", "mode", "s1", name]), ("s1".into(), runtime, false), "{name}");
        }
        for invalid in [&["miumiu", "session", "mode", "s1", "plan"][..], &["miumiu", "session", "mode", "s1"], &["miumiu", "session", "mode", "s1", "full_access"]] {
            assert!(Cli::try_parse_from(invalid.iter().copied()).is_err(), "{invalid:?}");
        }
    }

    /// The CLI's mode picker says what the desktop's does: MiuMiu's rule
    /// binds only what an external agent asks, in the mode and with --plan.
    #[test]
    fn session_mode_help_says_an_external_agent_may_act_without_asking() {
        let cli = Cli::command();
        let mode = cli.find_subcommand("session").and_then(|s| s.find_subcommand("mode")).unwrap();
        for id in ["mode", "plan"] {
            let help = mode.get_arguments().find(|a| a.get_id() == id).and_then(|a| a.get_help()).unwrap().to_string();
            assert!(help.contains("An external agent") && help.contains("without asking"), "{id}: {help}");
        }
    }

    #[test]
    fn memory_owner_commands_parse() {
        assert!(matches!(
            parse(&["miumiu", "memory", "add", "--class", "personal", "I am vegetarian"]).command,
            Commands::Memory { subcommand: MemoryCommands::Add { class: MemoryClassArg::Personal, text } } if text == "I am vegetarian"
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "list", "--class", "knowledge", "--json"]).command,
            Commands::Memory { subcommand: MemoryCommands::List { class: Some(MemoryClassArg::Knowledge), json: true } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "edit", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "new text", "--expected-revision", "2"]).command,
            Commands::Memory { subcommand: MemoryCommands::Edit { expected_revision: Some(2), .. } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "forget", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]).command,
            Commands::Memory { subcommand: MemoryCommands::Forget { expected_revision: None, .. } }
        ));
        assert!(matches!(parse(&["miumiu", "memory", "show", "01ARZ3NDEKTSV4RRFFQ69G5FAV"]).command, Commands::Memory { subcommand: MemoryCommands::Show { json: false, .. } }));
        assert!(matches!(parse(&["miumiu", "memory", "clear", "--yes"]).command, Commands::Memory { subcommand: MemoryCommands::Clear { yes: true } }));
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
            &["miumiu", "workflow", "template", "run", "research", "--latest"],
            &["miumiu", "workflow", "plan-run", "--goal", "research"],
            &["miumiu", "context", "source", "session", "-1"],
        ] {
            assert!(Cli::try_parse_from(invalid.iter().copied()).is_err(), "{invalid:?}");
        }
    }
}
