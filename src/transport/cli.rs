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
    Chat {
        #[arg(long)]
        plain: bool,
    },
    /// Run the first-run setup wizard (configure provider, API key, model).
    Setup,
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
    Accept {
        #[arg(long)]
        operation_id: String,
        proposal: String,
        #[arg(long)]
        proposal_revision: u64,
        #[arg(long)]
        review: String,
        #[arg(long)]
        review_revision: u64,
    },
    /// Explicitly reject a reviewed proposal using exact revision pins.
    Reject {
        #[arg(long)]
        operation_id: String,
        proposal: String,
        #[arg(long)]
        proposal_revision: u64,
        #[arg(long)]
        review: String,
        #[arg(long)]
        review_revision: u64,
    },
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
    Retry {
        #[arg(long)]
        operation_id: String,
        run_id: String,
        #[arg(long)]
        expected_revision: u64,
    },
    /// Permanently discard one exact dead-letter revision.
    Discard {
        #[arg(long)]
        operation_id: String,
        run_id: String,
        #[arg(long)]
        expected_revision: u64,
    },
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
    /// List legacy declarative workflows.
    List,
    /// Run a legacy declarative workflow by ID.
    Run { id: String },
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
    /// Manage reusable-workflow candidates.
    Candidate {
        #[command(subcommand)]
        subcommand: CandidateCommands,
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
pub enum CandidateCommands {
    /// Create a draft candidate from a successfully completed graph run.
    Create {
        candidate_id: String,
        #[arg(long)]
        run: String,
        #[arg(long)]
        intent: String,
        /// Repeatable JSON parameterization object.
        #[arg(long = "parameter")]
        parameters: Vec<String>,
        #[arg(long)]
        input_schema: Option<String>,
        #[arg(long)]
        state_schema: Option<String>,
        #[arg(long)]
        output_schema: Option<String>,
        /// Repeatable TOOL=SCHEMA_HASH entry.
        #[arg(long = "tool-schema-hash")]
        tool_schema_hashes: Vec<String>,
    },
    /// List recent candidates.
    List {
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Execute the exact current candidate graph as validation evidence.
    TestRun {
        candidate_id: String,
        #[arg(long, default_value = "{}")]
        inputs: String,
        #[arg(long)]
        thread: Option<String>,
    },
    /// Validate the current candidate revision.
    Validate {
        candidate_id: String,
        /// Current candidate storage revision.
        #[arg(long)]
        revision: u64,
        /// Repeatable completed graph run used as validation evidence.
        #[arg(long = "tested-run")]
        tested_runs: Vec<String>,
    },
    /// Promote a validated candidate to a new immutable version.
    ///
    /// Promotion deliberately does not activate the new version.
    Promote {
        candidate_id: String,
        /// Current candidate storage revision.
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        template: String,
        #[arg(long)]
        name: String,
        #[arg(long, default_value = "")]
        description: String,
    },
}

#[derive(Subcommand)]
pub enum TemplateCommands {
    /// List aliases and immutable versions, optionally filtered by template ID.
    List {
        template_id: Option<String>,
        #[arg(long, default_value = "100")]
        limit: usize,
    },
    /// Explicitly point a template alias at an immutable version.
    Activate {
        template_id: String,
        version: u64,
        /// Current alias storage revision, or 0 when creating the alias.
        #[arg(long)]
        revision: u64,
    },
    /// Move an active alias to an earlier immutable version.
    Rollback {
        template_id: String,
        version: u64,
        /// Current alias storage revision.
        #[arg(long)]
        revision: u64,
    },
    /// Disable the currently active version and clear the alias target.
    Disable {
        template_id: String,
        /// Current alias storage revision.
        #[arg(long)]
        revision: u64,
    },
    /// Run a published immutable template using either its active alias or an
    /// explicit version. Exactly one selector is required.
    Run {
        template_id: String,
        #[arg(
            long,
            action = ArgAction::SetTrue,
            conflicts_with = "version",
            required_unless_present = "version"
        )]
        active: bool,
        #[arg(long, conflicts_with = "active", required_unless_present = "active")]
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

pub fn parse_args() -> Cli {
    Cli::parse()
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

pub fn format_help() -> String {
    use clap::CommandFactory;
    let mut buf = Vec::new();
    Cli::command().write_long_help(&mut buf).unwrap_or(());
    String::from_utf8(buf).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};

    #[test]
    fn command_definition_builds_without_duplicate_subcommands() {
        Cli::command().debug_assert();
    }

    #[test]
    fn legacy_workflow_commands_remain_parseable() {
        let list = Cli::try_parse_from(["miumiu", "workflow", "list"]).unwrap();
        assert!(matches!(
            list.command,
            Commands::Workflow {
                subcommand: WorkflowCommands::List
            }
        ));

        let run = Cli::try_parse_from(["miumiu", "workflow", "run", "daily"]).unwrap();
        assert!(matches!(
            run.command,
            Commands::Workflow {
                subcommand: WorkflowCommands::Run { id }
            } if id == "daily"
        ));
    }

    #[test]
    fn graph_operator_commands_parse() {
        let inspect = Cli::try_parse_from([
            "miumiu",
            "workflow",
            "graph",
            "inspect",
            "run-1",
            "--event-limit",
            "25",
        ])
        .unwrap();
        assert!(matches!(
            inspect.command,
            Commands::Workflow {
                subcommand: WorkflowCommands::Graph {
                    subcommand: GraphCommands::Inspect {
                        run_id,
                        event_limit: 25
                    }
                }
            } if run_id == "run-1"
        ));

        let effect = Cli::try_parse_from([
            "miumiu",
            "workflow",
            "graph",
            "effect",
            "run-1",
            "not-committed",
            "--retry",
        ])
        .unwrap();
        assert!(matches!(
            effect.command,
            Commands::Workflow {
                subcommand: WorkflowCommands::Graph {
                    subcommand: GraphCommands::Effect {
                        resolution: EffectCommands::NotCommitted { retry: true },
                        ..
                    }
                }
            }
        ));
    }

    #[test]
    fn memory_commands_parse() {
        let search =
            Cli::try_parse_from(["miumiu", "memory", "search", "乌龙茶", "--limit", "3"]).unwrap();
        assert!(matches!(
            search.command,
            Commands::Memory {
                subcommand: MemoryCommands::Search {
                    query,
                    limit: 3,
                    json: false,
                }
            } if query == "乌龙茶"
        ));

        let remember = Cli::try_parse_from([
            "miumiu",
            "memory",
            "remember",
            "--operation-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--domain",
            "preference",
            "I prefer tea",
            "--proposition",
            "The owner prefers tea",
        ])
        .unwrap();
        assert!(matches!(
            remember.command,
            Commands::Memory {
                subcommand: MemoryCommands::Remember {
                    domain: MemoryClaimDomainArg::Preference,
                    evidence,
                    proposition: Some(proposition),
                    ..
                }
            } if evidence == "I prefer tea" && proposition == "The owner prefers tea"
        ));

        let correct = Cli::try_parse_from([
            "miumiu",
            "memory",
            "correct",
            "--operation-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--expected-revision",
            "2",
            "Correction text",
            "--proposition",
            "Replacement proposition",
        ])
        .unwrap();
        assert!(matches!(
            correct.command,
            Commands::Memory {
                subcommand: MemoryCommands::Correct {
                    expected_revision: 2,
                    ..
                }
            }
        ));

        let preview = Cli::try_parse_from([
            "miumiu",
            "memory",
            "purge",
            "preview",
            "evidence:01ARZ3NDEKTSV4RRFFQ69G5FAV",
        ])
        .unwrap();
        assert!(matches!(
            preview.command,
            Commands::Memory {
                subcommand: MemoryCommands::Purge {
                    subcommand: MemoryPurgeCommands::Preview { .. }
                }
            }
        ));

        let reset = Cli::try_parse_from(["miumiu", "memory", "reset"]).unwrap();
        assert!(matches!(
            reset.command,
            Commands::Memory {
                subcommand: MemoryCommands::Reset
            }
        ));

        assert!(Cli::try_parse_from(["miumiu", "memory", "forget", "01ABC"]).is_err());
        assert!(Cli::try_parse_from(["miumiu", "memory", "maintain"]).is_err());
        assert!(Cli::try_parse_from([
            "miumiu",
            "memory",
            "remember",
            "--domain",
            "preference",
            "I prefer tea",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "miumiu",
            "memory",
            "correct",
            "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--expected-revision",
            "2",
            "Correction text",
            "--proposition",
            "Replacement proposition",
        ])
        .is_err());
    }

    #[test]
    fn memory_proposal_job_feedback_and_artifact_commands_parse() {
        let proposals = Cli::try_parse_from([
            "miumiu",
            "memory",
            "proposals",
            "list",
            "--queue",
            "awaiting-adjudication",
            "--limit",
            "12",
        ])
        .unwrap();
        assert!(matches!(
            proposals.command,
            Commands::Memory {
                subcommand: MemoryCommands::Proposals {
                    subcommand: MemoryProposalCommands::List {
                        queue: MemoryProposalQueueArg::AwaitingAdjudication,
                        limit: 12,
                    }
                }
            }
        ));

        let retry = Cli::try_parse_from([
            "miumiu",
            "memory",
            "jobs",
            "retry",
            "--operation-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "run-1",
            "--expected-revision",
            "4",
        ])
        .unwrap();
        assert!(matches!(
            retry.command,
            Commands::Memory {
                subcommand: MemoryCommands::Jobs {
                    subcommand: MemoryJobCommands::Retry {
                        expected_revision: 4,
                        ..
                    }
                }
            }
        ));

        let feedback = Cli::try_parse_from([
            "miumiu",
            "memory",
            "feedback",
            "--operation-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--case-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--case-revision",
            "1",
            "--kind",
            "relevant",
            "--candidate",
            "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--candidate-revision",
            "2",
        ])
        .unwrap();
        assert!(matches!(
            feedback.command,
            Commands::Memory {
                subcommand: MemoryCommands::Feedback {
                    kind: MemoryFeedbackKindArg::Relevant,
                    candidate_revision: Some(2),
                    ..
                }
            }
        ));

        let import = Cli::try_parse_from([
            "miumiu",
            "memory",
            "artifacts",
            "snapshot-import",
            "--operation-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--collection",
            "artifact-collection:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--expected-collection-revision",
            "1",
            "--media-type",
            "text/plain",
            "--file",
            "book.txt",
        ])
        .unwrap();
        assert!(matches!(
            import.command,
            Commands::Memory {
                subcommand: MemoryCommands::Artifacts {
                    subcommand: MemoryArtifactCommands::SnapshotImport {
                        expected_collection_revision: 1,
                        ..
                    }
                }
            }
        ));

        let artifact_search = Cli::try_parse_from([
            "miumiu",
            "memory",
            "artifacts",
            "search",
            "oolong",
            "--collection",
            "artifact-collection:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            artifact_search.command,
            Commands::Memory {
                subcommand: MemoryCommands::Artifacts {
                    subcommand: MemoryArtifactCommands::Search { json: true, .. }
                }
            }
        ));

        let source = Cli::try_parse_from([
            "miumiu",
            "memory",
            "source-export",
            "evidence:01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--output",
            "canonical.txt",
        ])
        .unwrap();
        assert!(matches!(
            source.command,
            Commands::Memory {
                subcommand: MemoryCommands::SourceExport { output, .. }
            } if output == "canonical.txt"
        ));

        assert!(Cli::try_parse_from([
            "miumiu",
            "memory",
            "feedback",
            "--operation-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--case-id",
            "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "--case-revision",
            "1",
            "--kind",
            "relevant",
            "--candidate",
            "claim:01ARZ3NDEKTSV4RRFFQ69G5FAV",
        ])
        .is_err());
    }

    #[test]
    fn retired_evolution_command_is_not_admitted() {
        assert!(Cli::try_parse_from(["miumiu", "evolution", "history"]).is_err());
        assert!(Cli::try_parse_from(["miumiu", "evolution", "dream"]).is_err());
    }

    #[test]
    fn plugins_list_has_no_mutating_subcommands_and_is_parseable() {
        let command = Cli::try_parse_from(["miumiu", "plugins", "list"]).unwrap();
        assert!(matches!(
            command.command,
            Commands::Plugins {
                subcommand: PluginsCommands::List
            }
        ));

        assert!(Cli::try_parse_from(["miumiu", "plugins", "install", "example"]).is_err());
        assert!(Cli::try_parse_from(["miumiu", "plugins", "remove", "example"]).is_err());
        assert!(Cli::try_parse_from(["miumiu", "plugins", "update", "example"]).is_err());
    }

    #[test]
    fn template_run_requires_exactly_one_selector() {
        assert!(
            Cli::try_parse_from(["miumiu", "workflow", "template", "run", "research",]).is_err()
        );
        assert!(Cli::try_parse_from([
            "miumiu",
            "workflow",
            "template",
            "run",
            "research",
            "--active",
            "--version",
            "2",
        ])
        .is_err());

        let active = Cli::try_parse_from([
            "miumiu",
            "workflow",
            "template",
            "run",
            "research",
            "--active",
            "--inputs",
            r#"{"query":"rust"}"#,
        ])
        .unwrap();
        assert!(matches!(
            active.command,
            Commands::Workflow {
                subcommand: WorkflowCommands::Template {
                    subcommand: TemplateCommands::Run {
                        active: true,
                        version: None,
                        ..
                    }
                }
            }
        ));
    }

    #[test]
    fn candidate_test_run_is_explicit_and_parameterized() {
        let command = Cli::try_parse_from([
            "miumiu",
            "workflow",
            "candidate",
            "test-run",
            "candidate-1",
            "--inputs",
            r#"{"query":"rust"}"#,
            "--thread",
            "candidate-validation",
        ])
        .unwrap();
        assert!(matches!(
            command.command,
            Commands::Workflow {
                subcommand: WorkflowCommands::Candidate {
                    subcommand: CandidateCommands::TestRun {
                        candidate_id,
                        thread: Some(thread),
                        ..
                    }
                }
            } if candidate_id == "candidate-1" && thread == "candidate-validation"
        ));
    }

    #[test]
    fn nested_help_describes_the_requested_operator_command() {
        let help = Cli::try_parse_from(["miumiu", "workflow", "template", "run", "--help"])
            .err()
            .unwrap()
            .to_string();
        assert!(help.contains("--active"));
        assert!(help.contains("--version"));
        assert!(help.contains("--inputs"));

        let passages =
            Cli::try_parse_from(["miumiu", "memory", "artifacts", "passages-import", "--help"])
                .err()
                .unwrap()
                .to_string();
        assert!(passages.contains("end_exclusive"));
        assert!(passages.contains("half-open"));
    }

    #[test]
    fn context_pages_and_constraint_versions_parse_without_losing_values() {
        let cli = Cli::try_parse_from([
            "miumiu",
            "context",
            "source",
            "research-session",
            "7",
            "--offset",
            "8191",
            "--limit",
            "8192",
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Commands::Context { subcommand: ContextCommands::Source { session, sequence:7, offset:8191, limit:8192 } } if session == "research-session")
        );
        let cli = Cli::try_parse_from([
            "miumiu",
            "workflow",
            "graph",
            "constraints",
            "run-1",
            "--expected-revision",
            "3",
            "--constraints",
            r#"["read only","保留完整原文"]"#,
        ])
        .unwrap();
        assert!(
            matches!(cli.command, Commands::Workflow { subcommand: WorkflowCommands::Graph { subcommand: GraphCommands::Constraints { run_id, expected_revision:3, constraints } } } if run_id == "run-1" && constraints.contains("保留完整原文"))
        );
        assert!(Cli::try_parse_from(["miumiu", "context", "source", "session", "-1"]).is_err());
    }

    #[test]
    fn desktop_command_parses() {
        let parsed = Cli::try_parse_from(["miumiu", "desktop"]).unwrap();
        assert!(matches!(parsed.command, Commands::Desktop));
    }
}
