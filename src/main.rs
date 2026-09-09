use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use miumiu::agent::types::AgentEvent;
use miumiu::daemon::{client as daemon_client, r#loop, service};
use miumiu::memory::paths::RuntimePaths;
use miumiu::memory::reset::{commit_memory_reset, preview_memory_reset};
use miumiu::memory::system::{
    AssistantMemory, AssistantMemoryBootstrap, MemoryResponse, OperatorMemoryCommand,
    ProposalQueue, PurgeSelector, UserClaimDomain,
};
use miumiu::runtime::chat_runtime::ChatRuntime;
use miumiu::runtime::config::load_daemon_config;
use miumiu::runtime::graph::model::{
    GraphRun, GraphRunStatus, TemplateAlias, TemplateCandidateStatus, TemplateRef,
    WorkflowTemplateVersion,
};
use miumiu::runtime::graph::{
    DraftCandidateRequest, EffectResolution, GraphEngine, GraphRunRequest, InputParameterization,
    PromotionRequest, TemplateManager, TemplateSelector,
};
use miumiu::runtime::memory_record::{parse_record_ref, record_ref_label};
use miumiu::runtime::store::RuntimeStore;
use miumiu::transport::cli::{
    parse_args_help, CandidateCommands, CatalogCommands, Cli, Commands, EffectCommands,
    GraphCommands, LogCommands, McpCommands, MemoryArtifactCommands, MemoryClaimDomainArg,
    MemoryCommands, MemoryFeedbackKindArg, MemoryJobCommands, MemoryProposalCommands,
    MemoryProposalQueueArg, MemoryPurgeCommands, PluginsCommands, ServiceCommands, SkillsCommands,
    TemplateCommands, WorkflowCommands,
};
use mmdb::native_memory::{
    ArtifactLocator, ArtifactRange, MemoryDatabase, MemoryError, NewArtifactPassage, OperationId,
    ProposalDecision, RecallCaseId, RecallFeedbackKind, RecordRef, RecordRevisionPin,
    MAX_ARTIFACT_PASSAGE_BATCH_BYTES, MAX_ARTIFACT_SNAPSHOT_BYTES,
};
use mmdb::StateStore;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

const MAX_WORKFLOW_JSON_ARGUMENT_BYTES: usize = 256 * 1024;
const MAX_WORKFLOW_COLLECTION_ITEMS: usize = 128;
const MAX_GRAPH_LIST_LIMIT: usize = 1_000;
const MAX_GRAPH_EVENT_LIMIT: usize = 10_000;
const MAX_ARTIFACT_PASSAGE_JSON_BYTES: usize = MAX_ARTIFACT_PASSAGE_BATCH_BYTES + 2 * 1024 * 1024;
const MAX_MEMORY_TERMINAL_EXCERPT_CHARS: usize = 1_024;

enum MemoryOperatorTarget {
    Embedded(AssistantMemoryBootstrap),
    Daemon {
        port: u16,
        auth_token: Option<String>,
        memory_operator_capability: String,
    },
}

impl MemoryOperatorTarget {
    async fn execute_operator(&self, command: OperatorMemoryCommand) -> Result<MemoryResponse> {
        match self {
            Self::Embedded(bootstrap) => bootstrap.execute_operator(command).await,
            Self::Daemon {
                port,
                auth_token,
                memory_operator_capability,
            } => {
                daemon_client::post_memory_operator(
                    *port,
                    auth_token.as_deref(),
                    memory_operator_capability,
                    &command,
                )
                .await
            }
        }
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
        match self {
            Self::Embedded(bootstrap) => {
                let bytes =
                    read_bounded_file(file, MAX_ARTIFACT_SNAPSHOT_BYTES, "artifact snapshot")?;
                bootstrap
                    .execute_operator(OperatorMemoryCommand::ImportArtifactSnapshot {
                        operation_id,
                        collection_id,
                        expected_collection_revision,
                        observed_at_ms,
                        media_type,
                        bytes,
                    })
                    .await
            }
            Self::Daemon {
                port,
                auth_token,
                memory_operator_capability,
            } => {
                daemon_client::post_artifact_snapshot(
                    *port,
                    auth_token.as_deref(),
                    memory_operator_capability,
                    operation_id,
                    collection_id,
                    expected_collection_revision,
                    observed_at_ms,
                    &media_type,
                    file,
                )
                .await
            }
        }
    }

    async fn export_artifact_snapshot(
        &self,
        snapshot_id: mmdb::native_memory::ArtifactSnapshotId,
        output: &Path,
    ) -> Result<daemon_client::MemoryDownloadReceipt> {
        match self {
            Self::Embedded(bootstrap) => {
                let response = bootstrap
                    .execute_operator(OperatorMemoryCommand::MaterializeArtifactSnapshot {
                        snapshot_id,
                    })
                    .await?;
                let MemoryResponse::ArtifactSnapshotMaterialized { blob } = response else {
                    anyhow::bail!("native memory returned an unexpected materialize response");
                };
                let blob = blob.ok_or_else(|| {
                    anyhow::anyhow!("artifact snapshot payload is unavailable or purged")
                })?;
                write_new_file(output, &blob.bytes)?;
                Ok(daemon_client::MemoryDownloadReceipt {
                    byte_len: blob.bytes.len() as u64,
                    content_digest: miumiu::daemon::memory_wire::digest_hex(&blob.content_digest),
                    media_type: blob.media_type,
                    source_session_id: None,
                    source_run_id: None,
                    source_state_revision: None,
                })
            }
            Self::Daemon {
                port,
                auth_token,
                memory_operator_capability,
            } => {
                daemon_client::download_artifact_snapshot(
                    *port,
                    auth_token.as_deref(),
                    memory_operator_capability,
                    snapshot_id,
                    output,
                )
                .await
            }
        }
    }

    async fn export_evidence_source(
        &self,
        evidence_id: mmdb::native_memory::EvidenceId,
        output: &Path,
    ) -> Result<daemon_client::MemoryDownloadReceipt> {
        match self {
            Self::Embedded(bootstrap) => {
                let response = bootstrap
                    .execute_operator(OperatorMemoryCommand::ResolveEvidenceSource { evidence_id })
                    .await?;
                let MemoryResponse::EvidenceSourceResolved { pin, bytes } = response else {
                    anyhow::bail!("native memory returned an unexpected source response");
                };
                write_new_file(output, &bytes)?;
                Ok(daemon_client::MemoryDownloadReceipt {
                    byte_len: bytes.len() as u64,
                    content_digest: miumiu::daemon::memory_wire::digest_hex(&pin.content_digest),
                    media_type: "application/octet-stream".to_string(),
                    source_session_id: Some(pin.session_id),
                    source_run_id: Some(pin.run_id),
                    source_state_revision: Some(pin.observed_state_revision),
                })
            }
            Self::Daemon {
                port,
                auth_token,
                memory_operator_capability,
            } => {
                daemon_client::download_evidence_source(
                    *port,
                    auth_token.as_deref(),
                    memory_operator_capability,
                    evidence_id,
                    output,
                )
                .await
            }
        }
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

    let runtime = ChatRuntime::start(&paths).await?;
    let session_id = runtime.default_session().session_id().to_string();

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

        let mut subscriber = runtime.agent.subscribe();
        runtime.run_turn(input).await?;
        print_agent_output(&mut subscriber).await?;
    }

    runtime.shutdown(Duration::from_secs(10)).await?;
    Ok(())
}

async fn run_service(subcommand: ServiceCommands) -> Result<()> {
    let paths = resolve_paths();

    match subcommand {
        ServiceCommands::Status => {
            let status = service::service_status(&paths);
            match (status.running, status.pid) {
                (true, Some(pid)) => println!("running (pid: {pid})"),
                (true, None) => println!("running"),
                (false, _) => println!("not running"),
            }
        }
        ServiceCommands::Start { foreground } => match foreground {
            Some(_) => {
                let (tx, rx) = tokio::sync::watch::channel(false);

                // Watch for both SIGINT (Ctrl+C) and SIGTERM so the daemon
                // shuts down cleanly when stopped via `kill` or systemd.
                let tx_clone = tx.clone();
                tokio::spawn(async move {
                    let mut sigint = match tokio::signal::unix::signal(
                        tokio::signal::unix::SignalKind::interrupt(),
                    ) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!("failed to install SIGINT handler: {e} — shutdown will rely on SIGTERM only");
                            // Fall through: we'll still wait on sigterm below.
                            // Create a never-resolving future for sigint by
                            // returning early from this arm.
                            // Instead, just install sigterm alone.
                            let mut sigterm = match tokio::signal::unix::signal(
                                tokio::signal::unix::SignalKind::terminate(),
                            ) {
                                Ok(s) => s,
                                Err(e) => {
                                    tracing::error!("failed to install any signal handlers: {e}");
                                    return;
                                }
                            };
                            let _ = sigterm.recv().await;
                            tracing::info!("SIGTERM received");
                            let _ = tx_clone.send(true);
                            return;
                        }
                    };
                    let mut sigterm = match tokio::signal::unix::signal(
                        tokio::signal::unix::SignalKind::terminate(),
                    ) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!("failed to install SIGTERM handler: {e} — shutdown will rely on SIGINT only");
                            let _ = sigint.recv().await;
                            tracing::info!("SIGINT received");
                            let _ = tx_clone.send(true);
                            return;
                        }
                    };
                    tokio::select! {
                        _ = sigint.recv() => {
                            tracing::info!("SIGINT received");
                        }
                        _ = sigterm.recv() => {
                            tracing::info!("SIGTERM received");
                        }
                    }
                    let _ = tx_clone.send(true);
                });

                r#loop::run_daemon_loop(paths, rx).await?;
            }
            None => {
                let result = service::service_start(&paths);
                match (result.started, result.pid) {
                    (true, Some(pid)) => println!("started (pid: {pid})"),
                    (true, None) => println!("started"),
                    (false, _) => {
                        println!("not started: {}", result.reason.unwrap_or_default());
                    }
                }
            }
        },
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
    if service::service_status(paths).running {
        let daemon = load_daemon_config(paths)?;
        let memory_operator_capability =
            miumiu::daemon::memory_wire::read_capability(&paths.memory_operator_capability())?;
        let auth_token = daemon.auth_token.or_else(|| {
            std::env::var("MIUMIU_DAEMON_TOKEN")
                .ok()
                .filter(|token| !token.is_empty())
        });
        return Ok(MemoryOperatorTarget::Daemon {
            port: daemon.port,
            auth_token,
            memory_operator_capability,
        });
    }
    Ok(MemoryOperatorTarget::Embedded(open_memory_cli(paths)?))
}

fn open_memory_cli(paths: &RuntimePaths) -> Result<AssistantMemoryBootstrap> {
    ensure_memory_cli_database_available(paths)?;
    let runtime_state = Arc::new(StateStore::open_path(
        &paths.runtime_store_dir,
        0,
        &miumiu::runtime::store::runtime_store_format(),
    )?);
    let memory = open_or_create_memory_database(Path::new(&paths.memory_store_dir))?;
    Ok(AssistantMemory::bootstrap(Arc::new(memory), runtime_state))
}

fn open_or_create_memory_database(path: &Path) -> Result<MemoryDatabase> {
    match MemoryDatabase::open(path) {
        Ok(memory) => Ok(memory),
        Err(_open_error) if !path.exists() => match MemoryDatabase::create(path) {
            Ok(memory) => Ok(memory),
            // Acquiring the create lease can finish an interrupted reset and
            // recreate the canonical root. Re-open that recovered store
            // instead of reporting a false create conflict.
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
    use miumiu::runtime::context::{ContextCoordinator, ContextReadRequest};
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
    let result = if service::service_status(paths).running {
        let daemon = load_daemon_config(paths)?;
        let capability =
            miumiu::daemon::memory_wire::read_capability(&paths.memory_operator_capability())?;
        let token = daemon
            .auth_token
            .or_else(|| std::env::var("MIUMIU_DAEMON_TOKEN").ok());
        daemon_client::post_context_read(daemon.port, token.as_deref(), &capability, &request)
            .await?
    } else {
        let database = Arc::new(mmdb::native_memory::MemoryDatabase::open_context(
            &paths.memory_store_dir,
        )?);
        let runtime = Arc::new(miumiu::runtime::store::RuntimeStore::open(
            &paths.runtime_store_dir,
        )?);
        let context = ContextCoordinator::new(database, runtime)?;
        context.recover_pending().await?;
        context.read_context(request).await?
    };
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
    if let WorkflowCommands::Graph {
        subcommand:
            GraphCommands::Constraints {
                run_id,
                expected_revision,
                constraints,
            },
    } = &subcommand
    {
        if service::service_status(&paths).running {
            anyhow::ensure!(constraints.len() <= 16 * 1024, "constraints exceed 16 KiB");
            let constraints: Vec<String> = serde_json::from_str(constraints)?;
            let daemon = load_daemon_config(&paths)?;
            let capability =
                miumiu::daemon::memory_wire::read_capability(&paths.memory_operator_capability())?;
            let token = daemon
                .auth_token
                .or_else(|| std::env::var("MIUMIU_DAEMON_TOKEN").ok());
            let run = daemon_client::post_graph_constraints(
                daemon.port,
                token.as_deref(),
                &capability,
                run_id,
                *expected_revision,
                &constraints,
            )
            .await?;
            return print_graph_run_status(&run);
        }
    }
    paths.bootstrap_directories()?;
    let runtime = ChatRuntime::start(&paths).await?;

    let command_result = run_workflow_command(&runtime, subcommand).await;
    let shutdown_result = runtime.shutdown(Duration::from_secs(10)).await;
    match (command_result, shutdown_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(command_error), Ok(())) => Err(command_error),
        (Ok(()), Err(shutdown_error)) => Err(shutdown_error),
        (Err(command_error), Err(shutdown_error)) => Err(anyhow::anyhow!(
            "{command_error}; runtime shutdown also failed: {shutdown_error}"
        )),
    }
}

async fn run_workflow_command(runtime: &ChatRuntime, subcommand: WorkflowCommands) -> Result<()> {
    match subcommand {
        WorkflowCommands::List => {
            let workflows = runtime.workflow_runner.definitions();
            if workflows.is_empty() {
                println!("No workflows loaded.");
            } else {
                for workflow in workflows {
                    println!(
                        "{}\t{}\t{} step(s)",
                        workflow.id,
                        if workflow.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        workflow.steps.len()
                    );
                }
            }
            for diagnostic in runtime.workflow_runner.diagnostics() {
                eprintln!("workflow load warning: {diagnostic}");
            }
        }
        WorkflowCommands::Run { id } => {
            let run = runtime.workflow_runner.run_once(&id).await?;
            println!(
                "workflow {} run {} status {}",
                run.workflow_id, run.run_id, run.status
            );
            if let Some(output) = run.output {
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
        }
        WorkflowCommands::PlanRun {
            goal,
            inputs,
            thread,
        } => {
            let inputs = parse_json_object_argument("inputs", &inputs)?;
            let thread_id =
                thread.unwrap_or_else(|| format!("workflow:dynamic:{}", uuid::Uuid::new_v4()));
            let run = runtime
                .graph_engine
                .plan_and_run(thread_id, goal, inputs)
                .await?;
            print_graph_run_status(&run)?;
        }
        WorkflowCommands::Graph { subcommand } => {
            run_graph_command(runtime, subcommand).await?;
        }
        WorkflowCommands::Candidate { subcommand } => {
            let manager = TemplateManager::new(runtime.graph_engine.store().clone());
            run_candidate_command(runtime.graph_engine.as_ref(), &manager, subcommand).await?;
        }
        WorkflowCommands::Template { subcommand } => {
            let manager = TemplateManager::new(runtime.graph_engine.store().clone());
            run_template_command(runtime.graph_engine.as_ref(), &manager, subcommand).await?;
        }
    }

    Ok(())
}

async fn run_graph_command(runtime: &ChatRuntime, subcommand: GraphCommands) -> Result<()> {
    let engine = runtime.graph_engine.as_ref();
    match subcommand {
        GraphCommands::Constraints {
            run_id,
            expected_revision,
            constraints,
        } => {
            anyhow::ensure!(constraints.len() <= 16 * 1024, "constraints exceed 16 KiB");
            let run = runtime
                .graph_engine
                .update_constraints(
                    &run_id,
                    expected_revision,
                    serde_json::from_str(&constraints)?,
                )
                .await?;
            print_graph_run_status(&run)?;
        }
        GraphCommands::List { limit } => {
            ensure_limit("graph run list limit", limit, MAX_GRAPH_LIST_LIMIT)?;
            let runs = engine.store().list_runs(limit)?;
            if runs.is_empty() {
                println!("No graph runs recorded.");
            } else {
                for stored in runs {
                    let run = stored.value;
                    let suspension = run
                        .suspension
                        .as_ref()
                        .map(|record| {
                            format!("\tsuspension={}", serialized_enum_label(record.reason))
                        })
                        .unwrap_or_default();
                    let template = run
                        .template
                        .as_ref()
                        .map(|template| {
                            format!("\ttemplate={}@{}", template.template_id, template.version)
                        })
                        .unwrap_or_default();
                    let candidate_test = run
                        .candidate_test
                        .as_ref()
                        .map(|candidate| {
                            format!(
                                "\tcandidateTest={}@r{}",
                                candidate.candidate_id, candidate.revision
                            )
                        })
                        .unwrap_or_default();
                    println!(
                        "{}\t{}\tplan={}\tstateRevision={}\tupdated={}{}{}{}",
                        run.run_id,
                        graph_status_label(run.status),
                        run.active_plan_revision,
                        run.state_revision,
                        format_ts(run.updated_at_ts),
                        template,
                        candidate_test,
                        suspension,
                    );
                }
            }
        }
        GraphCommands::Inspect {
            run_id,
            event_limit,
        } => {
            ensure_limit("graph event limit", event_limit, MAX_GRAPH_EVENT_LIMIT)?;
            let stored_run = engine
                .store()
                .get_run(&run_id)?
                .ok_or_else(|| anyhow::anyhow!("unknown graph run: {run_id}"))?;
            let plans = engine
                .store()
                .list_plans(&run_id)?
                .into_iter()
                .map(|stored| {
                    json!({
                        "storageRevision": stored.revision,
                        "value": stored.value,
                    })
                })
                .collect::<Vec<_>>();
            let node_executions = engine
                .store()
                .list_node_executions(&run_id)?
                .into_iter()
                .map(|stored| {
                    json!({
                        "storageRevision": stored.revision,
                        "value": stored.value,
                    })
                })
                .collect::<Vec<_>>();
            let effects = engine
                .store()
                .list_effects(&run_id)?
                .into_iter()
                .map(|stored| {
                    json!({
                        "storageRevision": stored.revision,
                        "value": stored.value,
                    })
                })
                .collect::<Vec<_>>();
            let event_limit_u64 =
                u64::try_from(event_limit).context("graph event limit does not fit u64")?;
            let after_sequence =
                if event_limit > 0 && stored_run.value.next_event_seq > event_limit_u64 {
                    Some(
                        stored_run
                            .value
                            .next_event_seq
                            .saturating_sub(event_limit_u64)
                            .saturating_sub(1),
                    )
                } else {
                    None
                };
            let events = engine
                .store()
                .list_events(&run_id, after_sequence, event_limit)?
                .into_iter()
                .map(|stored| {
                    json!({
                        "storageRevision": stored.revision,
                        "value": stored.value,
                    })
                })
                .collect::<Vec<_>>();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "run": {
                        "storageRevision": stored_run.revision,
                        "value": stored_run.value,
                    },
                    "plans": plans,
                    "nodeExecutions": node_executions,
                    "effects": effects,
                    "events": events,
                }))?
            );
        }
        GraphCommands::Cancel { run_id } => {
            let run = runtime.cancel_graph_operator_run(run_id).await?;
            print_graph_run_status(&run)?;
        }
        GraphCommands::Suspend { run_id, reason } => {
            let reason = parse_json_argument("suspension reason", &reason)?;
            let run = runtime.suspend_graph_operator_run(run_id, reason).await?;
            print_graph_run_status(&run)?;
        }
        GraphCommands::Resume { run_id } => {
            let run = runtime.resume_graph_operator_run(run_id).await?;
            print_graph_run_status(&run)?;
        }
        GraphCommands::Approve {
            run_id,
            reject,
            payload,
        } => {
            let payload = parse_json_argument("approval payload", &payload)?;
            let run = runtime
                .resolve_graph_approval_operator_run(run_id, !reject, payload)
                .await?;
            print_graph_run_status(&run)?;
        }
        GraphCommands::Effect { run_id, resolution } => {
            let resolution = match resolution {
                EffectCommands::Committed {
                    output,
                    external_receipt_id,
                } => EffectResolution::Committed {
                    output: parse_json_argument("effect output", &output)?,
                    external_receipt_id,
                },
                EffectCommands::NotCommitted { retry } => EffectResolution::NotCommitted { retry },
            };
            let run = runtime
                .resolve_graph_effect_operator_run(run_id, resolution)
                .await?;
            print_graph_run_status(&run)?;
        }
    }
    Ok(())
}

async fn run_candidate_command(
    engine: &GraphEngine,
    manager: &TemplateManager,
    subcommand: CandidateCommands,
) -> Result<()> {
    match subcommand {
        CandidateCommands::Create {
            candidate_id,
            run,
            intent,
            parameters,
            input_schema,
            state_schema,
            output_schema,
            permissions,
            tool_schema_hashes,
        } => {
            ensure_collection("parameterization", &parameters)?;
            ensure_total_argument_bytes("parameterizations", &parameters)?;
            ensure_collection("permission", &permissions)?;
            ensure_collection("tool schema hash", &tool_schema_hashes)?;
            let mut request =
                DraftCandidateRequest::new(candidate_id, run, intent, current_timestamp_ms());
            request.parameterizations = parameters
                .iter()
                .enumerate()
                .map(|(index, raw)| parse_parameterization(index, raw))
                .collect::<Result<Vec<_>>>()?;
            if let Some(schema) = input_schema {
                request.input_schema = parse_json_argument("input schema", &schema)?;
            }
            if let Some(schema) = state_schema {
                request.state_schema = parse_json_argument("state schema", &schema)?;
            }
            if let Some(schema) = output_schema {
                request.output_schema = parse_json_argument("output schema", &schema)?;
            }
            request.required_permissions = nonempty_unique_values("permission", permissions)?;
            request.tool_schema_hashes = parse_tool_schema_hashes(tool_schema_hashes)?;

            let candidate = manager.create_draft_from_successful_run(request)?;
            println!(
                "candidate {} status {} revision {}",
                candidate.value.candidate_id,
                candidate_status_label(candidate.value.status),
                candidate.revision,
            );
        }
        CandidateCommands::List { limit } => {
            ensure_limit("candidate list limit", limit, MAX_GRAPH_LIST_LIMIT)?;
            let candidates = engine.store().list_candidates(limit)?;
            if candidates.is_empty() {
                println!("No workflow candidates recorded.");
            } else {
                for candidate in candidates {
                    println!(
                        "{}\t{}\trevision={}\torigins={}\tupdated={}",
                        candidate.value.candidate_id,
                        candidate_status_label(candidate.value.status),
                        candidate.revision,
                        candidate.value.origin_run_ids.len(),
                        format_ts(candidate.value.updated_at_ts),
                    );
                }
            }
        }
        CandidateCommands::TestRun {
            candidate_id,
            inputs,
            thread,
        } => {
            let inputs = parse_json_object_argument("inputs", &inputs)?;
            let prepared = manager.prepare_candidate_test_run(&candidate_id, &inputs)?;
            let thread_id = thread.unwrap_or_else(|| {
                format!("workflow:candidate:{candidate_id}:{}", uuid::Uuid::new_v4())
            });
            let mut request = GraphRunRequest::new(thread_id, prepared.graph, inputs);
            request.candidate_test = Some(prepared.provenance);
            let run = engine.run(request).await?;
            print_graph_run_status(&run)?;
        }
        CandidateCommands::Validate {
            candidate_id,
            revision,
            tested_runs,
        } => {
            require_existing_revision("candidate", revision)?;
            ensure_collection("tested run", &tested_runs)?;
            let candidate = manager.validate_candidate(
                &candidate_id,
                revision,
                nonempty_unique_values("tested run", tested_runs)?,
                current_timestamp_ms(),
            )?;
            println!(
                "candidate {} status {} revision {}",
                candidate.value.candidate_id,
                candidate_status_label(candidate.value.status),
                candidate.revision,
            );
            if let Some(report) = candidate.value.validation_reports.last() {
                for diagnostic in &report.diagnostics {
                    eprintln!("validation: {diagnostic}");
                }
            }
        }
        CandidateCommands::Promote {
            candidate_id,
            revision,
            template,
            name,
            description,
        } => {
            require_existing_revision("candidate", revision)?;
            let promoted = manager.promote_candidate(PromotionRequest {
                candidate_id,
                expected_candidate_revision: revision,
                template_id: template,
                name,
                description,
                now_ts: current_timestamp_ms(),
            })?;
            println!(
                "promoted candidate {} as {}@{}; active alias unchanged",
                promoted.candidate.value.candidate_id,
                promoted.version.value.template_id,
                promoted.version.value.version,
            );
            println!(
                "candidate revision {} template storage revision {}",
                promoted.candidate.revision, promoted.version.revision,
            );
        }
    }
    Ok(())
}

async fn run_template_command(
    engine: &GraphEngine,
    manager: &TemplateManager,
    subcommand: TemplateCommands,
) -> Result<()> {
    match subcommand {
        TemplateCommands::List { template_id, limit } => {
            ensure_limit("template list limit", limit, MAX_GRAPH_LIST_LIMIT)?;
            match template_id {
                Some(template_id) => {
                    let alias = engine.store().get_alias(&template_id)?;
                    let versions = engine.store().list_template_versions(&template_id)?;
                    if alias.is_none() && versions.is_empty() {
                        println!("No template recorded with ID '{template_id}'.");
                    }
                    if let Some(alias) = alias {
                        print_template_alias(&alias.value, alias.revision);
                    }
                    for version in versions.into_iter().take(limit) {
                        print_template_version(&version.value);
                    }
                }
                None => {
                    let aliases = engine.store().list_aliases()?;
                    let versions = engine.store().list_all_template_versions(limit)?;
                    if aliases.is_empty() && versions.is_empty() {
                        println!("No workflow templates recorded.");
                    } else {
                        for alias in aliases.into_iter().take(limit) {
                            print_template_alias(&alias.value, alias.revision);
                        }
                        for version in versions {
                            print_template_version(&version.value);
                        }
                    }
                }
            }
        }
        TemplateCommands::Activate {
            template_id,
            version,
            revision,
        } => {
            let alias = manager.set_active_alias(
                &template_id,
                version,
                revision,
                current_timestamp_ms(),
            )?;
            print_template_alias(&alias.value, alias.revision);
        }
        TemplateCommands::Rollback {
            template_id,
            version,
            revision,
        } => {
            require_existing_revision("template alias", revision)?;
            let alias =
                manager.rollback_alias(&template_id, version, revision, current_timestamp_ms())?;
            print_template_alias(&alias.value, alias.revision);
        }
        TemplateCommands::Disable {
            template_id,
            revision,
        } => {
            require_existing_revision("template alias", revision)?;
            let alias =
                manager.disable_active_alias(&template_id, revision, current_timestamp_ms())?;
            print_template_alias(&alias.value, alias.revision);
        }
        TemplateCommands::Run {
            template_id,
            active,
            version,
            inputs,
            thread,
        } => {
            let selector = if active {
                TemplateSelector::Active
            } else {
                TemplateSelector::Version(version.ok_or_else(|| {
                    anyhow::anyhow!("template run requires --active or --version")
                })?)
            };
            let inputs = parse_json_object_argument("inputs", &inputs)?;
            let template = manager.resolve(&template_id, selector)?;
            validate_template_inputs(&template.value.input_schema, &inputs)?;
            let version = template.value.version;
            let thread_id = thread.unwrap_or_else(|| {
                format!("workflow:template:{template_id}:{}", uuid::Uuid::new_v4())
            });
            let run = engine
                .run(GraphRunRequest {
                    context: Default::default(),
                    run_id: None,
                    thread_id,
                    parent_run_id: None,
                    parent_execution_id: None,
                    template: Some(TemplateRef {
                        template_id,
                        version,
                    }),
                    candidate_test: None,
                    graph: template.value.graph,
                    inputs,
                })
                .await?;
            print_graph_run_status(&run)?;
        }
    }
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

fn validate_template_inputs(schema: &Value, inputs: &Value) -> Result<()> {
    let validator = jsonschema::Validator::new(schema)
        .map_err(|error| anyhow::anyhow!("template has invalid input schema: {error}"))?;
    validator
        .validate(inputs)
        .map_err(|error| anyhow::anyhow!("template inputs failed validation: {error}"))
}

fn print_graph_run_status(run: &GraphRun) -> Result<()> {
    println!(
        "graph run {} status {}",
        run.run_id,
        graph_status_label(run.status)
    );
    if let Some(template) = &run.template {
        println!("template {}@{}", template.template_id, template.version);
    }
    if let Some(candidate) = &run.candidate_test {
        println!(
            "candidate test {} revision {} content {}",
            candidate.candidate_id, candidate.revision, candidate.content_hash
        );
    }
    if let Some(suspension) = &run.suspension {
        println!(
            "suspension {} at node {}",
            serialized_enum_label(suspension.reason),
            suspension.node_id,
        );
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"payload": suspension.payload}))?
        );
    }
    if let Some(error) = &run.error {
        eprintln!("run error: {error}");
    }
    if run.status == GraphRunStatus::Completed {
        println!("{}", serde_json::to_string_pretty(&run.state)?);
    }
    Ok(())
}

fn print_template_alias(alias: &TemplateAlias, storage_revision: u64) {
    let active = alias
        .active_version
        .map(|version| version.to_string())
        .unwrap_or_else(|| "none".to_string());
    let disabled = alias
        .disabled_versions
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "{}\tactive={}\trevision={}\tdisabled=[{}]",
        alias.template_id, active, storage_revision, disabled,
    );
}

fn print_template_version(version: &WorkflowTemplateVersion) {
    println!(
        "{}@{}\t{}\torigin={}\tpublished={}",
        version.template_id,
        version.version,
        version.name,
        version.origin_candidate_id,
        format_ts(version.published_at_ts),
    );
}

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

fn candidate_status_label(status: TemplateCandidateStatus) -> &'static str {
    match status {
        TemplateCandidateStatus::Draft => "draft",
        TemplateCandidateStatus::Validated => "validated",
        TemplateCandidateStatus::Rejected => "rejected",
        TemplateCandidateStatus::Promoted => "promoted",
    }
}

fn serialized_enum_label<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(ToString::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

fn current_timestamp_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

async fn run_mcp(subcommand: McpCommands) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    let runtime = ChatRuntime::start(&paths).await?;

    match subcommand {
        McpCommands::Status => {
            let statuses = runtime.mcp_manager.get_statuses().await;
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
    paths.bootstrap_directories()?;
    let runtime = ChatRuntime::start(&paths).await?;

    match subcommand {
        SkillsCommands::List => {
            if runtime.skills.is_empty() {
                println!("No skills loaded.");
            } else {
                for skill in runtime.skills.iter() {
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
    let config = miumiu::runtime::config::load_plugins_config(&paths)?;
    let config_dir = std::path::Path::new(&paths.config)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let report = miumiu::plugins::inspect_plugin_paths(
        &config.paths,
        config_dir,
        std::path::Path::new(&paths.plugins_data_dir),
    );

    match subcommand {
        PluginsCommands::List => {
            if report.plugins.is_empty() {
                println!("No Agent Plugins loaded.");
            } else {
                for plugin in &report.plugins {
                    println!(
                        "{}\t{}\t{}\t{} skill(s)\t{} MCP server(s)",
                        terminal_safe(&plugin.instance_id),
                        terminal_safe(&plugin.name),
                        terminal_safe(plugin.version.as_deref().unwrap_or("unversioned")),
                        plugin.skill_ids.len(),
                        plugin.mcp_server_ids.len(),
                    );
                }
            }

            if !report.diagnostics.is_empty() {
                eprintln!("Agent Plugin diagnostics:");
                for diagnostic in &report.diagnostics {
                    let plugin = terminal_safe(diagnostic.plugin.as_deref().unwrap_or("unknown"));
                    let path = redact_plugin_data(&diagnostic.path, &paths.plugins_data_dir);
                    let error = redact_plugin_data(&diagnostic.error, &paths.plugins_data_dir);
                    eprintln!(
                        "{}\t{}\t{}\t{}",
                        plugin,
                        terminal_safe(&diagnostic.component),
                        terminal_safe(&path),
                        terminal_safe(&error)
                    );
                }
            }
        }
    }
    Ok(())
}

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
    paths.bootstrap_directories()?;

    match subcommand {
        CatalogCommands::Show { provider } => {
            let entries = miumiu::llm::catalog::load_catalog(&paths)?;
            let filter = provider
                .as_deref()
                .and_then(miumiu::llm::types::ProviderId::from_route_name);
            let visible: Vec<_> = entries
                .iter()
                .filter(|m| filter.is_none_or(|p| m.provider == p))
                .collect();
            if visible.is_empty() {
                println!(
                    "No catalog entries{}.",
                    match &provider {
                        Some(p) => format!(" for provider '{p}'"),
                        None => String::new(),
                    }
                );
                return Ok(());
            }
            // Counts per provider header.
            let mut counts: std::collections::BTreeMap<&'static str, usize> = Default::default();
            for m in &visible {
                *counts.entry(m.provider.as_route_name()).or_default() += 1;
            }
            let total: usize = counts.values().sum();
            println!("catalog: {total} entries");
            for (p, n) in &counts {
                println!("  {p:18}  {n:3}");
            }
            println!();
            for m in &visible {
                let modalities: String = m
                    .capabilities
                    .modalities
                    .input
                    .iter()
                    .map(|m| m.badge())
                    .collect();
                println!(
                    "  [{:13}] {:36}  ctx={:>7}  out={:>6}  in=[{}]  {}{}{}",
                    m.provider.as_route_name(),
                    m.id,
                    m.limit.context,
                    m.limit.output,
                    modalities,
                    if m.capabilities.tools { "tool " } else { "" },
                    if m.capabilities.reasoning { "R " } else { "" },
                    if m.capabilities.attachment {
                        "attach "
                    } else {
                        ""
                    },
                );
            }
        }
        CatalogCommands::Refresh => {
            println!("Fetching models.dev...");
            let summary = miumiu::llm::catalog::refresh::refresh(&paths).await?;
            println!("Wrote {} entries to {}", summary.total, paths.catalog);
            if !summary.added.is_empty() {
                println!("+ added ({}):", summary.added.len());
                for k in &summary.added {
                    println!("    + {k}");
                }
            }
            if !summary.updated.is_empty() {
                println!("~ updated ({}):", summary.updated.len());
                for k in &summary.updated {
                    println!("    ~ {k}");
                }
            }
            if !summary.removed.is_empty() {
                println!("- removed ({}):", summary.removed.len());
                for k in &summary.removed {
                    println!("    - {k}");
                }
            }
            if summary.added.is_empty() && summary.updated.is_empty() && summary.removed.is_empty()
            {
                println!("(no changes — catalog already up to date)");
            }
        }
        CatalogCommands::Reset => {
            miumiu::llm::catalog::refresh::reset(&paths)?;
            println!("Catalog restored from bundled default at {}", paths.catalog);
        }
        CatalogCommands::Diff => {
            println!("Fetching models.dev...");
            let raw = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()?
                .get("https://models.dev/api.json")
                .send()
                .await?
                .json::<serde_json::Value>()
                .await?;
            let next = miumiu::llm::catalog::refresh::transform(&raw)?;
            // Diff without writing: compare against current file.
            let prev: Vec<miumiu::llm::types::ModelInfo> = if std::path::Path::new(&paths.catalog)
                .exists()
            {
                serde_json::from_str(&std::fs::read_to_string(&paths.catalog)?).unwrap_or_default()
            } else {
                Vec::new()
            };
            let prev_keys: std::collections::BTreeSet<String> = prev
                .iter()
                .map(|m| format!("{}/{}", m.provider, m.id))
                .collect();
            let next_keys: std::collections::BTreeSet<String> = next
                .iter()
                .map(|m| format!("{}/{}", m.provider, m.id))
                .collect();
            let added: Vec<_> = next_keys.difference(&prev_keys).cloned().collect();
            let removed: Vec<_> = prev_keys.difference(&next_keys).cloned().collect();
            if added.is_empty() && removed.is_empty() {
                println!("(no structural changes — catalog already up to date)");
            } else {
                for k in &added {
                    println!("+ {k}");
                }
                for k in &removed {
                    println!("- {k}");
                }
                println!(
                    "\nWould add {} and remove {}. Run `miumiu catalog refresh` to apply.",
                    added.len(),
                    removed.len(),
                );
            }
        }
    }

    Ok(())
}

async fn run_log(subcommand: LogCommands) -> Result<()> {
    let paths = resolve_paths();
    let store = RuntimeStore::open(&paths.runtime_store_dir)?;

    match subcommand {
        LogCommands::Turns { limit } => {
            let turns = store.list_recent_turns(limit).await?;
            if turns.is_empty() {
                println!("No chat turns recorded yet.");
                return Ok(());
            }
            println!(
                "{:<40} {:<12} {:<10} STARTED",
                "TURN ID", "STATUS", "SESSION"
            );
            println!("{}", "-".repeat(90));
            for turn in &turns {
                let started = format_ts(turn.started_at_ts);
                let session = short_id(&turn.session_id);
                let status = match &turn.error {
                    Some(e) => format!("{} ({})", turn.status, truncate(e, 40)),
                    None => turn.status.clone(),
                };
                println!(
                    "{:<40} {:<12} {:<10} {}",
                    short_id(&turn.turn_id),
                    status,
                    session,
                    started,
                );
            }
        }
        LogCommands::Tools { limit } => {
            let calls = store.list_recent_tool_calls(limit).await?;
            if calls.is_empty() {
                println!("No tool calls recorded yet.");
                return Ok(());
            }
            println!("{:<30} {:<10} WHEN", "TOOL", "STATUS");
            println!("{}", "-".repeat(70));
            for call in &calls {
                let when = format_ts(call.started_at_ts);
                let status = match &call.error {
                    Some(e) => format!("{} ({})", call.status, truncate(e, 30)),
                    None => call.status.clone(),
                };
                println!("{:<30} {:<10} {}", call.tool_name, status, when);
                if let Some(args) = &call.arguments_json {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args) {
                        println!("  args: {}", truncate(&parsed.to_string(), 100));
                    }
                }
            }
        }
    }

    Ok(())
}

fn format_ts(ts: u64) -> String {
    let secs = ts as i64 / 1000;
    let dt = chrono::DateTime::from_timestamp(secs, 0);
    match dt {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => format!("{}ms ago", ts),
    }
}

fn short_id(id: &str) -> String {
    if id.len() <= 12 {
        id.to_string()
    } else {
        format!("{}…", &id[..10])
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

fn resolve_paths() -> RuntimePaths {
    RuntimePaths::resolve(&RuntimePaths::default_root())
}

fn is_exit_command(input: &str) -> bool {
    matches!(input, "/quit" | "/exit")
}

async fn print_agent_output(
    subscriber: &mut tokio::sync::broadcast::Receiver<AgentEvent>,
) -> Result<()> {
    loop {
        let event = match tokio::time::timeout(Duration::from_secs(120), subscriber.recv()).await {
            Ok(Ok(event)) => event,
            _ => break,
        };

        match event {
            AgentEvent::TextDelta { delta } => {
                print!("{delta}");
                io::stdout().flush()?;
            }
            AgentEvent::Done { .. } => {
                println!("\n");
                break;
            }
            AgentEvent::Error { message } => {
                eprintln!("error: {message}");
                break;
            }
            AgentEvent::ToolStart { .. }
            | AgentEvent::ToolEnd { .. }
            | AgentEvent::Reasoning { .. }
            | AgentEvent::TurnStart { .. } => {}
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

        assert!(matches!(
            target,
            MemoryOperatorTarget::Daemon {
                port: 43141,
                auth_token: Some(token),
                memory_operator_capability,
            } if token == "local-secret" && memory_operator_capability == installed_capability
        ));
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
