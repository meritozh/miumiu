
#[tokio::main]
async fn main() {
    let cli = match miumiu::transport::cli::parse_args_help() {
        Some(c) => c,
        None => return,
    };

    if let Err(e) = run(cli).await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

async fn run(cli: miumiu::transport::cli::Cli) -> anyhow::Result<()> {
    use miumiu::transport::cli::Commands;

    match cli.command {
        Commands::Chat => {
            let paths =
                miumiu::memory::paths::RuntimePaths::resolve(
                    &miumiu::memory::paths::RuntimePaths::default_root(),
                );
            paths.bootstrap_directories()?;

            let runtime =
                miumiu::runtime::chat_runtime::ChatRuntime::start(&paths).await?;

            let session = miumiu::transport::session::SessionManager::new();
            let session_id = session.session_id().to_string();
            println!("miumiu chat — session {session_id}");
            println!("Type your message and press Enter. Ctrl+C to exit.\n");

            let stdin = std::io::stdin();
            loop {
                print!("you> ");
                use std::io::Write;
                std::io::stdout().flush()?;

                let mut input = String::new();
                stdin.read_line(&mut input)?;
                let input = input.trim();
                if input.is_empty() {
                    continue;
                }
                if input == "/quit" || input == "/exit" {
                    break;
                }

                let prefix = miumiu::runtime::memory_context::build_memory_prefix(
                    &runtime.store, input,
                ).await;

                let enriched = if prefix.is_empty() {
                    input.to_string()
                } else {
                    format!("{prefix}\n\n{input}")
                };

                let mut subscriber = runtime.agent.subscribe();
                runtime.run_turn(&enriched).await?;

                
                loop {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(120),
                        subscriber.recv(),
                    )
                    .await
                    {
                        Ok(Ok(event)) => match event {
                            miumiu::agent::types::AgentEvent::TextDelta { delta } => {
                                print!("{delta}");
                                std::io::stdout().flush()?;
                            }
                            miumiu::agent::types::AgentEvent::Done { .. } => {
                                println!("\n");
                                break;
                            }
                            miumiu::agent::types::AgentEvent::Error { message } => {
                                eprintln!("error: {message}");
                                break;
                            }
                            _ => {}
                        },
                        _ => break,
                    }
                }

                let _ = miumiu::runtime::memory_writeback::run_writeback(
                    &runtime.store, input, &session_id,
                ).await;
            }
        }
        Commands::Service { subcommand } => {
            let paths = miumiu::memory::paths::RuntimePaths::resolve(
                &miumiu::memory::paths::RuntimePaths::default_root(),
            );
            match subcommand {
                miumiu::transport::cli::ServiceCommands::Status => {
                    let status = miumiu::daemon::service::service_status(&paths);
                    if status.running {
                        println!("running (pid: {})", status.pid.unwrap());
                    } else {
                        println!("not running");
                    }
                }
                miumiu::transport::cli::ServiceCommands::Start { foreground } => {
                    if foreground.is_some() {
                        let (tx, rx) = tokio::sync::watch::channel(false);
                        let _paths_clone = paths.clone();

                        tokio::spawn(async move {
                            tokio::signal::ctrl_c()
                                .await
                                .unwrap_or_default();
                            let _ = tx.send(true);
                        });

                        miumiu::daemon::r#loop::run_daemon_loop(paths, rx).await?;
                    } else {
                        let result = miumiu::daemon::service::service_start(&paths);
                        if result.started {
                            println!("started (pid: {})", result.pid.unwrap());
                        } else {
                            println!("not started: {}", result.reason.unwrap_or_default());
                        }
                    }
                }
                miumiu::transport::cli::ServiceCommands::Stop => {
                    let result = miumiu::daemon::service::service_stop(&paths).await;
                    if result.stopped {
                        println!("stopped (pid: {})", result.pid.unwrap());
                    } else {
                        println!("not stopped: {}", result.reason.unwrap_or_default());
                    }
                }
            }
        }
        Commands::Config => {
            let paths = miumiu::memory::paths::RuntimePaths::resolve(
                &miumiu::memory::paths::RuntimePaths::default_root(),
            );
            println!("config: {}", paths.config);
            println!("root: {}", paths.root);
            if std::path::Path::new(&paths.config).exists() {
                match std::fs::read_to_string(&paths.config) {
                    Ok(contents) => println!("\n{contents}"),
                    Err(e) => eprintln!("cannot read config: {e}"),
                }
            } else {
                println!("\n(config file does not exist yet)");
            }
        }
        Commands::Evolution { subcommand } => match subcommand {
            miumiu::transport::cli::EvolutionCommands::History => {
                let paths = miumiu::memory::paths::RuntimePaths::resolve(
                    &miumiu::memory::paths::RuntimePaths::default_root(),
                );
                let db = miumiu::memory::db::Database::open(&paths.memory_db).await?;
                let store = miumiu::memory::store::MemoryStore::new(db);
                let actions = store.get_recent_evolution_actions(20).await?;
                if actions.is_empty() {
                    println!("No evolution actions recorded.");
                } else {
                    for action in &actions {
                    println!(
                        "[{}] {} — {}",
                        action.action_id,
                        action.action_type.to_string(),
                        &action.detail_json,
                    );
                    }
                }
            }
        },
        Commands::Help => {
            print!("{}", miumiu::transport::cli::format_help());
        }
    }
    Ok(())
}
