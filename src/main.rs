use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
#[cfg(test)]
use std::time::Duration;

use anyhow::{Context, Result};
use miumiu::agent::types::AgentEvent;
use miumiu::daemon::{client as daemon_client, service};
use miumiu::memory::paths::RuntimePaths;
use miumiu::memory::reset::{commit_memory_reset, preview_memory_reset};
#[cfg(test)]
use miumiu::memory::system::{AssistantMemory, AssistantMemoryBootstrap};
use miumiu::memory::system::{
    MemoryResponse, OperatorMemoryCommand, ProposalQueue, PurgeSelector, UserClaimDomain,
};
use miumiu::runtime::config::load_daemon_config;
#[cfg(test)]
use miumiu::runtime::graph::model::GraphRunStatus;
use miumiu::runtime::graph::InputParameterization;
use miumiu::runtime::memory_record::{parse_record_ref, record_ref_label};
use miumiu::transport::cli::{
    parse_args_help, CandidateCommands, CatalogCommands, Cli, Commands, EffectCommands,
    GraphCommands, LogCommands, McpCommands, MemoryArtifactCommands, MemoryClaimDomainArg,
    MemoryCommands, MemoryFeedbackKindArg, MemoryJobCommands, MemoryProposalCommands,
    MemoryProposalQueueArg, MemoryPurgeCommands, PluginsCommands, ServiceCommands, SkillsCommands,
    TemplateCommands, WorkflowCommands,
};
use mmdb::native_memory::{
    ArtifactLocator, ArtifactRange, NewArtifactPassage, OperationId, ProposalDecision,
    RecallCaseId, RecallFeedbackKind, RecordRef, RecordRevisionPin,
    MAX_ARTIFACT_PASSAGE_BATCH_BYTES,
};
#[cfg(test)]
use mmdb::native_memory::{MemoryDatabase, MemoryError};
#[cfg(test)]
use mmdb::StateStore;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

const MAX_WORKFLOW_JSON_ARGUMENT_BYTES: usize = 256 * 1024;
const MAX_WORKFLOW_COLLECTION_ITEMS: usize = 128;
const MAX_GRAPH_LIST_LIMIT: usize = 100;
const MAX_GRAPH_EVENT_LIMIT: usize = 500;
const MAX_ARTIFACT_PASSAGE_JSON_BYTES: usize = MAX_ARTIFACT_PASSAGE_BATCH_BYTES + 2 * 1024 * 1024;
const MAX_MEMORY_TERMINAL_EXCERPT_CHARS: usize = 1_024;

struct MemoryOperatorTarget {
    port: u16,
    auth_token: Option<String>,
    memory_operator_capability: String,
}

impl MemoryOperatorTarget {
    async fn execute_operator(&self, command: OperatorMemoryCommand) -> Result<MemoryResponse> {
        daemon_client::post_memory_operator(
            self.port,
            self.auth_token.as_deref(),
            &self.memory_operator_capability,
            &command,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn import_artifact_snapshot(
        &self,
        operation_id: OperationId,
        collection_id: mmdb::native_memory::ArtifactCollectionId,
        expected_collection_revision: u64,
        observed_at_ms: i64,
        media_type: String,
        file: &Path,
    ) -> Result<MemoryResponse> {
        daemon_client::post_artifact_snapshot(
            self.port,
            self.auth_token.as_deref(),
            &self.memory_operator_capability,
            operation_id,
            collection_id,
            expected_collection_revision,
            observed_at_ms,
            &media_type,
            file,
        )
        .await
    }

    async fn export_artifact_snapshot(
        &self,
        snapshot_id: mmdb::native_memory::ArtifactSnapshotId,
        output: &Path,
    ) -> Result<daemon_client::MemoryDownloadReceipt> {
        daemon_client::download_artifact_snapshot(
            self.port,
            self.auth_token.as_deref(),
            &self.memory_operator_capability,
            snapshot_id,
            output,
        )
        .await
    }

    async fn export_evidence_source(
        &self,
        evidence_id: mmdb::native_memory::EvidenceId,
        output: &Path,
    ) -> Result<daemon_client::MemoryDownloadReceipt> {
        daemon_client::download_evidence_source(
            self.port,
            self.auth_token.as_deref(),
            &self.memory_operator_capability,
            evidence_id,
            output,
        )
        .await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactPassageFileEntry {
    locator: ArtifactLocatorFileEntry,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactLocatorFileEntry {
    ordinal: u32,
    byte_range: Option<ArtifactRangeFileEntry>,
    page_range: Option<ArtifactRangeFileEntry>,
    time_range_ms: Option<ArtifactRangeFileEntry>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactRangeFileEntry {
    start: u64,
    end_exclusive: u64,
}

impl From<ArtifactRangeFileEntry> for ArtifactRange {
    fn from(value: ArtifactRangeFileEntry) -> Self {
        Self {
            start: value.start,
            end_exclusive: value.end_exclusive,
        }
    }
}

impl From<ArtifactPassageFileEntry> for NewArtifactPassage {
    fn from(value: ArtifactPassageFileEntry) -> Self {
        Self {
            locator: ArtifactLocator {
                ordinal: value.locator.ordinal,
                byte_range: value.locator.byte_range.map(Into::into),
                page_range: value.locator.page_range.map(Into::into),
                time_range_ms: value.locator.time_range_ms.map(Into::into),
            },
            text: value.text,
        }
    }
}

fn main() {
    let cli = match parse_args_help() {
        Some(cli) => cli,
        None => return,
    };

    if matches!(cli.command, Commands::Desktop) {
        #[cfg(feature = "desktop")]
        {
            miumiu::transport::desktop::run();
            return;
        }
        #[cfg(not(feature = "desktop"))]
        {
            eprintln!(
                "error: desktop UI is not in this build. Rebuild with `--features desktop` (or run `miumiu-desktop`)."
            );
            std::process::exit(1);
        }
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: failed to start runtime: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = runtime.block_on(run(cli)) {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    // In TUI mode the terminal is in alternate-screen raw mode and ratatui
    // owns stdout. If tracing also wrote to stdout, every log line would
    // corrupt the rendered frame (raw log lines bleeding into the chat view).
    // So for the TUI we redirect all tracing output to a log file instead.
    if matches!(
        cli.command,
        Commands::Chat { plain: false } | Commands::Setup
    ) {
        let paths = resolve_paths();
        paths.bootstrap_directories()?;
        let log_path = std::path::Path::new(&paths.root).join("miumiu.log");
        let file = std::fs::File::create(&log_path)?;
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(false)
            .with_ansi(false)
            .with_writer(std::sync::Arc::new(file))
            .init();
        return match cli.command {
            Commands::Chat { .. } => miumiu::transport::tui::run(paths).await,
            Commands::Setup => miumiu::transport::tui::run_setup(&paths).await,
            _ => unreachable!(),
        };
    }

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    match cli.command {
        Commands::Chat { plain } => run_chat(plain).await,
        Commands::Setup => Ok(()), // handled above in the TUI early-return block
        Commands::Desktop => unreachable!("desktop is handled before the tokio runtime starts"),
        Commands::Service { subcommand } => run_service(subcommand).await,
        Commands::Config => run_config(),
        Commands::Harness {
            data_root,
            subcommand,
        } => {
            let paths = match data_root {
                Some(root) => {
                    anyhow::ensure!(root.is_absolute(), "--data-root must be an absolute path");
                    RuntimePaths::resolve(root.to_str().context("--data-root is not UTF-8")?)
                }
                None => resolve_paths(),
            };
            miumiu::transport::harness::run(&paths, subcommand).await
        }
        Commands::Work {
            subcommand,
            data_root,
        } => {
            let paths = match data_root {
                Some(path) => {
                    anyhow::ensure!(path.is_absolute(), "--data-root must be an absolute path");
                    RuntimePaths::resolve(path.to_str().context("--data-root is not UTF-8")?)
                }
                None => resolve_paths(),
            };
            miumiu::transport::work::run(&paths, subcommand).await
        }
        Commands::Memory { subcommand } => run_memory(subcommand).await,
        Commands::Context { subcommand } => run_context(subcommand).await,
        Commands::Workflow { subcommand } => run_workflow(subcommand).await,
        Commands::Mcp { subcommand } => run_mcp(subcommand).await,
        Commands::Skills { subcommand } => run_skills(subcommand).await,
        Commands::Plugins { subcommand } => run_plugins(subcommand).await,
        Commands::Catalog { subcommand } => run_catalog(subcommand).await,
        Commands::Log { subcommand } => run_log(subcommand).await,
    }
}

async fn run_chat(plain: bool) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;

    if !plain {
        return miumiu::transport::tui::run(paths).await;
    }

    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    let session_id = client.bootstrap().await?.default_session_id;

    println!("miumiu chat — session {session_id}");
    println!("Type your message and press Enter. Ctrl+C to exit.\n");

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("you> ");
        io::stdout().flush()?;

        let line = match stdin.next_line().await? {
            Some(line) => line,
            None => break, // EOF (e.g. piped input drained)
        };
        let input = line.trim();

        if input.is_empty() {
            continue;
        }

        if is_exit_command(input) {
            break;
        }

        let events = client.chat_events(&session_id, input).await?;
        print_daemon_agent_output(events).await?;
    }

    Ok(())
}

async fn run_service(subcommand: ServiceCommands) -> Result<()> {
    let paths = std::env::var("MIUMIU_DAEMON_DATA_ROOT")
        .ok()
        .filter(|root| !root.trim().is_empty())
        .map(|root| RuntimePaths::resolve(&root))
        .unwrap_or_else(resolve_paths);

    match subcommand {
        ServiceCommands::Status => {
            let status = service::service_status(&paths);
            match (status.running, status.pid) {
                (true, Some(pid)) => println!("running (pid: {pid})"),
                (true, None) => println!("running"),
                (false, _) => println!("not running"),
            }
        }
        ServiceCommands::Start { foreground } => {
            if foreground {
                service::run_foreground(paths).await?;
            } else {
                let result = service::service_start(&paths);
                match (result.started, result.pid) {
                    (true, Some(pid)) => println!("started (pid: {pid})"),
                    (true, None) => println!("started"),
                    (false, _) => {
                        println!("not started: {}", result.reason.unwrap_or_default());
                    }
                }
            }
        }
        ServiceCommands::Stop => {
            let result = service::service_stop(&paths).await;
            match (result.stopped, result.pid) {
                (true, Some(pid)) => println!("stopped (pid: {pid})"),
                (true, None) => println!("stopped"),
                (false, _) => println!("not stopped: {}", result.reason.unwrap_or_default()),
            }
        }
    }

    Ok(())
}

fn run_config() -> Result<()> {
    let paths = resolve_paths();

    println!("config: {}", paths.config);
    println!("root: {}", paths.root);

    if Path::new(&paths.config).exists() {
        match std::fs::read_to_string(&paths.config) {
            Ok(contents) => println!("\n{contents}"),
            Err(error) => eprintln!("cannot read config: {error}"),
        }
    } else {
        println!("\n(config file does not exist yet)");
    }

    Ok(())
}

async fn run_memory(subcommand: MemoryCommands) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    if let MemoryCommands::Reset = &subcommand {
        return run_memory_reset(&paths);
    }
    let operator = open_memory_operator_target(&paths)?;

    match subcommand {
        MemoryCommands::Search { query, limit, json } => {
            let MemoryResponse::Recall { batch } = operator
                .execute_operator(OperatorMemoryCommand::Recall { query, limit })
                .await?
            else {
                anyhow::bail!("native memory returned an unexpected recall response");
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&batch)?);
                return Ok(());
            }
            if batch.citations.is_empty() {
                println!("No matching memories found.");
                return Ok(());
            }
            println!("recall-case:{}@{}", batch.case_id, batch.case_revision);
            for citation in batch.citations {
                println!(
                    "{}@{} [{} term(s){}] {}",
                    record_ref_label(citation.record),
                    citation.revision,
                    citation.matched_term_count,
                    if citation.exact_match { ", exact" } else { "" },
                    terminal_safe_bounded(&citation.text, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
                );
            }
        }
        MemoryCommands::Remember {
            operation_id,
            domain,
            evidence,
            proposition,
        } => {
            let operation_id = parse_operation_id(&operation_id)?;
            let observed_at_ms = operation_observed_at_ms(operation_id)?;
            let response = operator
                .execute_operator(OperatorMemoryCommand::RememberUserClaim {
                    operation_id,
                    domain: match domain {
                        MemoryClaimDomainArg::Profile => UserClaimDomain::Profile,
                        MemoryClaimDomainArg::Preference => UserClaimDomain::Preference,
                        MemoryClaimDomainArg::Note => UserClaimDomain::Note,
                    },
                    proposition: proposition.unwrap_or_else(|| evidence.clone()),
                    evidence_text: evidence,
                    observed_at_ms,
                })
                .await?;
            let MemoryResponse::Remembered {
                evidence_id,
                evidence_revision,
                claim_id,
                claim_revision,
            } = response
            else {
                anyhow::bail!("native memory returned an unexpected remember response");
            };
            println!("operation:{operation_id}");
            println!("evidence:{evidence_id}@{evidence_revision}");
            println!("claim:{claim_id}@{claim_revision}");
        }
        MemoryCommands::Inspect { record, revision } => {
            let record = parse_record_ref(&record)?;
            let response = operator
                .execute_operator(OperatorMemoryCommand::Inspect { record, revision })
                .await?;
            let MemoryResponse::Inspected { record } = response else {
                anyhow::bail!("native memory returned an unexpected inspect response");
            };
            println!("{}", serde_json::to_string_pretty(&record)?);
        }
        MemoryCommands::Correct {
            operation_id,
            claim,
            expected_revision,
            evidence,
            proposition,
        } => {
            let operation_id = parse_operation_id(&operation_id)?;
            let observed_at_ms = operation_observed_at_ms(operation_id)?;
            let claim_id = match parse_record_ref(&claim)? {
                RecordRef::Claim(id) => id,
                _ => anyhow::bail!("correction target must use claim:<ulid>"),
            };
            let response = operator
                .execute_operator(OperatorMemoryCommand::CorrectUserClaim {
                    operation_id,
                    claim_id,
                    expected_revision,
                    evidence_text: evidence,
                    replacement_proposition: proposition,
                    observed_at_ms,
                })
                .await?;
            let MemoryResponse::Corrected {
                correction_evidence_id,
                superseded_claim_id,
                superseded_claim_revision,
                replacement_claim_id,
                replacement_claim_revision,
                supersedes_relation_id,
                supersedes_relation_revision,
                invalidation_count,
            } = response
            else {
                anyhow::bail!("native memory returned an unexpected correction response");
            };
            println!("operation:{operation_id}");
            println!("evidence:{correction_evidence_id}@1");
            println!("claim:{superseded_claim_id}@{superseded_claim_revision} superseded");
            println!("claim:{replacement_claim_id}@{replacement_claim_revision} active");
            println!("relation:{supersedes_relation_id}@{supersedes_relation_revision} supersedes");
            println!("invalidated dependants: {invalidation_count}");
        }
        MemoryCommands::Retract {
            record,
            expected_revision,
        } => {
            let record = parse_record_ref(&record)?;
            let response = operator
                .execute_operator(OperatorMemoryCommand::Retract {
                    record,
                    expected_revision,
                })
                .await?;
            let MemoryResponse::Retraction { record, revision } = response else {
                anyhow::bail!("native memory returned an unexpected retraction response");
            };
            println!("{}@{revision} retracted", record_ref_label(record));
        }
        MemoryCommands::Purge { subcommand } => match subcommand {
            MemoryPurgeCommands::Preview { record } => {
                let record = parse_record_ref(&record)?;
                let response = operator
                    .execute_operator(OperatorMemoryCommand::PreviewPurge {
                        selector: PurgeSelector::Record { record },
                    })
                    .await?;
                let MemoryResponse::PurgePreview {
                    preview_token,
                    target,
                    payloads_to_make_unavailable,
                    invalidation_count,
                    expires_at_ms,
                } = response
                else {
                    anyhow::bail!("native memory returned an unexpected purge preview response");
                };
                println!("target: {}", record_ref_label(target));
                println!("payloads made unavailable: {payloads_to_make_unavailable}");
                println!("dependants invalidated: {invalidation_count}");
                println!("expires at (unix ms): {expires_at_ms}");
                println!("confirm with: miumiu memory purge confirm {preview_token}");
            }
            MemoryPurgeCommands::Confirm { preview_token } => {
                let response = operator
                    .execute_operator(OperatorMemoryCommand::ConfirmPurge { preview_token })
                    .await?;
                let MemoryResponse::PurgeCommitted {
                    target,
                    invalidated_count,
                    payloads_made_unavailable,
                } = response
                else {
                    anyhow::bail!("native memory returned an unexpected purge response");
                };
                println!("{} payload unavailable", record_ref_label(target));
                println!("payloads made unavailable: {payloads_made_unavailable}");
                println!("dependants invalidated: {invalidated_count}");
            }
        },
        MemoryCommands::Proposals { subcommand } => match subcommand {
            MemoryProposalCommands::List { queue, limit } => {
                let queue = match queue {
                    MemoryProposalQueueArg::All => ProposalQueue::All,
                    MemoryProposalQueueArg::PendingReview => ProposalQueue::PendingReview,
                    MemoryProposalQueueArg::AwaitingAdjudication => {
                        ProposalQueue::AwaitingAdjudication
                    }
                };
                let response = operator
                    .execute_operator(OperatorMemoryCommand::ListProposals { queue, limit })
                    .await?;
                let MemoryResponse::Proposals { entries, .. } = response else {
                    anyhow::bail!("native memory returned an unexpected proposal-list response");
                };
                if entries.is_empty() {
                    println!("No proposals in this queue.");
                } else {
                    println!("{}", serde_json::to_string_pretty(&entries)?);
                }
            }
            MemoryProposalCommands::Accept {
                operation_id,
                proposal,
                proposal_revision,
                review,
                review_revision,
            } => {
                run_proposal_adjudication(
                    &operator,
                    operation_id,
                    proposal,
                    proposal_revision,
                    review,
                    review_revision,
                    ProposalDecision::Accept,
                )
                .await?;
            }
            MemoryProposalCommands::Reject {
                operation_id,
                proposal,
                proposal_revision,
                review,
                review_revision,
            } => {
                run_proposal_adjudication(
                    &operator,
                    operation_id,
                    proposal,
                    proposal_revision,
                    review,
                    review_revision,
                    ProposalDecision::Reject,
                )
                .await?;
            }
        },
        MemoryCommands::Jobs { subcommand } => match subcommand {
            MemoryJobCommands::List { limit } => {
                print_memory_jobs(
                    operator
                        .execute_operator(OperatorMemoryCommand::ListUnresolvedJobs { limit })
                        .await?,
                )?;
            }
            MemoryJobCommands::Dead { limit } => {
                print_memory_jobs(
                    operator
                        .execute_operator(OperatorMemoryCommand::ListDeadLetterJobs { limit })
                        .await?,
                )?;
            }
            MemoryJobCommands::Retry {
                operation_id,
                run_id,
                expected_revision,
            } => {
                let operation_id = parse_operation_id(&operation_id)?;
                let response = operator
                    .execute_operator(OperatorMemoryCommand::RetryDeadLetterJob {
                        operation_id,
                        run_id,
                        expected_revision,
                    })
                    .await?;
                let MemoryResponse::OutboxJobRetried { job, .. } = response else {
                    anyhow::bail!("native memory returned an unexpected job-retry response");
                };
                println!("{}", serde_json::to_string_pretty(&job)?);
            }
            MemoryJobCommands::Discard {
                operation_id,
                run_id,
                expected_revision,
            } => {
                let operation_id = parse_operation_id(&operation_id)?;
                let response = operator
                    .execute_operator(OperatorMemoryCommand::DiscardDeadLetterJob {
                        operation_id,
                        run_id,
                        expected_revision,
                    })
                    .await?;
                let MemoryResponse::OutboxJobDiscarded { job, .. } = response else {
                    anyhow::bail!("native memory returned an unexpected job-discard response");
                };
                println!("{}", serde_json::to_string_pretty(&job)?);
            }
        },
        MemoryCommands::Feedback {
            operation_id,
            case_id,
            case_revision,
            kind,
            candidate,
            candidate_revision,
        } => {
            let operation_id = parse_operation_id(&operation_id)?;
            let recall_case_id = RecallCaseId(parse_ulid(&case_id, "recall case")?);
            let candidate = match (candidate, candidate_revision) {
                (Some(record), Some(revision)) => Some(RecordRevisionPin {
                    record: parse_record_ref(&record)?,
                    revision,
                }),
                (None, None) => None,
                _ => anyhow::bail!("candidate and candidate-revision must be supplied together"),
            };
            let kind = match kind {
                MemoryFeedbackKindArg::Relevant => RecallFeedbackKind::Relevant,
                MemoryFeedbackKindArg::Irrelevant => RecallFeedbackKind::Irrelevant,
                MemoryFeedbackKindArg::Outdated => RecallFeedbackKind::Outdated,
                MemoryFeedbackKindArg::Unsafe => RecallFeedbackKind::Unsafe,
                MemoryFeedbackKindArg::MissingExpectedRecord => {
                    RecallFeedbackKind::MissingExpectedRecord
                }
            };
            let response = operator
                .execute_operator(OperatorMemoryCommand::RecordRecallFeedback {
                    operation_id,
                    recall_case_id,
                    recall_case_revision: case_revision,
                    candidate,
                    kind,
                })
                .await?;
            let MemoryResponse::RecallFeedbackRecorded { feedback } = response else {
                anyhow::bail!("native memory returned an unexpected feedback response");
            };
            println!("{}", serde_json::to_string_pretty(&feedback)?);
        }
        MemoryCommands::Artifacts { subcommand } => match subcommand {
            MemoryArtifactCommands::Search {
                query,
                collection,
                limit,
                json,
            } => {
                let collection_id = match parse_record_ref(&collection)? {
                    RecordRef::ArtifactCollection(id) => id,
                    _ => anyhow::bail!(
                        "artifact search collection must use artifact-collection:<ulid>"
                    ),
                };
                let response = operator
                    .execute_operator(OperatorMemoryCommand::RecallArtifactCollection {
                        query,
                        collection_id,
                        limit,
                    })
                    .await?;
                let MemoryResponse::Recall { batch } = response else {
                    anyhow::bail!("native memory returned an unexpected artifact recall response");
                };
                if json {
                    println!("{}", serde_json::to_string_pretty(&batch)?);
                    return Ok(());
                }
                if batch.citations.is_empty() {
                    println!("No matching artifact passages found.");
                } else {
                    println!("recall-case:{}@{}", batch.case_id, batch.case_revision);
                    for citation in batch.citations {
                        println!(
                            "{}@{} [{} term(s){}] {}",
                            record_ref_label(citation.record),
                            citation.revision,
                            citation.matched_term_count,
                            if citation.exact_match { ", exact" } else { "" },
                            terminal_safe_bounded(
                                &citation.text,
                                MAX_MEMORY_TERMINAL_EXCERPT_CHARS,
                            )
                        );
                        let provenance = citation
                            .evidence
                            .iter()
                            .filter_map(|evidence| evidence.citation.artifact)
                            .collect::<Vec<_>>();
                        if !provenance.is_empty() {
                            println!(
                                "  artifact-provenance: {}",
                                terminal_safe(&serde_json::to_string(&provenance)?)
                            );
                        }
                    }
                }
            }
            MemoryArtifactCommands::CollectionCreate {
                operation_id,
                label,
            } => {
                let operation_id = parse_operation_id(&operation_id)?;
                let response = operator
                    .execute_operator(OperatorMemoryCommand::CreateArtifactCollection {
                        operation_id,
                        label,
                    })
                    .await?;
                let MemoryResponse::ArtifactCollectionCreated { receipt } = response else {
                    anyhow::bail!("native memory returned an unexpected collection response");
                };
                println!(
                    "artifact-collection:{}@{}",
                    receipt.id, receipt.availability_revision
                );
            }
            MemoryArtifactCommands::SnapshotImport {
                operation_id,
                collection,
                expected_collection_revision,
                media_type,
                file,
            } => {
                let operation_id = parse_operation_id(&operation_id)?;
                let observed_at_ms = operation_observed_at_ms(operation_id)?;
                let collection_id = match parse_record_ref(&collection)? {
                    RecordRef::ArtifactCollection(id) => id,
                    _ => anyhow::bail!("snapshot collection must use artifact-collection:<ulid>"),
                };
                let response = operator
                    .import_artifact_snapshot(
                        operation_id,
                        collection_id,
                        expected_collection_revision,
                        observed_at_ms,
                        media_type,
                        Path::new(&file),
                    )
                    .await?;
                let MemoryResponse::ArtifactSnapshotImported { receipt } = response else {
                    anyhow::bail!("native memory returned an unexpected snapshot response");
                };
                println!(
                    "artifact-snapshot:{}@{}",
                    receipt.id, receipt.availability_revision
                );
                println!(
                    "evidence:{}@{}",
                    receipt.evidence.id, receipt.evidence.availability_revision
                );
            }
            MemoryArtifactCommands::PassagesImport {
                operation_id,
                snapshot,
                expected_snapshot_revision,
                file,
            } => {
                let operation_id = parse_operation_id(&operation_id)?;
                let snapshot_id = match parse_record_ref(&snapshot)? {
                    RecordRef::ArtifactSnapshot(id) => id,
                    _ => anyhow::bail!("passage snapshot must use artifact-snapshot:<ulid>"),
                };
                let encoded = read_bounded_file(
                    Path::new(&file),
                    MAX_ARTIFACT_PASSAGE_JSON_BYTES,
                    "artifact passage JSON",
                )?;
                let passages = serde_json::from_slice::<Vec<ArtifactPassageFileEntry>>(&encoded)
                    .with_context(|| format!("invalid passage JSON in `{file}`"))?
                    .into_iter()
                    .map(NewArtifactPassage::from)
                    .collect();
                let response = operator
                    .execute_operator(OperatorMemoryCommand::CreateArtifactPassages {
                        operation_id,
                        snapshot_id,
                        expected_snapshot_revision,
                        passages,
                    })
                    .await?;
                let MemoryResponse::ArtifactPassagesCreated { receipt } = response else {
                    anyhow::bail!("native memory returned an unexpected passage response");
                };
                println!("{}", serde_json::to_string_pretty(&receipt)?);
            }
            MemoryArtifactCommands::SnapshotExport { snapshot, output } => {
                let snapshot_id = match parse_record_ref(&snapshot)? {
                    RecordRef::ArtifactSnapshot(id) => id,
                    _ => anyhow::bail!("export target must use artifact-snapshot:<ulid>"),
                };
                let receipt = operator
                    .export_artifact_snapshot(snapshot_id, Path::new(&output))
                    .await?;
                println!("wrote {} exact bytes to {output}", receipt.byte_len);
            }
        },
        MemoryCommands::SourceExport { evidence, output } => {
            let evidence_id = match parse_record_ref(&evidence)? {
                RecordRef::Evidence(id) => id,
                _ => anyhow::bail!("source export requires evidence:<ulid>"),
            };
            let receipt = operator
                .export_evidence_source(evidence_id, Path::new(&output))
                .await?;
            println!(
                "wrote {} verified canonical bytes from {} / {} to {output}",
                receipt.byte_len,
                receipt
                    .source_session_id
                    .as_deref()
                    .unwrap_or("unknown-session"),
                receipt.source_run_id.as_deref().unwrap_or("unknown-run")
            );
        }
        MemoryCommands::Reset => unreachable!("reset is handled before opening memory"),
    }
    Ok(())
}

async fn run_proposal_adjudication(
    operator: &MemoryOperatorTarget,
    operation_id: String,
    proposal: String,
    proposal_revision: u64,
    review: String,
    review_revision: u64,
    decision: ProposalDecision,
) -> Result<()> {
    let operation_id = parse_operation_id(&operation_id)?;
    let proposal_id = match parse_record_ref(&proposal)? {
        RecordRef::Proposal(id) => id,
        _ => anyhow::bail!("proposal must use proposal:<ulid>"),
    };
    let review_case_id = match parse_record_ref(&review)? {
        RecordRef::ProposalReview(id) => id,
        _ => anyhow::bail!("review must use review:<ulid>"),
    };
    let response = operator
        .execute_operator(OperatorMemoryCommand::AdjudicateProposal {
            operation_id,
            proposal_id,
            expected_proposal_revision: proposal_revision,
            review_case_id,
            expected_review_revision: review_revision,
            decision,
        })
        .await?;
    let MemoryResponse::ProposalAdjudicated { receipt } = response else {
        anyhow::bail!("native memory returned an unexpected adjudication response");
    };
    println!("{}", serde_json::to_string_pretty(&receipt)?);
    Ok(())
}

fn print_memory_jobs(response: MemoryResponse) -> Result<()> {
    let MemoryResponse::OutboxJobs { jobs } = response else {
        anyhow::bail!("native memory returned an unexpected job-list response");
    };
    if jobs.is_empty() {
        println!("No matching memory jobs.");
    } else {
        println!("{}", serde_json::to_string_pretty(&jobs)?);
    }
    Ok(())
}

fn read_bounded_file(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>> {
    let metadata = std::fs::metadata(path)
        .with_context(|| format!("cannot inspect {label} file `{}`", path.display()))?;
    anyhow::ensure!(metadata.is_file(), "{label} path is not a regular file");
    anyhow::ensure!(
        metadata.len() <= max_bytes as u64,
        "{label} file exceeds {max_bytes} bytes"
    );
    let bytes = std::fs::read(path)
        .with_context(|| format!("cannot read {label} file `{}`", path.display()))?;
    anyhow::ensure!(!bytes.is_empty(), "{label} file must not be empty");
    anyhow::ensure!(
        bytes.len() <= max_bytes,
        "{label} file changed while reading and now exceeds {max_bytes} bytes"
    );
    Ok(bytes)
}

#[cfg(test)]
fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("export path must name a file"))?;
    let temp_path = parent.join(format!(
        ".{}.miumiu-{}.tmp",
        file_name.to_string_lossy(),
        ulid::Ulid::new()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp_path)
        .with_context(|| {
            format!(
                "cannot create sibling export staging file for `{}`",
                path.display(),
            )
        })?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .with_context(|| {
            format!(
                "cannot secure sibling export staging file for `{}`",
                path.display(),
            )
        })?;
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(error)
            .with_context(|| format!("cannot durably stage export for `{}`", path.display()));
    }
    drop(file);
    if let Err(error) = std::fs::hard_link(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error).with_context(|| {
            format!(
                "refusing to overwrite artifact export path `{}`",
                path.display()
            )
        });
    }
    std::fs::remove_file(&temp_path).with_context(|| {
        format!(
            "export was installed at `{}` but its staging link could not be removed",
            path.display()
        )
    })?;
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .with_context(|| {
            format!(
                "export was installed at `{}` but its parent directory could not be synced",
                path.display()
            )
        })?;
    Ok(())
}

fn run_memory_reset(paths: &RuntimePaths) -> Result<()> {
    ensure_memory_cli_database_available(paths)?;
    let workspace_roots = vec![std::env::current_dir()?];
    let preview = preview_memory_reset(paths, &workspace_roots)?;

    println!("This resets the full context store, including original conversation and tool history. Execution identities and effect states remain in runtime state.");
    println!("target: {}", preview.canonical_root().display());
    println!("old era: {}", preview.old_store_era_id());
    println!("new era: {}", preview.new_store_era_id());
    println!("entries: {}", preview.entry_count());
    println!("file bytes: {}", preview.total_file_bytes());
    println!("expires at (unix ms): {}", preview.expires_at_unix_ms());
    println!(
        "The old era will be quarantined beside the new store and will not be deleted automatically."
    );
    println!("confirmation digest: {}", preview.confirmation_digest());
    print!("Type the full confirmation digest to continue: ");
    io::stdout().flush()?;

    let mut confirmation = String::new();
    io::stdin().read_line(&mut confirmation)?;
    anyhow::ensure!(
        confirmation.trim() == preview.confirmation_digest(),
        "confirmation digest did not match; memory was not reset"
    );

    let receipt = commit_memory_reset(&preview, confirmation.trim(), &workspace_roots)?;
    println!("memory reset committed");
    println!("active era: {}", receipt.new_store_era_id());
    println!("quarantine: {}", receipt.quarantine_path().display());
    Ok(())
}

fn open_memory_operator_target(paths: &RuntimePaths) -> Result<MemoryOperatorTarget> {
    if !service::service_status(paths).running {
        let started = service::service_start(paths);
        anyhow::ensure!(
            started.started,
            "failed to start required miumiu daemon: {}",
            started
                .reason
                .unwrap_or_else(|| "unknown startup failure".to_string())
        );
    }
    let daemon = load_daemon_config(paths)?;
    let memory_operator_capability =
        miumiu::daemon::memory_wire::read_capability(&paths.memory_operator_capability())?;
    let auth_token = daemon.auth_token.or_else(|| {
        std::env::var("MIUMIU_DAEMON_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
    });
    Ok(MemoryOperatorTarget {
        port: daemon.port,
        auth_token,
        memory_operator_capability,
    })
}

#[cfg(test)]
fn open_memory_cli(paths: &RuntimePaths) -> Result<AssistantMemoryBootstrap> {
    ensure_memory_cli_database_available(paths)?;
    let runtime_state = std::sync::Arc::new(StateStore::open_path(
        &paths.runtime_store_dir,
        0,
        &miumiu::runtime::store::runtime_store_format(),
    )?);
    let memory = open_or_create_memory_database(Path::new(&paths.memory_store_dir))?;
    Ok(AssistantMemory::bootstrap(
        std::sync::Arc::new(memory),
        runtime_state,
    ))
}

#[cfg(test)]
fn open_or_create_memory_database(path: &Path) -> Result<MemoryDatabase> {
    match MemoryDatabase::open(path) {
        Ok(memory) => Ok(memory),
        Err(_open_error) if !path.exists() => match MemoryDatabase::create(path) {
            Ok(memory) => Ok(memory),
            Err(MemoryError::StoreAlreadyExists(_)) => Ok(MemoryDatabase::open(path)?),
            Err(create_error) => Err(create_error.into()),
        },
        Err(error) => Err(error.into()),
    }
}

fn parse_operation_id(value: &str) -> Result<OperationId> {
    parse_ulid(value, "operation").map(OperationId)
}

fn operation_observed_at_ms(operation_id: OperationId) -> Result<i64> {
    i64::try_from(operation_id.0.timestamp_ms())
        .context("operation ULID timestamp exceeds the supported observation range")
}

fn parse_ulid(value: &str, kind: &str) -> Result<ulid::Ulid> {
    value
        .parse::<ulid::Ulid>()
        .with_context(|| format!("invalid {kind} ULID `{value}`"))
}

fn ensure_memory_cli_database_available(paths: &RuntimePaths) -> Result<()> {
    let status = service::service_status(paths);
    if status.running {
        let owner = status
            .pid
            .map(|pid| format!(" (pid {pid})"))
            .unwrap_or_default();
        anyhow::bail!(
            "the running miumiu service{owner} owns the memory database; ordinary memory commands are forwarded to its authenticated local operator endpoint, while reset requires stopping the service"
        );
    }
    Ok(())
}

async fn run_context(subcommand: miumiu::transport::cli::ContextCommands) -> Result<()> {
    run_context_at(&resolve_paths(), subcommand).await
}

async fn run_context_at(
    paths: &RuntimePaths,
    subcommand: miumiu::transport::cli::ContextCommands,
) -> Result<()> {
    use miumiu::runtime::context::ContextReadRequest;
    use miumiu::transport::cli::ContextCommands;
    let request = match subcommand {
        ContextCommands::History {
            session,
            after,
            limit,
        } => ContextReadRequest::History {
            session,
            after,
            limit,
        },
        ContextCommands::Source {
            session,
            sequence,
            offset,
            limit,
        } => ContextReadRequest::Source {
            session,
            sequence,
            offset,
            limit,
        },
    };
    let client = daemon_client::DaemonClient::connect_or_start(paths).await?;
    let result = client.read_context(&request).await?;
    if let Ok(source) =
        serde_json::from_value::<miumiu::runtime::context::ContextSourcePage>(result.clone())
    {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"source":source.pin,"text":String::from_utf8_lossy(&source.page.bytes),"bytes":source.page.bytes,"nextOffset":source.page.next_offset,"totalBytes":source.page.total_bytes})
            )?
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(())
}

async fn run_workflow(subcommand: WorkflowCommands) -> Result<()> {
    let paths = resolve_paths();
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    let value = match subcommand {
        WorkflowCommands::List => client.get_json("/workflows", &[]).await?,
        WorkflowCommands::Run { id } => {
            client
                .post_json(&format!("/workflows/{id}/run"), &json!({}))
                .await?
        }
        WorkflowCommands::PlanRun {
            goal,
            inputs,
            thread,
        } => {
            let inputs = parse_json_object_argument("inputs", &inputs)?;
            let thread_id =
                thread.unwrap_or_else(|| format!("workflow:dynamic:{}", uuid::Uuid::new_v4()));
            client
                .post_json(
                    "/graph/runs/dynamic",
                    &json!({ "threadId": thread_id, "goal": goal, "inputs": inputs }),
                )
                .await?
        }
        WorkflowCommands::Graph { subcommand } => {
            run_graph_command_remote(&client, subcommand).await?
        }
        WorkflowCommands::Candidate { subcommand } => {
            run_candidate_command_remote(&client, subcommand).await?
        }
        WorkflowCommands::Template { subcommand } => {
            run_template_command_remote(&client, subcommand).await?
        }
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CandidateParameterArgument {
    node_id: String,
    target_pointer: String,
    input_pointer: String,
    #[serde(default)]
    schema: Option<Value>,
    #[serde(default = "default_parameter_required")]
    required: bool,
}

async fn run_graph_command_remote(
    client: &daemon_client::DaemonClient,
    subcommand: GraphCommands,
) -> Result<Value> {
    match subcommand {
        GraphCommands::Constraints {
            run_id,
            expected_revision,
            constraints,
        } => {
            anyhow::ensure!(constraints.len() <= 16 * 1024, "constraints exceed 16 KiB");
            let run = client
                .update_graph_constraints(
                    &run_id,
                    &miumiu::daemon::protocol::GraphConstraintsRequest {
                        expected_revision,
                        constraints: serde_json::from_str(&constraints)?,
                    },
                )
                .await?;
            Ok(json!({"ok": true, "run": run}))
        }

        GraphCommands::List { limit } => {
            ensure_limit("graph run list limit", limit, MAX_GRAPH_LIST_LIMIT)?;
            client
                .get_json("/graph/runs", &[("limit", limit.to_string())])
                .await
        }
        GraphCommands::Inspect {
            run_id,
            event_limit,
        } => {
            ensure_limit("graph event limit", event_limit, MAX_GRAPH_EVENT_LIMIT)?;
            client
                .get_json(
                    &format!("/graph/runs/{run_id}"),
                    &[("eventsLimit", event_limit.to_string())],
                )
                .await
        }
        GraphCommands::Cancel { run_id } => {
            client
                .post_json(&format!("/graph/runs/{run_id}/cancel"), &json!({}))
                .await
        }
        GraphCommands::Suspend { run_id, reason } => {
            let reason = parse_json_argument("suspension reason", &reason)?;
            client
                .post_json(
                    &format!("/graph/runs/{run_id}/suspend"),
                    &json!({ "reason": reason }),
                )
                .await
        }
        GraphCommands::Resume { run_id } => {
            client
                .post_json(&format!("/graph/runs/{run_id}/resume"), &json!({}))
                .await
        }
        GraphCommands::Approve {
            run_id,
            reject,
            payload,
        } => {
            let payload = parse_json_argument("approval payload", &payload)?;
            client
                .post_json(
                    &format!("/graph/runs/{run_id}/approval"),
                    &json!({ "approved": !reject, "payload": payload }),
                )
                .await
        }
        GraphCommands::Effect { run_id, resolution } => {
            let body = match resolution {
                EffectCommands::Committed {
                    output,
                    external_receipt_id,
                } => json!({
                    "committed": true,
                    "output": parse_json_argument("effect output", &output)?,
                    "externalReceiptId": external_receipt_id,
                }),
                EffectCommands::NotCommitted { retry } => json!({
                    "committed": false,
                    "retry": retry,
                }),
            };
            client
                .post_json(&format!("/graph/runs/{run_id}/effect"), &body)
                .await
        }
    }
}

async fn run_candidate_command_remote(
    client: &daemon_client::DaemonClient,
    subcommand: CandidateCommands,
) -> Result<Value> {
    match subcommand {
        CandidateCommands::Create {
            candidate_id,
            run,
            intent,
            parameters,
            input_schema,
            state_schema,
            output_schema,
            tool_schema_hashes,
        } => {
            ensure_collection("parameterization", &parameters)?;
            ensure_total_argument_bytes("parameterizations", &parameters)?;
            let parameterizations = parameters
                .iter()
                .enumerate()
                .map(|(index, raw)| parse_parameterization(index, raw))
                .collect::<Result<Vec<_>>>()?;
            let parameterizations = parameterizations
                .into_iter()
                .map(|parameter| {
                    json!({
                        "nodeId": parameter.node_id,
                        "targetPointer": parameter.target_pointer,
                        "inputPointer": parameter.input_pointer,
                        "schema": parameter.schema,
                        "required": parameter.required,
                    })
                })
                .collect::<Vec<_>>();
            client
                .post_json(
                    "/graph/candidates/from-success",
                    &json!({
                        "candidateId": candidate_id,
                        "originRunId": run,
                        "intent": intent,
                        "parameterizations": parameterizations,
                        "inputSchema": input_schema
                            .map(|value| parse_json_argument("input schema", &value))
                            .transpose()?,
                        "stateSchema": state_schema
                            .map(|value| parse_json_argument("state schema", &value))
                            .transpose()?,
                        "outputSchema": output_schema
                            .map(|value| parse_json_argument("output schema", &value))
                            .transpose()?,
                        "toolSchemaHashes": parse_tool_schema_hashes(tool_schema_hashes)?,
                    }),
                )
                .await
        }
        CandidateCommands::List { limit } => {
            ensure_limit("candidate list limit", limit, MAX_GRAPH_LIST_LIMIT)?;
            client
                .get_json("/graph/candidates", &[("limit", limit.to_string())])
                .await
        }
        CandidateCommands::TestRun {
            candidate_id,
            inputs,
            thread,
        } => {
            let inputs = parse_json_object_argument("inputs", &inputs)?;
            let thread_id = thread.unwrap_or_else(|| {
                format!("workflow:candidate:{candidate_id}:{}", uuid::Uuid::new_v4())
            });
            client
                .post_json(
                    &format!("/graph/candidates/{candidate_id}/runs"),
                    &json!({ "threadId": thread_id, "inputs": inputs }),
                )
                .await
        }
        CandidateCommands::Validate {
            candidate_id,
            revision,
            tested_runs,
        } => {
            require_existing_revision("candidate", revision)?;
            client
                .post_json(
                    &format!("/graph/candidates/{candidate_id}/validate"),
                    &json!({
                        "expectedRevision": revision,
                        "testedRunIds": nonempty_unique_values("tested run", tested_runs)?,
                    }),
                )
                .await
        }
        CandidateCommands::Promote {
            candidate_id,
            revision,
            template,
            name,
            description,
        } => {
            require_existing_revision("candidate", revision)?;
            client
                .post_json(
                    &format!("/graph/candidates/{candidate_id}/promote"),
                    &json!({
                        "expectedRevision": revision,
                        "templateId": template,
                        "name": name,
                        "description": description,
                    }),
                )
                .await
        }
    }
}

async fn run_template_command_remote(
    client: &daemon_client::DaemonClient,
    subcommand: TemplateCommands,
) -> Result<Value> {
    match subcommand {
        TemplateCommands::List { template_id, limit } => {
            ensure_limit("template list limit", limit, MAX_GRAPH_LIST_LIMIT)?;
            let path = template_id
                .map(|id| format!("/graph/templates/{id}/versions"))
                .unwrap_or_else(|| "/graph/templates".to_string());
            client
                .get_json(&path, &[("limit", limit.to_string())])
                .await
        }
        TemplateCommands::Activate {
            template_id,
            version,
            revision,
        } => {
            client
                .post_json(
                    &format!("/graph/templates/{template_id}/activate"),
                    &json!({ "version": version, "expectedRevision": revision }),
                )
                .await
        }
        TemplateCommands::Rollback {
            template_id,
            version,
            revision,
        } => {
            require_existing_revision("template alias", revision)?;
            client
                .post_json(
                    &format!("/graph/templates/{template_id}/rollback"),
                    &json!({ "targetVersion": version, "expectedRevision": revision }),
                )
                .await
        }
        TemplateCommands::Disable {
            template_id,
            revision,
        } => {
            require_existing_revision("template alias", revision)?;
            client
                .post_json(
                    &format!("/graph/templates/{template_id}/disable"),
                    &json!({ "expectedRevision": revision }),
                )
                .await
        }
        TemplateCommands::Run {
            template_id,
            active,
            version,
            inputs,
            thread,
        } => {
            let inputs = parse_json_object_argument("inputs", &inputs)?;
            let thread_id = thread.unwrap_or_else(|| {
                format!("workflow:template:{template_id}:{}", uuid::Uuid::new_v4())
            });
            let selector = if active {
                json!({ "selector": "active" })
            } else {
                json!({
                    "selector": "version",
                    "version": version.ok_or_else(|| anyhow::anyhow!(
                        "template run requires --active or --version"
                    ))?,
                })
            };
            let mut body = selector;
            body["threadId"] = json!(thread_id);
            body["inputs"] = inputs;
            client
                .post_json(&format!("/graph/templates/{template_id}/runs"), &body)
                .await
        }
    }
}

fn default_parameter_required() -> bool {
    true
}

fn parse_parameterization(index: usize, raw: &str) -> Result<InputParameterization> {
    let label = format!("parameter {}", index.saturating_add(1));
    let value = parse_json_argument(&label, raw)?;
    let parsed: CandidateParameterArgument = serde_json::from_value(value)
        .with_context(|| format!("{label} must be a parameterization object"))?;
    require_nonempty_argument("parameter nodeId", &parsed.node_id)?;
    require_nonempty_argument("parameter targetPointer", &parsed.target_pointer)?;
    require_nonempty_argument("parameter inputPointer", &parsed.input_pointer)?;

    let mut parameter =
        InputParameterization::new(parsed.node_id, parsed.target_pointer, parsed.input_pointer);
    parameter.schema = parsed.schema;
    parameter.required = parsed.required;
    Ok(parameter)
}

fn parse_json_argument(label: &str, raw: &str) -> Result<Value> {
    if raw.len() > MAX_WORKFLOW_JSON_ARGUMENT_BYTES {
        anyhow::bail!(
            "{label} is {} bytes; maximum is {}",
            raw.len(),
            MAX_WORKFLOW_JSON_ARGUMENT_BYTES
        );
    }
    serde_json::from_str(raw).with_context(|| format!("{label} must be valid JSON"))
}

fn parse_json_object_argument(label: &str, raw: &str) -> Result<Value> {
    let value = parse_json_argument(label, raw)?;
    if !value.is_object() {
        anyhow::bail!("{label} must be a JSON object");
    }
    Ok(value)
}

fn parse_tool_schema_hashes(entries: Vec<String>) -> Result<BTreeMap<String, String>> {
    let mut hashes = BTreeMap::new();
    for entry in entries {
        let (tool, hash) = entry
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("tool schema hash must use TOOL=SCHEMA_HASH"))?;
        let tool = tool.trim();
        let hash = hash.trim();
        require_nonempty_argument("tool schema hash tool", tool)?;
        require_nonempty_argument("tool schema hash value", hash)?;
        if hashes.insert(tool.to_string(), hash.to_string()).is_some() {
            anyhow::bail!("duplicate tool schema hash for '{tool}'");
        }
    }
    Ok(hashes)
}

fn nonempty_unique_values(label: &str, values: Vec<String>) -> Result<Vec<String>> {
    let mut result = Vec::with_capacity(values.len());
    for value in values {
        let trimmed = value.trim();
        require_nonempty_argument(label, trimmed)?;
        result.push(trimmed.to_string());
    }
    result.sort();
    result.dedup();
    Ok(result)
}

fn require_nonempty_argument(label: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        anyhow::bail!("{label} must not be empty");
    }
    Ok(())
}

fn require_existing_revision(label: &str, revision: u64) -> Result<()> {
    if revision == 0 {
        anyhow::bail!("{label} revision must be the current non-zero storage revision");
    }
    Ok(())
}

fn ensure_limit(label: &str, value: usize, maximum: usize) -> Result<()> {
    if value > maximum {
        anyhow::bail!("{label} {value} exceeds maximum {maximum}");
    }
    Ok(())
}

fn ensure_collection<T>(label: &str, values: &[T]) -> Result<()> {
    ensure_limit(
        &format!("{label} count"),
        values.len(),
        MAX_WORKFLOW_COLLECTION_ITEMS,
    )
}

fn ensure_total_argument_bytes(label: &str, values: &[String]) -> Result<()> {
    let total = values.iter().try_fold(0_usize, |total, value| {
        total
            .checked_add(value.len())
            .ok_or_else(|| anyhow::anyhow!("{label} byte count overflow"))
    })?;
    if total > MAX_WORKFLOW_JSON_ARGUMENT_BYTES {
        anyhow::bail!(
            "{label} total {} bytes; maximum is {}",
            total,
            MAX_WORKFLOW_JSON_ARGUMENT_BYTES
        );
    }
    Ok(())
}

async fn run_mcp(subcommand: McpCommands) -> Result<()> {
    let paths = resolve_paths();
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;

    match subcommand {
        McpCommands::Status => {
            let statuses = client.bootstrap().await?.mcp;
            if statuses.is_empty() {
                println!("No MCP servers configured.");
            } else {
                for status in statuses {
                    println!(
                        "{}\t{}\t{} tool(s){}",
                        status.server_name,
                        if status.connected {
                            "connected"
                        } else {
                            "failed"
                        },
                        status.tool_count,
                        status
                            .error
                            .as_ref()
                            .map(|e| format!("\t{e}"))
                            .unwrap_or_default()
                    );
                }
            }
        }
    }

    Ok(())
}

async fn run_skills(subcommand: SkillsCommands) -> Result<()> {
    let paths = resolve_paths();
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;

    match subcommand {
        SkillsCommands::List => {
            let skills = client.bootstrap().await?.skills;
            if skills.is_empty() {
                println!("No skills loaded.");
            } else {
                for skill in skills {
                    println!(
                        "{}\t{}\t{} script(s)\t{}",
                        skill.id,
                        skill.name,
                        skill.scripts.len(),
                        skill.root_path
                    );
                }
            }
        }
    }

    Ok(())
}

async fn run_plugins(subcommand: PluginsCommands) -> Result<()> {
    let paths = resolve_paths();
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;

    match subcommand {
        PluginsCommands::List => {
            let response: Value = client.get_json("/v1/plugins", &[]).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
    }
    Ok(())
}

#[cfg(test)]
fn redact_plugin_data(value: &str, plugin_data_root: &str) -> String {
    let mut redacted = value.replace(plugin_data_root, "<PLUGIN_DATA>");
    if let Ok(canonical) = std::fs::canonicalize(plugin_data_root) {
        let canonical = canonical.to_string_lossy();
        if canonical != plugin_data_root {
            redacted = redacted.replace(canonical.as_ref(), "<PLUGIN_DATA>");
        }
    }
    redacted
}

fn terminal_safe(value: &str) -> String {
    use std::fmt::Write as _;

    let mut safe = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\n' => safe.push_str("\\n"),
            '\r' => safe.push_str("\\r"),
            '\t' => safe.push_str("\\t"),
            character if character.is_control() => {
                write!(safe, "\\u{{{:x}}}", character as u32)
                    .expect("writing terminal-safe text to a String cannot fail");
            }
            character => safe.push(character),
        }
    }
    safe
}

fn terminal_safe_bounded(value: &str, max_chars: usize) -> String {
    let mut characters = value.chars();
    let prefix = characters.by_ref().take(max_chars).collect::<String>();
    if characters.next().is_some() {
        format!(
            "{} … [truncated; {} bytes]",
            terminal_safe(&prefix),
            value.len()
        )
    } else {
        terminal_safe(value)
    }
}

async fn run_catalog(subcommand: CatalogCommands) -> Result<()> {
    let paths = resolve_paths();
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    let response: Value = match subcommand {
        CatalogCommands::Show { provider } => {
            let query = provider
                .map(|provider| vec![("provider", provider)])
                .unwrap_or_default();
            client.get_json("/v1/catalog", &query).await?
        }
        CatalogCommands::Refresh => client.post_json("/v1/catalog/refresh", &json!({})).await?,
        CatalogCommands::Reset => client.post_json("/v1/catalog/reset", &json!({})).await?,
        CatalogCommands::Diff => client.post_json("/v1/catalog/diff", &json!({})).await?,
    };
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

async fn run_log(subcommand: LogCommands) -> Result<()> {
    let paths = resolve_paths();
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    let (kind, limit) = match subcommand {
        LogCommands::Turns { limit } => ("turns", limit),
        LogCommands::Tools { limit } => ("tools", limit),
    };
    let logs = client.recent_logs(limit).await?;
    let value = if kind == "turns" {
        serde_json::to_value(logs.turns)?
    } else {
        serde_json::to_value(logs.tools)?
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

fn resolve_paths() -> RuntimePaths {
    RuntimePaths::resolve(&RuntimePaths::default_root())
}

fn is_exit_command(input: &str) -> bool {
    matches!(input, "/quit" | "/exit")
}

#[cfg(test)]
fn graph_status_label(status: GraphRunStatus) -> &'static str {
    match status {
        GraphRunStatus::Planned => "planned",
        GraphRunStatus::Running => "running",
        GraphRunStatus::Suspended => "suspended",
        GraphRunStatus::Replanning => "replanning",
        GraphRunStatus::Completed => "completed",
        GraphRunStatus::Failed => "failed",
        GraphRunStatus::Cancelled => "cancelled",
        GraphRunStatus::EffectUnknown => "effectUnknown",
    }
}

async fn print_daemon_agent_output(
    mut events: tokio::sync::mpsc::Receiver<Result<AgentEvent, String>>,
) -> Result<()> {
    while let Some(event) = events.recv().await {
        match event.map_err(anyhow::Error::msg)? {
            AgentEvent::TextDelta { delta } => {
                print!("{delta}");
                io::stdout().flush()?;
            }
            AgentEvent::Done { .. } => {
                println!("\n");
                break;
            }
            AgentEvent::Error { message } => anyhow::bail!(message),
            AgentEvent::ToolStart { .. }
            | AgentEvent::ToolEnd { .. }
            | AgentEvent::HarnessDraft { .. }
            | AgentEvent::Reasoning { .. }
            | AgentEvent::TurnStart { .. }
            | AgentEvent::Progress { .. } => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_json_arguments_are_bounded_and_inputs_require_objects() {
        assert_eq!(
            parse_json_object_argument("inputs", r#"{"query":"rust"}"#).unwrap()["query"],
            "rust"
        );
        assert!(parse_json_object_argument("inputs", "[]")
            .unwrap_err()
            .to_string()
            .contains("JSON object"));

        let oversized = " ".repeat(MAX_WORKFLOW_JSON_ARGUMENT_BYTES + 1);
        assert!(parse_json_argument("payload", &oversized)
            .unwrap_err()
            .to_string()
            .contains("maximum"));
    }

    #[test]
    fn candidate_parameterizations_are_strict_and_default_to_required() {
        let parameter = parse_parameterization(
            0,
            r#"{
                "nodeId":"search",
                "targetPointer":"/query",
                "inputPointer":"/query"
            }"#,
        )
        .unwrap();
        assert_eq!(parameter.node_id, "search");
        assert!(parameter.required);

        assert!(parse_parameterization(
            0,
            r#"{
                "nodeId":"search",
                "targetPointer":"/query",
                "inputPointer":"/query",
                "unexpected":true
            }"#,
        )
        .is_err());
    }

    #[test]
    fn tool_schema_hashes_reject_ambiguous_or_duplicate_entries() {
        let hashes =
            parse_tool_schema_hashes(vec!["search=abc".to_string(), "write=def".to_string()])
                .unwrap();
        assert_eq!(hashes["search"], "abc");
        assert!(parse_tool_schema_hashes(vec!["missing-separator".to_string()]).is_err());
        assert!(parse_tool_schema_hashes(
            vec!["search=abc".to_string(), "search=def".to_string(),]
        )
        .is_err());
    }

    #[test]
    fn repeated_workflow_arguments_have_count_and_aggregate_byte_limits() {
        let too_many = vec![String::new(); MAX_WORKFLOW_COLLECTION_ITEMS + 1];
        assert!(ensure_collection("parameterization", &too_many).is_err());

        let oversized = vec![
            "x".repeat(MAX_WORKFLOW_JSON_ARGUMENT_BYTES / 2 + 1),
            "y".repeat(MAX_WORKFLOW_JSON_ARGUMENT_BYTES / 2 + 1),
        ];
        assert!(ensure_total_argument_bytes("parameters", &oversized).is_err());
    }

    #[test]
    fn graph_status_labels_do_not_collapse_operator_states_into_completed() {
        assert_eq!(graph_status_label(GraphRunStatus::Completed), "completed");
        assert_eq!(graph_status_label(GraphRunStatus::Suspended), "suspended");
        assert_eq!(
            graph_status_label(GraphRunStatus::EffectUnknown),
            "effectUnknown"
        );
    }

    #[test]
    fn plugin_diagnostics_do_not_expose_plugin_data_paths() {
        let root = "/Users/example/.miumiu/data/plugins";
        let diagnostic = format!("failed to create {root}/instance/cache");

        let redacted = redact_plugin_data(&diagnostic, root);

        assert_eq!(redacted, "failed to create <PLUGIN_DATA>/instance/cache");
        assert!(!redacted.contains(root));
    }

    #[test]
    fn plugin_cli_text_neutralizes_terminal_controls_and_record_breaks() {
        let unsafe_text = "v1\nserver\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07";

        let safe = terminal_safe(unsafe_text);

        assert_eq!(
            safe,
            "v1\\nserver\\u{1b}]8;;https://example.invalid\\u{7}link\\u{1b}]8;;\\u{7}"
        );
        assert!(!safe.chars().any(char::is_control));
    }

    #[test]
    fn memory_cli_excerpt_is_bounded_and_neutralizes_terminal_controls() {
        let unsafe_text = format!(
            "{}\x1b]52;c;secret\x07tail",
            "x".repeat(MAX_MEMORY_TERMINAL_EXCERPT_CHARS + 32)
        );

        let safe = terminal_safe_bounded(&unsafe_text, MAX_MEMORY_TERMINAL_EXCERPT_CHARS);

        assert!(safe.contains("[truncated;"));
        assert!(safe.len() < MAX_MEMORY_TERMINAL_EXCERPT_CHARS + 128);
        assert!(!safe.chars().any(char::is_control));
        assert!(!safe.contains("secret"));
    }

    #[test]
    fn operation_ulid_supplies_a_stable_retry_observation_time() {
        let operation_id = OperationId::new();
        let first = operation_observed_at_ms(operation_id).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        let retry = operation_observed_at_ms(operation_id).unwrap();

        assert_eq!(first, retry);
        assert_eq!(first as u64, operation_id.0.timestamp_ms());
    }

    #[test]
    fn exact_export_is_atomically_installed_and_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("snapshot.bin");

        write_new_file(&output, b"complete snapshot").unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"complete snapshot");
        assert_eq!(
            std::fs::metadata(&output).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(write_new_file(&output, b"replacement").is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"complete snapshot");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn memory_cli_refuses_to_open_database_owned_by_service() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(&paths.pid_file, std::process::id().to_string()).unwrap();

        let error = ensure_memory_cli_database_available(&paths).unwrap_err();

        assert!(error.to_string().contains("owns the memory database"));
        assert!(error.to_string().contains("reset requires stopping"));
    }

    #[tokio::test]
    async fn context_cli_reads_reopened_originals_and_rejects_unknown_positions() {
        use miumiu::transport::cli::ContextCommands;
        use mmdb::context::{ContextAccess, HistoryInput, HistoryKind};
        use mmdb::native_memory::{Actor, Scope};
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let database = MemoryDatabase::create_context(&paths.memory_store_dir).unwrap();
        let store = database
            .context(ContextAccess::new("local-user", Actor::System))
            .unwrap();
        let original = "完整原文😀".repeat(1100);
        store
            .append_history(
                OperationId::new(),
                HistoryInput {
                    sources: Vec::new(),
                    session: "cli-source".into(),
                    event_id: "cli-original".into(),
                    scope: Scope::Personal,
                    kind: HistoryKind::Notice,
                    media_type: "text/plain".into(),
                    occurred_at_ms: 1,
                    expected_sequence: None,
                },
                original.as_bytes(),
            )
            .unwrap();
        drop(store);
        drop(database);
        let config = json!({
            "agents": miumiu::runtime::config::AgentProfilesConfig::default(),
            "workspaceRoot": temp.path(),
            "llm": {
                "providers": {"openrouter":{"apiKey":"stub", "baseUrl":"http://127.0.0.1:1"}},
                "routing": {
                    "chat":{"provider":"openrouter","model":"stub-model"},
                    "memory_dream":{"provider":"openrouter","model":"stub-model"},
                    "memory_lawyer":{"provider":"openrouter","model":"stub-model"},
                    "general":{"provider":"openrouter","model":"stub-model"}
                }
            }
        });
        std::fs::write(&paths.config, config.to_string()).unwrap();
        let runtime = std::sync::Arc::new(
            miumiu::runtime::chat_runtime::Runtime::start::<miumiu::composition::DefaultBundle>(
                &paths,
            )
            .await
            .unwrap(),
        );
        let capability = miumiu::daemon::memory_wire::load_or_create_capability(
            &paths.memory_operator_capability(),
        )
        .unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let server = miumiu::daemon::server::ChatServer::start(
            runtime.clone(),
            0,
            None,
            capability,
            receiver,
        )
        .await
        .unwrap();
        let mut config = config;
        config["daemon"] = json!({"port":server.port});
        std::fs::write(&paths.config, config.to_string()).unwrap();
        std::fs::write(&paths.pid_file, std::process::id().to_string()).unwrap();

        daemon_client::DaemonClient::connect_for_setup(&paths)
            .await
            .unwrap()
            .bootstrap()
            .await
            .unwrap();
        run_context_at(
            &paths,
            ContextCommands::History {
                session: "cli-source".into(),
                after: 0,
                limit: 10,
            },
        )
        .await
        .unwrap();
        run_context_at(
            &paths,
            ContextCommands::Source {
                session: "cli-source".into(),
                sequence: 1,
                offset: 0,
                limit: 16,
            },
        )
        .await
        .unwrap();
        run_context_at(
            &paths,
            ContextCommands::Source {
                session: "cli-source".into(),
                sequence: 1,
                offset: 16,
                limit: 16,
            },
        )
        .await
        .unwrap();
        assert!(run_context_at(
            &paths,
            ContextCommands::Source {
                session: "cli-source".into(),
                sequence: 2,
                offset: 0,
                limit: 16
            }
        )
        .await
        .is_err());
        shutdown.send(true).unwrap();
        server
            .wait_for_shutdown(Duration::from_secs(2))
            .await
            .unwrap();
        runtime.shutdown(Duration::from_secs(2)).await.unwrap();
        drop(runtime);
        let database = MemoryDatabase::open_context(&paths.memory_store_dir).unwrap();
        let store = database
            .context(ContextAccess::new("local-user", Actor::System))
            .unwrap();
        assert_eq!(store.history_position("cli-source").unwrap(), 1);
    }

    #[test]
    fn memory_cli_forwards_to_the_running_authenticated_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::to_vec(&json!({
                "daemon": { "port": 43141, "authToken": "local-secret" }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(&paths.pid_file, std::process::id().to_string()).unwrap();
        let installed_capability = miumiu::daemon::memory_wire::load_or_create_capability(
            &paths.memory_operator_capability(),
        )
        .unwrap();

        let target = open_memory_operator_target(&paths).unwrap();

        assert_eq!(target.port, 43141);
        assert_eq!(target.auth_token.as_deref(), Some("local-secret"));
        assert_eq!(target.memory_operator_capability, installed_capability);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(paths.memory_operator_capability())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn memory_cli_uses_fixed_split_roots_and_reopens_native_records() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        let bootstrap = open_memory_cli(&paths).unwrap();
        let response = bootstrap
            .execute_operator(OperatorMemoryCommand::RememberUserClaim {
                operation_id: OperationId::new(),
                domain: UserClaimDomain::Preference,
                evidence_text: "I prefer tea".to_string(),
                proposition: "The owner prefers tea".to_string(),
                observed_at_ms: 1_700_000_000_000,
            })
            .await
            .unwrap();
        let MemoryResponse::Remembered { claim_id, .. } = response else {
            panic!("expected remembered response");
        };
        drop(bootstrap);

        let reopened = MemoryDatabase::open(&paths.memory_store_dir).unwrap();
        assert!(reopened.inspect_claim(claim_id).unwrap().is_some());
        assert!(std::path::Path::new(&paths.runtime_store_dir).exists());
        assert!(std::path::Path::new(&paths.memory_store_dir).exists());
    }

    #[test]
    fn memory_cli_open_or_create_reopens_an_existing_native_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory");

        drop(open_or_create_memory_database(&path).unwrap());
        drop(open_or_create_memory_database(&path).unwrap());
    }

    #[test]
    fn memory_cli_ignores_retired_database_path_override() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        let retired_path = dir.path().join("retired-configured-mmdb");
        std::fs::write(
            &paths.config,
            serde_json::to_vec(&json!({
                "database": { "path": retired_path }
            }))
            .unwrap(),
        )
        .unwrap();

        drop(open_memory_cli(&paths).unwrap());

        assert!(!retired_path.exists());
        assert!(std::path::Path::new(&paths.memory_store_dir).exists());
    }

    #[test]
    fn typed_memory_record_references_are_unambiguous() {
        let id = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        assert!(matches!(
            parse_record_ref(&format!("evidence:{id}")).unwrap(),
            RecordRef::Evidence(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("claim:{id}")).unwrap(),
            RecordRef::Claim(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("entity:{id}")).unwrap(),
            RecordRef::Entity(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("relation:{id}")).unwrap(),
            RecordRef::SemanticRelation(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("proposal:{id}")).unwrap(),
            RecordRef::Proposal(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("review:{id}")).unwrap(),
            RecordRef::ProposalReview(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("artifact-collection:{id}")).unwrap(),
            RecordRef::ArtifactCollection(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("artifact-snapshot:{id}")).unwrap(),
            RecordRef::ArtifactSnapshot(_)
        ));
        assert!(matches!(
            parse_record_ref(&format!("artifact-passage:{id}")).unwrap(),
            RecordRef::ArtifactPassage(_)
        ));
        assert!(parse_record_ref(id).is_err());
        assert!(parse_record_ref(&format!("node:{id}")).is_err());
    }
}
