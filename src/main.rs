use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use miumiu::agent::types::AgentEvent;
use miumiu::daemon::{r#loop, service};
use miumiu::memory::db::Database;
use miumiu::memory::paths::RuntimePaths;
use miumiu::memory::store::MemoryStore;
use miumiu::runtime::chat_runtime::ChatRuntime;
use miumiu::runtime::{memory_context, memory_writeback};
use miumiu::transport::cli::{
    parse_args_help, CatalogCommands, Cli, Commands, EvolutionCommands, LogCommands, McpCommands,
    ServiceCommands, SkillsCommands, WorkflowCommands,
};
use miumiu::transport::session::SessionManager;
use tokio::io::{AsyncBufReadExt, BufReader};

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
        Commands::Workflow { subcommand } => run_workflow(subcommand).await,
        Commands::Mcp { subcommand } => run_mcp(subcommand).await,
        Commands::Skills { subcommand } => run_skills(subcommand).await,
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
    let session = SessionManager::new();
    let session_id = session.session_id().to_string();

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

        let prefix = memory_context::build_memory_prefix(
            &runtime.store,
            input,
            Some(&runtime.embedding_service),
        )
        .await;
        let enriched = enrich_input(&prefix, input);

        let mut subscriber = runtime.agent.subscribe();
        runtime.run_turn(&enriched).await?;
        print_agent_output(&mut subscriber).await?;

        let _ = memory_writeback::run_writeback(
            &runtime.store,
            input,
            &session_id,
            Some(&runtime.embedding_service),
            Some(&runtime.router),
        )
        .await;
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
            let db = Database::open(&paths.memory_db).await?;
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
            let db = Database::open(&paths.memory_db).await?;
            let store = MemoryStore::new(Arc::new(db));
            let result = miumiu::memory::dream_cycle::run_dream_cycle(&store, batch_size).await?;
            println!(
                "Dream cycle complete: {} processed, {} merged, {} promoted, {} downgraded, {} pruned, {} tier changes",
                result.processed,
                result.merged,
                result.promoted,
                result.downgraded,
                result.pruned,
                result.tier_changes
            );
        }
    }

    Ok(())
}

async fn run_workflow(subcommand: WorkflowCommands) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    let runtime = ChatRuntime::start(&paths).await?;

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
                "workflow {} completed run {} ({})",
                run.workflow_id, run.run_id, run.status
            );
            if let Some(output) = run.output {
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
        }
    }

    Ok(())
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
    let db = Database::open(&paths.memory_db).await?;
    let store = MemoryStore::new(Arc::new(db));

    match subcommand {
        LogCommands::Turns { limit } => {
            let turns = store.list_recent_turns(limit).await?;
            if turns.is_empty() {
                println!("No chat turns recorded yet.");
                return Ok(());
            }
            println!(
                "{:<40} {:<12} {:<10} {}",
                "TURN ID", "STATUS", "SESSION", "STARTED"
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
            println!("{:<30} {:<10} {}", "TOOL", "STATUS", "WHEN");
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

fn enrich_input(prefix: &str, input: &str) -> String {
    match prefix.is_empty() {
        true => input.to_string(),
        false => format!("{prefix}\n\n{input}"),
    }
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
