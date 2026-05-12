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
    format_help, parse_args_help, Cli, Commands, EvolutionCommands, McpCommands, ServiceCommands,
    SkillsCommands, WorkflowCommands,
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
        Commands::Help => {
            print!("{}", format_help());
            Ok(())
        }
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
            AgentEvent::ToolStart { .. } | AgentEvent::ToolEnd { .. } => {}
        }
    }

    Ok(())
}
