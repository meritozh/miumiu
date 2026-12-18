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
    /// List, show, write, rewrite and forget memories; the evidence commands
    /// (search..reset) stay until M3 removes the old store.
    Memory {
        #[command(subcommand)]
        subcommand: MemoryCommands,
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
    /// Purge a chat session: preview what goes, then confirm. Its history and
    /// every memory taken from it are erased; forks keep their copies.
    Purge {
        session: String,
        /// Confirm without the prompt (still refused if the session changed).
        #[arg(long)]
        yes: bool,
    },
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
    /// Recall native evidence and claims.
    Search {
        query: String,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Emit the complete structured recall batch instead of a bounded terminal excerpt.
        #[arg(long)]
        json: bool,
    },
    /// Preserve the user's exact assertion and an explicit personal claim.
    Remember {
        /// Stable ULID for safe retry after an unknown result.
        #[arg(long)]
        operation_id: String,
        #[arg(long, value_enum)]
        domain: MemoryClaimDomainArg,
        /// The user's original assertion, stored as immutable evidence.
        evidence: String,
        /// The claim proposition; defaults to the exact assertion.
        #[arg(long)]
        proposition: Option<String>,
    },
    /// Inspect one typed native record at its head or an exact revision.
    Inspect {
        /// Typed id: evidence, claim, entity, relation, proposal, review, or artifact family.
        record: String,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Supersede one active user claim with correction evidence.
    Correct {
        /// Stable ULID for safe retry after an unknown result.
        #[arg(long)]
        operation_id: String,
        /// `claim:<ulid>`.
        claim: String,
        #[arg(long)]
        expected_revision: u64,
        /// The user's original correction text.
        evidence: String,
        #[arg(long)]
        proposition: String,
    },
    /// CAS-retract one active typed record and invalidate dependants.
    Retract {
        /// Typed id: evidence, claim, entity, relation, proposal, review, or artifact family.
        record: String,
        #[arg(long)]
        expected_revision: u64,
    },
    /// Privacy purge with a durable preview/confirm token.
    Purge {
        #[command(subcommand)]
        subcommand: MemoryPurgeCommands,
    },
    /// Attach structured feedback to one pinned recall case.
    Feedback {
        /// Stable ULID for safe retry after an unknown result.
        #[arg(long)]
        operation_id: String,
        #[arg(long)]
        case_id: String,
        #[arg(long)]
        case_revision: u64,
        #[arg(long, value_enum)]
        kind: MemoryFeedbackKindArg,
        /// Typed candidate record. Omit only for `missing-expected-record`.
        #[arg(long, requires = "candidate_revision")]
        candidate: Option<String>,
        #[arg(long, requires = "candidate")]
        candidate_revision: Option<u64>,
    },
    /// Resolve one evidence citation back to its exact local runtime source.
    SourceExport {
        /// `evidence:<ulid>`.
        evidence: String,
        /// New file path; existing files are never overwritten.
        #[arg(long)]
        output: String,
    },
    /// Reset the closed context store, including original history, after exact confirmation.
    Reset,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MemoryClaimDomainArg {
    Profile,
    Preference,
    Note,
}

#[derive(Subcommand)]
pub enum MemoryPurgeCommands {
    /// Preview exact-record payload removal and dependent invalidation.
    Preview {
        /// Typed id: evidence, claim, entity, relation, proposal, review, or artifact family.
        record: String,
    },
    /// Commit a previously previewed exact-record purge.
    Confirm { preview_token: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MemoryFeedbackKindArg {
    Relevant,
    Irrelevant,
    Outdated,
    Unsafe,
    MissingExpectedRecord,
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

pub fn parse_args_help() -> Option<Cli> {
    use clap::CommandFactory;
    let result = Cli::try_parse();
    match result {
        Ok(cli) => Some(cli),
        Err(e) => {
            if matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                print!("{e}");
            } else if e.use_stderr() {
                let mut buf = Vec::new();
                let _ = Cli::command().write_long_help(&mut buf);
                let help = String::from_utf8(buf).unwrap_or_default();
                println!("{help}");
            }
            None
        }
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
    fn memory_commands_parse() {
        assert!(matches!(
            parse(&["miumiu", "memory", "search", "乌龙茶", "--limit", "3"]).command,
            Commands::Memory { subcommand: MemoryCommands::Search { query, limit: 3, json: false } } if query == "乌龙茶"
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "remember", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--domain", "preference", "I prefer tea", "--proposition", "The owner prefers tea"]).command,
            Commands::Memory { subcommand: MemoryCommands::Remember { domain: MemoryClaimDomainArg::Preference, evidence, proposition: Some(proposition), .. } } if evidence == "I prefer tea" && proposition == "The owner prefers tea"
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "correct", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--expected-revision", "2", "Correction text", "--proposition", "Replacement proposition"]).command,
            Commands::Memory { subcommand: MemoryCommands::Correct { expected_revision: 2, .. } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "purge", "preview", "evidence:01ARZ3NDEKTSV4RRFFQ69G5FAV"]).command,
            Commands::Memory { subcommand: MemoryCommands::Purge { subcommand: MemoryPurgeCommands::Preview { .. } } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "reset"]).command,
            Commands::Memory { subcommand: MemoryCommands::Reset }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "feedback", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-revision", "1", "--kind", "relevant", "--candidate", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--candidate-revision", "2"]).command,
            Commands::Memory { subcommand: MemoryCommands::Feedback { kind: MemoryFeedbackKindArg::Relevant, candidate_revision: Some(2), .. } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "source-export", "evidence:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--output", "canonical.txt"]).command,
            Commands::Memory { subcommand: MemoryCommands::SourceExport { output, .. } } if output == "canonical.txt"
        ));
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
            &["miumiu", "memory", "remember", "--domain", "preference", "I prefer tea"],
            &["miumiu", "memory", "correct", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--expected-revision", "2", "Correction text", "--proposition", "Replacement proposition"],
            &["miumiu", "memory", "feedback", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-revision", "1", "--kind", "relevant", "--candidate", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV"],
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
