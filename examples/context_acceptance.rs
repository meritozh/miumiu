//! Opt-in, real-provider acceptance runner. All application state and evidence
//! live under an explicitly supplied test root; ordinary tests never call it.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use miumiu::agent::types::AgentEvent;
use miumiu::memory::paths::RuntimePaths;
use miumiu::runtime::chat_runtime::Runtime;
use miumiu::runtime::config::{load_config, LoadConfigResult};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

#[path = "context_acceptance/graph.rs"]
mod graph_quality;

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate an existing configuration without opening a database.
    CheckConfig { path: PathBuf },
    /// Run one real session turn and save its events and durable projection.
    Chat {
        root: PathBuf,
        session: String,
        prompt: PathBuf,
        #[arg(long)]
        compact: bool,
        /// Queue manual checkpoints within this one real model run.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=3))]
        compact_after_tool_turns: u8,
        /// Bound a real-provider run including checkpoint model calls.
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u16).range(1..=900))]
        timeout_seconds: u16,
    },
    /// Use the actual LLM planner and executor for a complete workflow.
    Graph {
        root: PathBuf,
        session: String,
        goal: PathBuf,
        #[arg(long)]
        inputs: Option<PathBuf>,
    },
    /// Reopen a session through the production runtime and export its history.
    Inspect { root: PathBuf, session: String },
    /// Exercise a real planner at a controlled execution boundary.
    GraphExercise {
        root: PathBuf,
        #[arg(value_parser = ["constraints", "evidence", "failure"])]
        scenario: String,
    },
    /// Bind a reviewed local action in this isolated harness (never a model tool).
    BindAction { root: PathBuf, binding: PathBuf },
    /// Validate two independent template runs and a promoted real improvement.
    TemplateExercise { root: PathBuf },
}

fn paths(root: &Path) -> Result<RuntimePaths> {
    anyhow::ensure!(root.is_absolute(), "test root must be absolute");
    let paths = RuntimePaths::resolve(root.to_str().context("non-UTF-8 test root")?);
    anyhow::ensure!(
        Path::new(&paths.config).is_file(),
        "test config.json must already exist"
    );
    paths.bootstrap_directories()?;
    Ok(paths)
}

fn save(root: &Path, name: &str, value: &impl serde::Serialize) -> Result<()> {
    let evidence = root.join("evidence");
    std::fs::create_dir_all(&evidence)?;
    std::fs::write(evidence.join(name), serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

fn stored_values<T: serde::Serialize>(
    rows: Vec<miumiu::runtime::graph::store::Stored<T>>,
) -> Vec<Value> {
    rows.into_iter()
        .map(|row| json!({"revision":row.revision,"value":row.value}))
        .collect()
}

async fn snapshot(runtime: &Runtime, root: &Path, session: &str) -> Result<Value> {
    let mut after = 0;
    let mut headers = Vec::new();
    loop {
        let page = runtime.context().history(session, after, 100).await?;
        if page.entries.is_empty() {
            break;
        }
        after = page
            .entries
            .last()
            .and_then(|h| h.history.as_ref())
            .context("history metadata missing")?
            .sequence;
        headers.extend(page.entries);
        anyhow::ensure!(
            headers.len() <= 100_000,
            "acceptance export exceeded 100000 events"
        );
    }
    let turns = runtime.context().conversation(session).await?;
    let result = json!({"session":session,"history":headers,"turns":turns});
    save(root, &format!("{session}.json"), &result)?;
    Ok(result)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    match args.command {
        Command::CheckConfig { path } => {
            anyhow::ensure!(path.is_file(), "configuration must already exist");
            let mut config_paths = RuntimePaths::resolve(
                path.parent()
                    .context("config parent missing")?
                    .to_str()
                    .context("non-UTF-8 path")?,
            );
            config_paths.config = path.to_string_lossy().into_owned();
            match load_config(&config_paths)? {
                LoadConfigResult::Ok(config) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"routing":config.llm.routing}))?
                    );
                }
                LoadConfigResult::StubWritten { .. } => anyhow::bail!("unexpected config creation"),
            }
        }
        Command::Chat {
            root,
            session,
            prompt,
            compact,
            compact_after_tool_turns,
            timeout_seconds,
        } => {
            let prompt = std::fs::read_to_string(prompt)?;
            let runtime =
                Runtime::start::<miumiu::composition::DefaultBundle>(&paths(&root)?).await?;
            let agent = runtime.create_session(&session).await?;
            if compact {
                anyhow::ensure!(
                    runtime.context().request_compaction(&session).await?,
                    "session has no history to compact"
                );
            }
            let prepared = agent.prepare_turn(&prompt);
            let run_id = prepared.run_id().to_owned();
            let mut events = prepared.subscribe();
            let evidence = root.join("evidence");
            std::fs::create_dir_all(&evidence)?;
            let mut file =
                tokio::fs::File::create(evidence.join(format!("{session}-{run_id}.jsonl"))).await?;
            let recorder_context = runtime.context().clone();
            let recorder_session = session.clone();
            let mut recorder = tokio::spawn(async move {
                let mut requested = 0;
                let mut queued_this_turn = false;
                loop {
                    let event = events
                        .recv()
                        .await
                        .context("acceptance event stream interrupted")?;
                    let mut bytes = serde_json::to_vec(&event)?;
                    bytes.push(b'\n');
                    file.write_all(&bytes).await?;
                    let terminal =
                        matches!(event, AgentEvent::Done { .. } | AgentEvent::Error { .. });
                    if matches!(event, AgentEvent::TurnStart { .. }) {
                        queued_this_turn = false;
                    }
                    if matches!(event, AgentEvent::ToolStart { .. })
                        && !queued_this_turn
                        && requested < compact_after_tool_turns
                    {
                        anyhow::ensure!(
                            recorder_context
                                .request_compaction(&recorder_session)
                                .await?,
                            "active turn has no durable history"
                        );
                        requested += 1;
                        queued_this_turn = true;
                    }
                    match &event {
                        AgentEvent::ToolStart { tool_name, .. } => eprintln!("tool: {tool_name}"),
                        AgentEvent::TurnStart { turn } => eprintln!("model turn: {turn}"),
                        _ => {}
                    }
                    if terminal {
                        file.flush().await?;
                        break;
                    }
                }
                Ok::<_, anyhow::Error>(requested)
            });
            let started = Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(u64::from(timeout_seconds)),
                agent.run_prepared_turn(
                    prepared,
                    vec![miumiu::llm::types::ChatContentPart::text(prompt)],
                ),
            )
            .await;
            let outcome = match outcome {
                Ok(result) => result,
                Err(_) => {
                    agent.agent.abort();
                    Err(anyhow::anyhow!(
                        "acceptance turn exceeded {timeout_seconds} seconds"
                    ))
                }
            };
            let requested_compactions =
                match tokio::time::timeout(Duration::from_secs(5), &mut recorder).await {
                    Ok(result) => result
                        .context("acceptance event recorder task failed")
                        .and_then(|result| result),
                    Err(_) => {
                        recorder.abort();
                        let _ = recorder.await;
                        Err(anyhow::anyhow!(
                            "acceptance event recorder received no terminal event"
                        ))
                    }
                };
            let summary = json!({"session":session,"runId":run_id,"elapsedMs":started.elapsed().as_millis(),"timeoutSeconds":timeout_seconds,"ok":outcome.is_ok() && requested_compactions.is_ok(),"error":outcome.as_ref().err().map(ToString::to_string).or_else(||requested_compactions.as_ref().err().map(ToString::to_string)),"eventRecorderError":requested_compactions.as_ref().err().map(ToString::to_string),"requestedToolTurnCompactions":requested_compactions.as_ref().ok()});
            save(&root, &format!("{session}-{run_id}-result.json"), &summary)?;
            snapshot(&runtime, &root, &session).await?;
            println!("{}", serde_json::to_string_pretty(&summary)?);
            drop(agent);
            runtime.dispose().await?;
            outcome?;
            requested_compactions?;
        }
        Command::Graph {
            root,
            session,
            goal,
            inputs,
        } => {
            let goal = std::fs::read_to_string(goal)?;
            let inputs = inputs
                .map(std::fs::read)
                .transpose()?
                .map(|bytes| serde_json::from_slice::<Value>(&bytes))
                .transpose()?
                .unwrap_or_else(|| json!({}));
            let runtime =
                Runtime::start::<miumiu::composition::DefaultBundle>(&paths(&root)?).await?;
            let started = Instant::now();
            let result = match tokio::time::timeout(
                Duration::from_secs(300),
                runtime.graph_engine()?.plan_and_run(&session, goal, inputs),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    for run in runtime.graph_engine()?.store().list_runs(100)? {
                        if run.value.thread_id == session {
                            runtime.graph_engine()?.cancel(&run.value.run_id).await?;
                        }
                    }
                    Err(anyhow::anyhow!("acceptance graph exceeded 300 seconds"))
                }
            };
            match &result {
                Ok(run) => {
                    let store = runtime.graph_engine()?.store();
                    save(
                        &root,
                        &format!("{session}-graph.json"),
                        &json!({"run":run,"plans":stored_values(store.list_plans(&run.run_id)?),"executions":stored_values(store.list_node_executions(&run.run_id)?),"effects":stored_values(store.list_effects(&run.run_id)?)}),
                    )?;
                }
                Err(error) => save(
                    &root,
                    &format!("{session}-graph-error.json"),
                    &json!({"error":error.to_string()}),
                )?,
            }
            snapshot(&runtime, &root, &session).await?;
            println!(
                "{}",
                json!({"session":session,"elapsedMs":started.elapsed().as_millis(),"ok":result.is_ok(),"error":result.as_ref().err().map(ToString::to_string)})
            );
            runtime.dispose().await?;
            let run = result?;
            anyhow::ensure!(
                run.status == miumiu::runtime::graph::GraphRunStatus::Completed,
                "workflow did not complete: {:?}",
                run.status
            );
        }
        Command::Inspect { root, session } => {
            let runtime =
                Runtime::start::<miumiu::composition::DefaultBundle>(&paths(&root)?).await?;
            let data = snapshot(&runtime, &root, &session).await?;
            println!(
                "{}",
                json!({"session":session,"events":data["history"].as_array().map(Vec::len),"turns":data["turns"].as_array().map(Vec::len)})
            );
            runtime.dispose().await?;
        }
        Command::GraphExercise { root, scenario } => {
            let runtime =
                Runtime::start::<miumiu::composition::DefaultBundle>(&paths(&root)?).await?;
            let result = graph_quality::exercise(&runtime, &root, &scenario).await;
            runtime.dispose().await?;
            result?;
        }
        Command::BindAction { root, binding } => {
            let binding = serde_json::from_slice(&std::fs::read(binding)?)?;
            let runtime =
                Runtime::start::<miumiu::composition::DefaultBundle>(&paths(&root)?).await?;
            let result = runtime
                .context()
                .bind_action(
                    runtime.tool_registry(),
                    miumiu::features::FeatureScopeId::GLOBAL,
                    runtime.feature_snapshot(),
                    binding,
                )
                .await;
            runtime.dispose().await?;
            println!("{}", json!({"tool":result?}));
        }
        Command::TemplateExercise { root } => {
            let runtime =
                Runtime::start::<miumiu::composition::DefaultBundle>(&paths(&root)?).await?;
            let result = graph_quality::templates(&runtime, &root).await;
            runtime.dispose().await?;
            result?;
        }
    }
    Ok(())
}
