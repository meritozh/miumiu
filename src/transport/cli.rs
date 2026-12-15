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
    Service {
        #[command(subcommand)]
        subcommand: ServiceCommands,
    },
    /// Search and manage semantic memory.
    Memory {
        #[command(subcommand)]
        subcommand: MemoryCommands,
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
    /// Inspect Agent Plugins loaded from configured directory paths.
    Plugins {
        #[command(subcommand)]
        subcommand: PluginsCommands,
    },
    /// Manage the model catalog (capabilities, context length, modalities, cost).
    Catalog {
        #[command(subcommand)]
        subcommand: CatalogCommands,
    },
    /// View audit logs (chat turns, tool calls).
    Log {
        #[command(subcommand)]
        subcommand: LogCommands,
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
    /// Show recent tool calls.
    Tools {
        /// Maximum number of tool calls to show.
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
    /// Inspect and explicitly adjudicate Dream/Lawyer proposals.
    Proposals {
        #[command(subcommand)]
        subcommand: MemoryProposalCommands,
    },
    /// Inspect and recover crash-safe memory processing jobs.
    Jobs {
        #[command(subcommand)]
        subcommand: MemoryJobCommands,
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
    /// Import immutable artifact snapshots and exact cited passages.
    Artifacts {
        #[command(subcommand)]
        subcommand: MemoryArtifactCommands,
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

#[derive(clap::Args)]
pub struct ProposalAdjudicationArgs {
    #[arg(long)]
    pub operation_id: String,
    pub proposal: String,
    #[arg(long)]
    pub proposal_revision: u64,
    pub review: String,
    #[arg(long)]
    pub review_revision: u64,
}

#[derive(clap::Args)]
pub struct DeadLetterJobArgs {
    #[arg(long)]
    pub operation_id: String,
    pub run_id: String,
    #[arg(long)]
    pub expected_revision: u64,
}

#[derive(Subcommand)]
pub enum MemoryProposalCommands {
    /// List proposal headers and their latest structured review.
    List {
        #[arg(long, value_enum, default_value = "awaiting-adjudication")]
        queue: MemoryProposalQueueArg,
        #[arg(long, default_value = "25")]
        limit: usize,
    },
    /// Explicitly accept a reviewed proposal using exact revision pins.
    Accept(ProposalAdjudicationArgs),
    /// Explicitly reject a reviewed proposal using exact revision pins.
    Reject(ProposalAdjudicationArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum MemoryProposalQueueArg {
    All,
    PendingReview,
    AwaitingAdjudication,
}

#[derive(Subcommand)]
pub enum MemoryJobCommands {
    /// List every unresolved outbox job.
    List {
        #[arg(long, default_value = "25")]
        limit: usize,
    },
    /// List jobs parked after bounded failures.
    Dead {
        #[arg(long, default_value = "25")]
        limit: usize,
    },
    /// Retry one exact dead-letter revision.
    Retry(DeadLetterJobArgs),
    /// Permanently discard one exact dead-letter revision.
    Discard(DeadLetterJobArgs),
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
pub enum MemoryArtifactCommands {
    /// Recall passages from one explicit artifact collection.
    Search {
        query: String,
        #[arg(long)]
        collection: String,
        #[arg(long, default_value = "10")]
        limit: usize,
        /// Emit the complete structured recall batch, including artifact provenance.
        #[arg(long)]
        json: bool,
    },
    /// Create a provenance collection.
    CollectionCreate {
        #[arg(long)]
        operation_id: String,
        #[arg(long)]
        label: String,
    },
    /// Import exact local file bytes as an immutable snapshot.
    SnapshotImport {
        #[arg(long)]
        operation_id: String,
        #[arg(long)]
        collection: String,
        #[arg(long)]
        expected_collection_revision: u64,
        #[arg(long)]
        media_type: String,
        #[arg(long)]
        file: String,
    },
    /// Import a JSON array of typed passage objects.
    #[command(
        after_long_help = "JSON example:\n  [{\"locator\":{\"ordinal\":0,\"byte_range\":{\"start\":0,\"end_exclusive\":128},\"page_range\":null,\"time_range_ms\":null},\"text\":\"Exact passage text\"}]\n\nFields use snake_case. Ordinals must be strictly increasing and unique across every batch for the snapshot. Every range is a non-empty half-open [start, end_exclusive) interval; byte ranges must fit the snapshot."
    )]
    PassagesImport {
        #[arg(long)]
        operation_id: String,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        expected_snapshot_revision: u64,
        #[arg(long)]
        file: String,
    },
    /// Materialize exact snapshot bytes into a new local file.
    SnapshotExport {
        snapshot: String,
        #[arg(long)]
        output: String,
    },
}

#[derive(Subcommand)]
pub enum WorkflowCommands {
    /// Ask the configured planner to create a one-run graph and execute it.
    PlanRun {
        /// Natural-language goal for the dynamic planner.
        #[arg(long)]
        goal: String,
        /// JSON object supplied as the graph's run inputs.
        #[arg(long, default_value = "{}")]
        inputs: String,
        /// Durable thread identifier (generated when omitted).
        #[arg(long)]
        thread: Option<String>,
    },
    /// Inspect and operate durable graph runs.
    Graph {
        #[command(subcommand)]
        subcommand: GraphCommands,
    },
    /// Manage immutable reusable-workflow templates.
    Template {
        #[command(subcommand)]
        subcommand: TemplateCommands,
    },
}

#[derive(Subcommand)]
pub enum GraphCommands {
    /// Replace this run's user constraints at the expected revision.
    Constraints {
        run_id: String,
        #[arg(long)]
        expected_revision: u64,
        #[arg(long)]
        constraints: String,
    },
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
pub enum TemplateCommands {
    /// Save an immutable template version directly from a completed graph run.
    Save {
        template_id: String,
        #[arg(long)]
        run: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        intent: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List saved templates or all versions for one template ID.
    List {
        template_id: Option<String>,
        #[arg(long, default_value = "100")]
        limit: usize,
    },
    /// Run a published immutable template using either --latest or an explicit --version.
    Run {
        template_id: String,
        #[arg(
            long,
            action = ArgAction::SetTrue,
            conflicts_with = "version",
            required_unless_present = "version"
        )]
        latest: bool,
        #[arg(long, conflicts_with = "latest", required_unless_present = "latest")]
        version: Option<u64>,
        /// JSON object supplied as template inputs.
        #[arg(long, default_value = "{}")]
        inputs: String,
        /// Durable thread identifier (generated when omitted).
        #[arg(long)]
        thread: Option<String>,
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
pub enum PluginsCommands {
    /// List loaded plugins and component diagnostics.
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
            parse(&["miumiu", "plugins", "list"]).command,
            Commands::Plugins { subcommand: PluginsCommands::List }
        ));
        assert!(matches!(
            parse(&["miumiu", "workflow", "graph", "inspect", "run-1", "--event-limit", "25"]).command,
            Commands::Workflow { subcommand: WorkflowCommands::Graph { subcommand: GraphCommands::Inspect { run_id, event_limit: 25 } } } if run_id == "run-1"
        ));
        assert!(matches!(
            parse(&["miumiu", "workflow", "graph", "effect", "run-1", "not-committed", "--retry"]).command,
            Commands::Workflow { subcommand: WorkflowCommands::Graph { subcommand: GraphCommands::Effect { resolution: EffectCommands::NotCommitted { retry: true }, .. } } }
        ));
        assert!(matches!(
            parse(&["miumiu", "workflow", "template", "run", "research", "--latest", "--inputs", r#"{"query":"rust"}"#]).command,
            Commands::Workflow { subcommand: WorkflowCommands::Template { subcommand: TemplateCommands::Run { latest: true, version: None, .. } } }
        ));
        assert!(matches!(
            parse(&["miumiu", "context", "source", "research-session", "7", "--offset", "8191", "--limit", "8192"]).command,
            Commands::Context { subcommand: ContextCommands::Source { session, sequence: 7, offset: 8191, limit: 8192 } } if session == "research-session"
        ));
        assert!(matches!(
            parse(&["miumiu", "workflow", "graph", "constraints", "run-1", "--expected-revision", "3", "--constraints", r#"["read only","保留完整原文"]"#]).command,
            Commands::Workflow { subcommand: WorkflowCommands::Graph { subcommand: GraphCommands::Constraints { run_id, expected_revision: 3, constraints } } } if run_id == "run-1" && constraints.contains("保留完整原文")
        ));
    }

    #[test]
    fn memory_and_artifact_commands_parse() {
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
            parse(&["miumiu", "memory", "proposals", "list", "--queue", "awaiting-adjudication", "--limit", "12"]).command,
            Commands::Memory { subcommand: MemoryCommands::Proposals { subcommand: MemoryProposalCommands::List { queue: MemoryProposalQueueArg::AwaitingAdjudication, limit: 12 } } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "jobs", "retry", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "run-1", "--expected-revision", "4"]).command,
            Commands::Memory { subcommand: MemoryCommands::Jobs { subcommand: MemoryJobCommands::Retry(args) } } if args.expected_revision == 4
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "feedback", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-revision", "1", "--kind", "relevant", "--candidate", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--candidate-revision", "2"]).command,
            Commands::Memory { subcommand: MemoryCommands::Feedback { kind: MemoryFeedbackKindArg::Relevant, candidate_revision: Some(2), .. } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "artifacts", "snapshot-import", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--collection", "artifact-collection:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--expected-collection-revision", "1", "--media-type", "text/plain", "--file", "book.txt"]).command,
            Commands::Memory { subcommand: MemoryCommands::Artifacts { subcommand: MemoryArtifactCommands::SnapshotImport { expected_collection_revision: 1, .. } } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "artifacts", "search", "oolong", "--collection", "artifact-collection:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--json"]).command,
            Commands::Memory { subcommand: MemoryCommands::Artifacts { subcommand: MemoryArtifactCommands::Search { json: true, .. } } }
        ));
        assert!(matches!(
            parse(&["miumiu", "memory", "source-export", "evidence:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--output", "canonical.txt"]).command,
            Commands::Memory { subcommand: MemoryCommands::SourceExport { output, .. } } if output == "canonical.txt"
        ));
    }

    #[test]
    fn rejects_invalid_and_retired_commands_and_shows_nested_help() {
        for invalid in [
            &["miumiu", "memory", "forget", "01ABC"][..],
            &["miumiu", "memory", "maintain"],
            &["miumiu", "memory", "remember", "--domain", "preference", "I prefer tea"],
            &["miumiu", "memory", "correct", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV", "--expected-revision", "2", "Correction text", "--proposition", "Replacement proposition"],
            &["miumiu", "memory", "feedback", "--operation-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-id", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "--case-revision", "1", "--kind", "relevant", "--candidate", "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV"],
            &["miumiu", "evolution", "history"],
            &["miumiu", "evolution", "dream"],
            &["miumiu", "setup"],
            &["miumiu", "chat", "--plain"],
            &["miumiu", "plugins", "install", "example"],
            &["miumiu", "plugins", "remove", "example"],
            &["miumiu", "plugins", "update", "example"],
            &["miumiu", "workflow", "template", "run", "research"],
            &["miumiu", "workflow", "template", "run", "research", "--latest", "--version", "2"],
            &["miumiu", "context", "source", "session", "-1"],
        ] {
            assert!(Cli::try_parse_from(invalid.iter().copied()).is_err(), "{invalid:?}");
        }

        let help = Cli::try_parse_from(["miumiu", "workflow", "template", "run", "--help"]).err().unwrap().to_string();
        assert!(help.contains("--latest") && help.contains("--version") && help.contains("--inputs"));
        let passages = Cli::try_parse_from(["miumiu", "memory", "artifacts", "passages-import", "--help"]).err().unwrap().to_string();
        assert!(passages.contains("end_exclusive") && passages.contains("half-open"));
    }
}
