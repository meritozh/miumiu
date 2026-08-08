use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use miumiu::agent::types::AgentEvent;
use miumiu::daemon::{r#loop, service};
use miumiu::memory::paths::RuntimePaths;
use miumiu::memory::store::MemoryStore;
use miumiu::runtime::chat_runtime::ChatRuntime;
use miumiu::runtime::graph::model::{
    GraphRun, GraphRunStatus, TemplateAlias, TemplateCandidateStatus, TemplateRef,
    WorkflowTemplateVersion,
};
use miumiu::runtime::graph::{
    DraftCandidateRequest, EffectResolution, GraphEngine, GraphRunRequest, InputParameterization,
    PromotionRequest, TemplateManager, TemplateSelector,
};
use miumiu::transport::cli::{
    parse_args_help, CandidateCommands, CatalogCommands, Cli, Commands, EffectCommands,
    EvolutionCommands, GraphCommands, LogCommands, McpCommands, MemoryCommands, PluginsCommands,
    ServiceCommands, SkillsCommands, TemplateCommands, WorkflowCommands,
};
use mmdb::{ClientRegistry, Database};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

const MAX_WORKFLOW_JSON_ARGUMENT_BYTES: usize = 256 * 1024;
const MAX_WORKFLOW_COLLECTION_ITEMS: usize = 128;
const MAX_GRAPH_LIST_LIMIT: usize = 1_000;
const MAX_GRAPH_EVENT_LIMIT: usize = 10_000;

#[tokio::main]
async fn main() {
    let cli = match parse_args_help() {
        Some(cli) => cli,
        None => return,
    };

    if let Err(error) = run(cli).await {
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
        Commands::Service { subcommand } => run_service(subcommand).await,
        Commands::Config => run_config(),
        Commands::Evolution { subcommand } => run_evolution(subcommand).await,
        Commands::Memory { subcommand } => run_memory(subcommand).await,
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

async fn run_evolution(subcommand: EvolutionCommands) -> Result<()> {
    match subcommand {
        EvolutionCommands::History => {
            let paths = resolve_paths();
            let db = Database::open(&paths.store_dir)?;
            let store = MemoryStore::new(Arc::new(db));
            let actions = store.get_recent_evolution_actions(20).await?;

            if actions.is_empty() {
                println!("No evolution actions recorded.");
                return Ok(());
            }

            for action in &actions {
                println!(
                    "[{}] {} — {}",
                    action.action_id, action.action_type, action.detail_json,
                );
            }
        }
        EvolutionCommands::Dream { batch_size } => {
            let paths = resolve_paths();
            paths.bootstrap_directories()?;
            let runtime = ChatRuntime::start(&paths).await?;
            let mut profile = runtime.store.db().memory_profile()?;
            if let (Some(dreamer), Some(batch_size)) = (profile.dreamer.as_mut(), batch_size) {
                dreamer.max_nodes = batch_size;
            }
            runtime.store.db().set_memory_profile(
                profile,
                mmdb::AuditContext {
                    actor: Some("miumiu-cli".to_string()),
                    ..Default::default()
                },
            )?;
            let result = runtime
                .store
                .maintain(
                    mmdb::MaintenanceTrigger::Manual,
                    mmdb::AuditContext {
                        actor: Some("miumiu-cli".to_string()),
                        ..Default::default()
                    },
                )
                .await?;
            match result {
                Some(run) => println!(
                    "Dream cycle complete: {} sources, {} memories created",
                    run.source_ids.len(),
                    run.created_ids.len()
                ),
                None => println!("Dream cycle complete: no pending memories"),
            }
            runtime.shutdown(Duration::from_secs(10)).await?;
        }
    }

    Ok(())
}

async fn run_memory(subcommand: MemoryCommands) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    let store = open_memory_cli_store(&paths).await?;

    match subcommand {
        MemoryCommands::Search { query, limit } => {
            let batch = store.recall_memories(&query, limit, None).await?;
            if batch.memories.is_empty() {
                println!("No matching memories found.");
                return Ok(());
            }
            for memory in batch.memories {
                let text = memory
                    .summary
                    .as_deref()
                    .filter(|summary| !summary.trim().is_empty())
                    .unwrap_or(&memory.content)
                    .replace('\n', " ");
                println!(
                    "{} [{} · {} · {:.4}] {}",
                    memory.memory_id, memory.tier, memory.source, memory.score, text
                );
            }
        }
        MemoryCommands::Forget { id } => {
            let outcome = store
                .forget_memory(
                    &id,
                    &miumiu::memory::semantic::MemoryOperationContext {
                        actor: Some("miumiu-cli".to_string()),
                        reason: Some("user_forget".to_string()),
                        ..Default::default()
                    },
                )
                .await?;
            println!(
                "Forgot {} memory node(s) from current recall. Historical audit evidence is retained.",
                outcome.affected_ids.len()
            );
        }
        MemoryCommands::Maintain => {
            let projections = store
                .backfill_embedding_client(miumiu::memory::embeddings::CLIENT_ID)
                .await?;
            let report = store
                .apply_retention(
                    chrono::Utc::now().timestamp_millis(),
                    &miumiu::memory::semantic::RetentionPolicy::default(),
                    &miumiu::memory::semantic::MemoryOperationContext {
                        actor: Some("miumiu-cli".to_string()),
                        reason: Some("manual_retention".to_string()),
                        ..Default::default()
                    },
                )
                .await?;
            println!(
                "Memory maintenance complete: {} embeddings projected, {} projection failures, {} already ready; {} promoted, {} retracted, {} protected over quota.",
                projections.projected,
                projections.failed,
                projections.already_ready,
                report.promoted_ids.len(),
                report.retracted_ids.len(),
                report.protected_overflow
            );
        }
    }
    Ok(())
}

async fn open_memory_cli_store(paths: &RuntimePaths) -> Result<MemoryStore> {
    ensure_memory_cli_database_available(paths)?;
    let config = miumiu::runtime::config::load_memory_runtime_config(paths)?;
    let embedding_service =
        Arc::new(miumiu::memory::embeddings::EmbeddingService::new(config.embeddings).await?);
    let clients = ClientRegistry::new();
    if matches!(
        embedding_service.profile_state(),
        miumiu::memory::embeddings::EmbeddingProfileState::Ready(_)
    ) {
        clients.register_embedding(
            miumiu::memory::embeddings::CLIENT_ID,
            embedding_service.clone(),
        )?;
    }
    let db_path = config.database.path.as_deref().unwrap_or(&paths.store_dir);
    let db = Database::builder(db_path).clients(clients).build()?;
    let mut profile = db.memory_profile()?;
    let profile_changed = miumiu::memory::embeddings::reconcile_owned_profiles(
        &mut profile,
        embedding_service.profile_state(),
    );
    if profile_changed {
        db.set_memory_profile(
            profile,
            mmdb::AuditContext {
                actor: Some("miumiu-cli".to_string()),
                metadata: std::iter::once((
                    "reason".to_string(),
                    "configured_memory_client".to_string(),
                ))
                .collect(),
                ..Default::default()
            },
        )?;
    }
    Ok(MemoryStore::new(Arc::new(db)))
}

fn ensure_memory_cli_database_available(paths: &RuntimePaths) -> Result<()> {
    let status = service::service_status(paths);
    if status.running {
        let owner = status
            .pid
            .map(|pid| format!(" (pid {pid})"))
            .unwrap_or_default();
        anyhow::bail!(
            "the running miumiu service{owner} owns the memory database; use the TUI or HTTP memory API, or stop the service before running this command"
        );
    }
    Ok(())
}

async fn run_workflow(subcommand: WorkflowCommands) -> Result<()> {
    let paths = resolve_paths();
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
    let db = Database::open(&paths.store_dir)?;
    let store = MemoryStore::new(Arc::new(db));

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

    fn test_embedding_profile(id: &str, client_id: &str, model: &str) -> mmdb::EmbeddingProfile {
        mmdb::EmbeddingProfile {
            id: id.to_string(),
            client_id: client_id.to_string(),
            model: model.to_string(),
            model_revision: model.to_string(),
            dimension: 4,
            distance: mmdb::EmbeddingDistance::Cosine,
            supported_content: vec![mmdb::SupportedContent::Text],
            supported_mime_types: Vec::new(),
            weight: 1.0,
        }
    }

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
    fn memory_cli_refuses_to_open_database_owned_by_service() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(&paths.pid_file, std::process::id().to_string()).unwrap();

        let error = ensure_memory_cli_database_available(&paths).unwrap_err();

        assert!(error.to_string().contains("owns the memory database"));
        assert!(error.to_string().contains("stop the service"));
    }

    #[tokio::test]
    async fn memory_cli_uses_configured_database_without_full_runtime_config() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        let configured_path = dir.path().join("configured-mmdb");
        std::fs::write(
            &paths.config,
            serde_json::to_vec(&json!({
                "llm": { "deliberately": "incomplete" },
                "database": { "path": configured_path },
            }))
            .unwrap(),
        )
        .unwrap();

        let store = open_memory_cli_store(&paths).await.unwrap();
        store.write_memory("I prefer tea", "test").await.unwrap();
        drop(store);

        let reopened = Database::open(&configured_path).unwrap();
        assert_eq!(reopened.scan_by_time(0, i64::MAX, 10).unwrap().len(), 1);
        assert!(!std::path::Path::new(&paths.store_dir).exists());
    }

    #[tokio::test]
    async fn memory_cli_removes_stale_miumiu_profile_when_embeddings_are_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        let mut profile = mmdb::MemoryProfile::default();
        profile.embedding_profiles.push(test_embedding_profile(
            "external:model",
            "external_embeddings",
            "external-model",
        ));
        profile.embedding_profiles.push(test_embedding_profile(
            "old:model",
            miumiu::memory::embeddings::CLIENT_ID,
            "old-model",
        ));
        drop(
            Database::builder(&paths.store_dir)
                .profile(profile)
                .build()
                .unwrap(),
        );

        let store = open_memory_cli_store(&paths).await.unwrap();
        let profile = store.db().memory_profile().unwrap();

        assert!(profile
            .embedding_profiles
            .iter()
            .all(|profile| profile.client_id != miumiu::memory::embeddings::CLIENT_ID));
        assert!(profile
            .embedding_profiles
            .iter()
            .any(|profile| profile.id == "external:model"));
    }

    #[tokio::test]
    async fn memory_cli_preserves_miumiu_profile_when_embeddings_are_temporarily_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::to_vec(&json!({
                "embeddings": {
                    "provider": "unsupported-test-provider",
                    "model": "configured-model"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let mut profile = mmdb::MemoryProfile::default();
        let persisted_miumiu = test_embedding_profile(
            "old:model",
            miumiu::memory::embeddings::CLIENT_ID,
            "old-model",
        );
        let persisted_fingerprint = persisted_miumiu.fingerprint();
        profile.embedding_profiles.push(test_embedding_profile(
            "external:model",
            "external_embeddings",
            "external-model",
        ));
        profile.embedding_profiles.push(persisted_miumiu);
        drop(
            Database::builder(&paths.store_dir)
                .profile(profile)
                .build()
                .unwrap(),
        );

        let store = open_memory_cli_store(&paths).await.unwrap();
        let profile = store.db().memory_profile().unwrap();

        assert_eq!(profile.embedding_profiles.len(), 2);
        assert!(profile.embedding_profiles.iter().any(|profile| {
            profile.client_id == miumiu::memory::embeddings::CLIENT_ID
                && profile.fingerprint() == persisted_fingerprint
        }));
        assert!(profile
            .embedding_profiles
            .iter()
            .any(|profile| profile.id == "external:model"));
    }
}
