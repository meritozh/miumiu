use std::io::{self, Write};
use std::path::Path;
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
    parse_args_help, CatalogCommands, Cli, Commands, EvolutionCommands, McpCommands,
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
    match cli.command {
        Commands::Chat { plain } => run_chat(plain).await,
        Commands::Service { subcommand } => run_service(subcommand).await,
        Commands::Config => run_config(),
        Commands::Evolution { subcommand } => run_evolution(subcommand).await,
        Commands::Workflow { subcommand } => run_workflow(subcommand).await,
        Commands::Mcp { subcommand } => run_mcp(subcommand).await,
        Commands::Skills { subcommand } => run_skills(subcommand).await,
        Commands::Catalog { subcommand } => run_catalog(subcommand).await,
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

        let prefix = memory_context::build_memory_prefix(&runtime.store, input).await;
        let enriched = enrich_input(&prefix, input);

        let mut subscriber = runtime.agent.subscribe();
        runtime.run_turn(&enriched).await?;
        print_agent_output(&mut subscriber).await?;

        let _ = memory_writeback::run_writeback(&runtime.store, input, &session_id).await;
    }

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

                tokio::spawn(async move {
                    tokio::signal::ctrl_c().await.unwrap_or_default();
                    let _ = tx.send(true);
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
            let store = MemoryStore::new(db);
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
                println!("No catalog entries{}.", match &provider {
                    Some(p) => format!(" for provider '{p}'"),
                    None => String::new(),
                });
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
                    if m.capabilities.attachment { "attach " } else { "" },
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
            let prev: Vec<miumiu::llm::types::ModelInfo> =
                if std::path::Path::new(&paths.catalog).exists() {
                    serde_json::from_str(&std::fs::read_to_string(&paths.catalog)?)
                        .unwrap_or_default()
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
            | AgentEvent::Reasoning { .. } => {}
        }
    }

    Ok(())
}
