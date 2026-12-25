use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use miumiu::agent::types::AgentEvent;
use miumiu::daemon::{client as daemon_client, service};
use miumiu::memory::paths::RuntimePaths;
#[cfg(test)]
use miumiu::runtime::config::load_daemon_config;
use miumiu::transport::cli::{
    parse_args_help, CatalogCommands, Cli, Commands, EffectCommands, GraphCommands, LogCommands,
    McpCommands, MemoryCommands, ServiceCommands, SessionCommands, SkillsCommands, WorkflowCommands,
};
use miumiu_contracts::approval::{ApprovalResolution, ApprovalSource, ApprovalView};
use miumiu_contracts::harness::SessionHarnessUpdate;
use miumiu_contracts::permission::{ApprovalDecision, InteractionMode};
use miumiu_contracts::memory::{
    EditMemoryRequest, ForgetMemoryQuery, MemoryClass, MemoryListQuery, MemoryOrigin, MemoryState,
    MemoryView, NewMemoryRequest,
};
#[cfg(test)]
use mmdb::Database;
use mmdb::OperationId;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};

const MAX_WORKFLOW_JSON_ARGUMENT_BYTES: usize = 256 * 1024;
const MAX_GRAPH_LIST_LIMIT: usize = 100;
const MAX_GRAPH_EVENT_LIMIT: usize = 500;
const MAX_MEMORY_TERMINAL_EXCERPT_CHARS: usize = 1_024;

fn main() {
    let Some(cli) = parse_args_help() else {
        return;
    };

    if matches!(cli.command, Commands::Desktop) {
        #[cfg(feature = "desktop")]
        {
            miumiu::transport::desktop::run();
            return;
        }
        #[cfg(not(feature = "desktop"))]
        {
            eprintln!("error: desktop UI is not in this build. Rebuild with `--features desktop` (or run `miumiu-desktop`).");
            std::process::exit(1);
        }
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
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

fn resolve_paths() -> RuntimePaths {
    RuntimePaths::resolve(&RuntimePaths::default_root())
}

fn resolve_data_root(data_root: Option<PathBuf>) -> Result<RuntimePaths> {
    match data_root {
        Some(path) => {
            anyhow::ensure!(path.is_absolute(), "--data-root must be an absolute path");
            Ok(RuntimePaths::resolve(path.to_str().context("--data-root is not UTF-8")?))
        }
        None => Ok(resolve_paths()),
    }
}

async fn connect_daemon() -> Result<(RuntimePaths, daemon_client::DaemonClient)> {
    let paths = resolve_paths();
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    Ok((paths, client))
}

fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

async fn run(cli: Cli) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    match cli.command {
        Commands::Chat {
            session,
            topic,
            reply_to,
            message,
        } => run_chat(session, topic, reply_to, message).await,
        Commands::Desktop => {
            unreachable!("handled before tokio runtime starts")
        }
        Commands::Service { subcommand } => run_service(subcommand).await,
        Commands::Config => run_config(),
        Commands::Reset => run_reset(),
        Commands::Harness { data_root, subcommand } => {
            miumiu::transport::harness::run(&resolve_data_root(data_root)?, subcommand).await
        }
        Commands::Work { subcommand, data_root } => {
            miumiu::transport::work::run(&resolve_data_root(data_root)?, subcommand).await
        }
        Commands::Memory { subcommand } => run_memory(subcommand).await,
        Commands::Approvals { json } => list_approvals(json).await,
        Commands::Approve { id, for_session, decline, cancel } => {
            let decision = match (for_session, decline, cancel) {
                (true, _, _) => ApprovalDecision::AcceptForSession,
                (_, true, _) => ApprovalDecision::Decline,
                (_, _, true) => ApprovalDecision::Cancel,
                _ => ApprovalDecision::Accept,
            };
            approve(&id, decision).await
        }
        Commands::Session { subcommand } => run_session(subcommand).await,
        Commands::Context { subcommand } => {
            run_context_at(&resolve_paths(), subcommand).await
        }
        Commands::Workflow { subcommand } => run_workflow(subcommand).await,
        Commands::Mcp { subcommand } => run_mcp(subcommand).await,
        Commands::Skills { subcommand } => run_skills(subcommand).await,
        Commands::Catalog { subcommand } => run_catalog(subcommand).await,
        Commands::Log { subcommand } => run_log(subcommand).await,
    }
}

fn print_session_topics(snapshot: &miumiu::daemon::protocol::SessionTopicsResponse) {
    if snapshot.topics.is_empty() {
        println!("No topics in session {}.", snapshot.session_id);
        return;
    }
    for topic in &snapshot.topics {
        let focus = if snapshot.focus_topic_id == Some(topic.topic_id) {
            "*"
        } else {
            " "
        };
        let status = match topic.status {
            miumiu_contracts::topic::TopicStatus::Active => "active",
            miumiu_contracts::topic::TopicStatus::WaitingUser => "waiting_user",
            miumiu_contracts::topic::TopicStatus::Suspended => "suspended",
            miumiu_contracts::topic::TopicStatus::Resolved => "resolved",
        };
        let mut extras = Vec::new();
        if !topic.linked_works.is_empty() {
            extras.push(format!("works={}", topic.linked_works.len()));
        }
        if let Some(ref ws) = topic.workspace_root {
            extras.push(format!("ws={ws}"));
        }
        if let Some(ref attn) = topic.pending_attention {
            extras.push(format!("attention={}", attn.prompt));
        }
        let suffix = if extras.is_empty() {
            String::new()
        } else {
            format!(" ({})", extras.join(", "))
        };
        println!("{focus} {} [{status}] {}{suffix}", topic.topic_id, topic.title);
    }
}

async fn run_chat(
    session_override: Option<String>,
    topic_override: Option<String>,
    mut reply_to_override: Option<String>,
    one_shot_message: Option<String>,
) -> Result<()> {
    let mut pinned_topic = topic_override
        .as_deref()
        .map(|raw| raw.parse::<miumiu_core::TopicId>())
        .transpose()
        .context("invalid --topic value")?;
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    let session_id = match session_override {
        Some(sid) => sid,
        None => client.bootstrap().await?.default_session_id,
    };
    if let Some(message) = one_shot_message {
        let mut submission = daemon_client::ChatSubmission::new(message.clone(), message);
        submission.topic_id = pinned_topic;
        submission.reply_to_item_id = reply_to_override;
        match client.submit_chat(&session_id, &submission).await? {
            daemon_client::ChatResponse::Stream { events, .. } => {
                // Nothing reads stdin after this turn, so it is not asked on:
                // a read left waiting would hold the exit until Enter.
                if print_turn_until_done(&client, &session_id, &submission.message_id, events, None).await? == TurnEnd::Cancelled {
                    exit_interrupted();
                }
            }
            daemon_client::ChatResponse::Existing(_) => {
                anyhow::bail!("unexpected replay receipt for new chat turn");
            }
        }
        return Ok(());
    }

    println!("miumiu chat — session {session_id}");
    if let Some(tid) = pinned_topic {
        println!("pinned topic: {tid}");
    }
    println!("Type your message and press Enter. Commands: /topics, /topic <id|auto>, /reply <item_id>, /quit.\n");

    // Approvals are asked on a terminal; piped input is the conversation's.
    let terminal = io::stdin().is_terminal();
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("you> ");
        io::stdout().flush()?;
        // Once a turn has listened for Ctrl-C the default handler is gone, so the
        // prompt handles it too.
        let line = tokio::select! {
            line = stdin.next_line() => line?,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                println!();
                exit_interrupted();
            }
        };
        let Some(line) = line else { break };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if matches!(input, "/quit" | "/exit") {
            break;
        }
        if input == "/topics" {
            let snapshot = client.list_topics(&session_id).await?;
            print_session_topics(&snapshot);
            continue;
        }
        if let Some(rest) = input.strip_prefix("/topic ") {
            let target = rest.trim();
            if target.eq_ignore_ascii_case("auto") || target.is_empty() {
                pinned_topic = None;
                println!("topic routing set to auto");
            } else {
                match target.parse::<miumiu_core::TopicId>() {
                    Ok(tid) => {
                        pinned_topic = Some(tid);
                        println!("pinned topic: {tid}");
                    }
                    Err(e) => eprintln!("invalid topic id: {e}"),
                }
            }
            continue;
        }
        if let Some(rest) = input.strip_prefix("/reply ") {
            let target = rest.trim();
            if target.is_empty() || target.eq_ignore_ascii_case("clear") {
                reply_to_override = None;
                println!("cleared reply-to anchor");
            } else {
                reply_to_override = Some(target.to_string());
                println!("next message will reply to item {target}");
            }
            continue;
        }
        let mut submission = daemon_client::ChatSubmission::new(input.into(), input.into());
        submission.topic_id = pinned_topic;
        submission.reply_to_item_id = reply_to_override.take();
        match client.submit_chat(&session_id, &submission).await? {
            daemon_client::ChatResponse::Stream { events, .. } => {
                print_turn_until_done(&client, &session_id, &submission.message_id, events, terminal.then_some(&mut stdin)).await?;
            }
            daemon_client::ChatResponse::Existing(_) => {
                anyhow::bail!("unexpected replay receipt for new chat turn");
            }
        }
    }
    Ok(())
}

/// Prints the outcome; a failed start or stop is an error so the exit code shows it.
fn report_service_status(ok: bool, yes: &str, no: &str, pid: Option<u32>, reason: Option<String>) -> Result<()> {
    let reason = reason.map(|r| format!(": {r}")).unwrap_or_default();
    match (ok, pid) {
        (true, Some(pid)) => println!("{yes} (pid: {pid})"),
        (true, None) => println!("{yes}"),
        (false, _) => anyhow::bail!("{no}{reason}"),
    }
    Ok(())
}

async fn run_service(subcommand: ServiceCommands) -> Result<()> {
    let paths = std::env::var("MIUMIU_DAEMON_DATA_ROOT")
        .ok()
        .filter(|r| !r.trim().is_empty())
        .map(|r| RuntimePaths::resolve(&r))
        .unwrap_or_else(resolve_paths);

    match subcommand {
        ServiceCommands::Status => {
            let s = service::service_status(&paths);
            match (s.running, s.pid) {
                (true, Some(pid)) => println!("running (pid: {pid})"),
                (true, None) => println!("running"),
                (false, _) => println!("not running"),
            }
        }
        ServiceCommands::Start { foreground: true } => service::run_foreground(paths).await?,
        ServiceCommands::Start { foreground: false } => {
            let s = service::service_start(&paths).await;
            if s.was_running {
                report_service_status(true, "already running", "", s.pid, None)?;
            } else {
                report_service_status(s.started, "started", "not started", s.pid, s.reason)?;
            }
        }
        ServiceCommands::Stop => {
            let s = service::service_stop(&paths).await;
            if s.was_not_running {
                println!("{}", s.reason.as_deref().unwrap_or("not running"));
            } else {
                report_service_status(s.stopped, "stopped", "not stopped", s.pid, s.reason)?;
            }
        }
    }
    Ok(())
}

fn run_config() -> Result<()> {
    let paths = resolve_paths();
    println!("config: {}\nroot: {}", paths.config, paths.root);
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
    let operator = daemon_client::DaemonClient::connect_or_start(&paths).await?;

    match subcommand {
        MemoryCommands::List { class, json } => list_memories(&operator, class.map(Into::into), json).await?,
        MemoryCommands::Show { id, json } => show_memory(&operator, &id, json).await?,
        MemoryCommands::Add { class, text } => {
            let request = NewMemoryRequest { class: class.into(), text, operation_id: Some(OperationId::new()) };
            print_memory(&operator.add_memory(&request).await?);
        }
        MemoryCommands::Edit { id, text, expected_revision } => {
            let request = EditMemoryRequest { text, expected_revision, operation_id: Some(OperationId::new()) };
            print_memory(&operator.edit_memory(&id, &request).await?);
        }
        MemoryCommands::Forget { id, expected_revision } => {
            let query = ForgetMemoryQuery { expected_revision, operation_id: Some(OperationId::new()) };
            let memory = operator.forget_memory(&id, &query).await?;
            println!("{}@{} forgotten", memory.id, memory.revision);
        }
        MemoryCommands::Clear { yes } => {
            if !yes {
                print!("This forgets every distilled memory; the ones you wrote or rewrote stay.\nType `clear` to continue: ");
                io::stdout().flush()?;
                let mut confirmation = String::new();
                io::stdin().read_line(&mut confirmation)?;
                anyhow::ensure!(confirmation.trim() == "clear", "nothing was forgotten");
            }
            let cleared = operator.clear_memories().await?;
            println!("{} distilled memories forgotten", cleared.forgotten);
        }
    }
    Ok(())
}

async fn list_memories(client: &daemon_client::DaemonClient, class: Option<MemoryClass>, json: bool) -> Result<()> {
    let mut query = MemoryListQuery { class, cursor: None, limit: Some(100) };
    let mut memories = Vec::new();
    let mut distillation = None;
    loop {
        let page = client.memories(&query).await?;
        distillation = distillation.or(page.distillation);
        memories.extend(page.memories);
        match page.next {
            Some(next) => query.cursor = Some(next),
            None => break,
        }
    }
    if json {
        return print_json(&memories);
    }
    match distillation {
        Some(miumiu_contracts::memory::DistillationState::Disabled) => {
            eprintln!("Memory distillation is off (memory.distill.enabled is false); no new memories are added.");
        }
        Some(miumiu_contracts::memory::DistillationState::Unrouted) => eprintln!(
            "Memory distillation is not running: no route is trusted with conversation content. Route llm.routing.memory or general to the chat provider, or list the provider in llm.memoryInference.trustedProviders."
        ),
        _ => {}
    }
    if memories.is_empty() {
        println!("No memories.");
    }
    for memory in &memories {
        print_memory(memory);
    }
    Ok(())
}

async fn show_memory(client: &daemon_client::DaemonClient, id: &str, json: bool) -> Result<()> {
    let detail = client.memory(id).await?;
    if json {
        return print_json(&detail);
    }
    print_memory(&detail.memory);
    if detail.memory.state == MemoryState::Forgotten {
        println!("  (forgotten)");
    }
    if detail.sources.is_empty() {
        println!("  no sources: written by you");
    }
    for source in &detail.sources {
        let text = source.state.note().map(str::to_owned).or_else(|| source.excerpt.clone()).unwrap_or_default();
        println!(
            "  from {}#{}: {}",
            terminal_safe_bounded(&source.session_id, 128),
            source.sequence,
            terminal_safe_bounded(&text, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
        );
    }
    Ok(())
}

fn print_memory(memory: &MemoryView) {
    let class = match memory.class {
        MemoryClass::Personal => "personal",
        MemoryClass::Knowledge => "knowledge",
    };
    let origin = match memory.origin {
        MemoryOrigin::Owner => "yours",
        MemoryOrigin::Distilled => "distilled",
    };
    println!(
        "{}@{} [{class}, {origin}] {}",
        memory.id,
        memory.revision,
        terminal_safe_bounded(&memory.text, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
    );
}

async fn list_approvals(json: bool) -> Result<()> {
    let (_, client) = connect_daemon().await?;
    let approvals = client.approvals().await?;
    if json {
        return print_json(&approvals);
    }
    if approvals.is_empty() {
        println!("Nothing waits for your answer.");
    }
    for approval in &approvals {
        println!("{}", approval_line(approval));
    }
    Ok(())
}

/// The name a value has on the wire, such as a request's kind.
fn wire_name(value: impl Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// One line about a waiting request: its id, the session it is answered in
/// and what it asks.
fn approval_line(approval: &ApprovalView) -> String {
    let what = match &approval.source {
        ApprovalSource::Attempt { kind, work_id: Some(work), .. } => format!("{} for Work {work}", wire_name(kind)),
        ApprovalSource::Attempt { kind, .. } => wire_name(kind),
        ApprovalSource::Graph { run_id, .. } => format!("graph step of {}", terminal_safe_bounded(run_id, 128)),
    };
    format!(
        "{}  session {}  {what}: {}",
        approval.id,
        terminal_safe_bounded(&approval.root_session_id, 128),
        terminal_safe_bounded(&approval.description, 512)
    )
}

async fn approve(id: &str, decision: ApprovalDecision) -> Result<()> {
    let (_, client) = connect_daemon().await?;
    client
        .decide(id, decision)
        .await
        .with_context(|| format!("approval {id} was not answered; see `miumiu approvals`"))?;
    println!("{id}: {}", wire_name(decision));
    Ok(())
}

async fn run_session(subcommand: SessionCommands) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    match subcommand {
        SessionCommands::Purge { session, yes } => purge_session(&client, &session, yes).await,
        SessionCommands::Mode { session, mode, plan } => {
            let update = SessionHarnessUpdate {
                runtime_mode: Some(mode.runtime_mode()),
                interaction_mode: Some(plan.then_some(InteractionMode::Plan)),
                ..Default::default()
            };
            let settings = client.update_session_harness(&session, &update).await?;
            let runtime = settings.runtime_mode.map_or_else(|| "each harness's default".to_owned(), wire_name);
            let plan = if settings.interaction_mode == Some(InteractionMode::Plan) { ", plan only" } else { "" };
            println!("{}: {runtime}{plan}", terminal_safe_bounded(&session, 128));
            Ok(())
        }
    }
}

async fn purge_session(client: &daemon_client::DaemonClient, session: &str, yes: bool) -> Result<()> {
    let preview = client.purge_preview(session).await?;
    println!("Purging {} erases its history and these memories:", terminal_safe_bounded(&preview.session_id, 128));
    if preview.memories.is_empty() {
        println!("  (none)");
    }
    for memory in &preview.memories {
        print!("  ");
        print_memory(memory);
    }
    for fork in &preview.forks {
        let title = fork.title.as_deref().unwrap_or("untitled");
        println!("Fork {} ({}) keeps its own copy.", terminal_safe_bounded(&fork.session_id, 128), terminal_safe_bounded(title, 128));
    }
    if !preview.blockers.is_empty() {
        for blocker in &preview.blockers {
            println!("Blocked by {}", serde_json::to_string(blocker)?);
        }
        anyhow::bail!("nothing was purged: end what blocks it first");
    }
    let prefix = preview.digest.get(..8).unwrap_or(&preview.digest);
    if !yes {
        print!("Type `{prefix}` or `purge` to purge it: ");
        io::stdout().flush()?;
        let mut confirmation = String::new();
        io::stdin().read_line(&mut confirmation)?;
        let typed = confirmation.trim();
        anyhow::ensure!(typed == "purge" || typed == prefix, "nothing was purged");
    }
    let receipt = client.purge_session(session, &preview.digest).await?;
    println!("Purged {}; {} memories erased.", terminal_safe_bounded(&receipt.session_id, 128), receipt.memories_erased);
    Ok(())
}

fn run_reset() -> Result<()> {
    let paths = resolve_paths();
    let status = service::service_status(&paths);
    if status.running {
        let owner = status.pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
        anyhow::bail!("the miumiu service{owner} is running; stop it with `miumiu service stop` first");
    }
    println!(
        "This sets all conversations, runs, Work and context records in {} aside and starts empty.\nConfig, skills and the workspace stay. The old state is moved under {}, not deleted.",
        paths.state_dir, paths.retired_dir
    );
    print!("Type `reset` to continue: ");
    io::stdout().flush()?;
    let mut confirmation = String::new();
    io::stdin().read_line(&mut confirmation)?;
    anyhow::ensure!(confirmation.trim() == "reset", "nothing was reset");
    let retired = miumiu::runtime::state_reset::retire_state(&paths)?;
    println!("Old state moved to {}. Delete it when you no longer need it.", retired.display());
    Ok(())
}

async fn run_context_at(
    paths: &RuntimePaths,
    subcommand: miumiu::transport::cli::ContextCommands,
) -> Result<()> {
    use miumiu::runtime::context::{ContextReadRequest, ContextSourcePage};
    use miumiu::transport::cli::ContextCommands;
    let client = daemon_client::DaemonClient::connect_or_start(paths).await?;
    let request = match subcommand {
        ContextCommands::History { session, after, limit } => ContextReadRequest::History { session, after, limit },
        ContextCommands::Source { session, sequence, offset, limit } => ContextReadRequest::Source { session, sequence, offset, limit },
        ContextCommands::Topics { session, json } => {
            let snapshot = client.list_topics(&session).await?;
            if json {
                return print_json(&snapshot);
            }
            print_session_topics(&snapshot);
            return Ok(());
        }
    };
    let result: Value = client.post_json("/context/read", &request).await?;
    if let Ok(source) = serde_json::from_value::<ContextSourcePage>(result.clone()) {
        print_json(&json!({
            "source": source.pin,
            "text": String::from_utf8_lossy(&source.page.bytes),
            "bytes": source.page.bytes,
            "nextOffset": source.page.next_offset,
            "totalBytes": source.page.total_bytes,
        }))
    } else {
        print_json(&result)
    }
}

async fn run_workflow(subcommand: WorkflowCommands) -> Result<()> {
    let (_, client) = connect_daemon().await?;
    let seg = miumiu::daemon::protocol::path_segment;
    let value: Value = match subcommand {
        WorkflowCommands::Graph { subcommand } => match subcommand {
            GraphCommands::List { limit } => {
                ensure_limit("graph run list limit", limit, MAX_GRAPH_LIST_LIMIT)?;
                client.get_json("/graph/runs", &[("limit", limit.to_string())]).await?
            }
            GraphCommands::Inspect { run_id, event_limit } => {
                ensure_limit("graph event limit", event_limit, MAX_GRAPH_EVENT_LIMIT)?;
                client.get_json(&format!("/graph/runs/{}", seg(&run_id)?), &[("eventsLimit", event_limit.to_string())]).await?
            }
            GraphCommands::Cancel { run_id } => {
                client.post_json(&format!("/graph/runs/{}/cancel", seg(&run_id)?), &json!({})).await?
            }
            GraphCommands::Suspend { run_id, reason } => {
                client.post_json(&format!("/graph/runs/{}/suspend", seg(&run_id)?), &json!({ "reason": parse_json_argument("suspension reason", &reason)? })).await?
            }
            GraphCommands::Resume { run_id } => {
                client.post_json(&format!("/graph/runs/{}/resume", seg(&run_id)?), &json!({})).await?
            }
            GraphCommands::Approve { run_id, reject, payload } => {
                client.post_json(&format!("/graph/runs/{}/approval", seg(&run_id)?), &json!({ "approved": !reject, "payload": parse_json_argument("approval payload", &payload)? })).await?
            }
            GraphCommands::Effect { run_id, resolution } => {
                let body = match resolution {
                    EffectCommands::Committed { output, external_receipt_id } => json!({
                        "committed": true,
                        "output": parse_json_argument("effect output", &output)?,
                        "externalReceiptId": external_receipt_id,
                    }),
                    EffectCommands::NotCommitted { retry } => json!({ "committed": false, "retry": retry }),
                };
                client.post_json(&format!("/graph/runs/{}/effect", seg(&run_id)?), &body).await?
            }
        },
    };
    print_json(&value)
}

fn parse_json_argument(label: &str, raw: &str) -> Result<Value> {
    anyhow::ensure!(
        raw.len() <= MAX_WORKFLOW_JSON_ARGUMENT_BYTES,
        "{label} is {} bytes; maximum is {}",
        raw.len(),
        MAX_WORKFLOW_JSON_ARGUMENT_BYTES
    );
    serde_json::from_str(raw).with_context(|| format!("{label} must be valid JSON"))
}

fn ensure_limit(label: &str, value: usize, maximum: usize) -> Result<()> {
    anyhow::ensure!(value <= maximum, "{label} {value} exceeds maximum {maximum}");
    Ok(())
}

async fn run_mcp(McpCommands::Status: McpCommands) -> Result<()> {
    let (_, client) = connect_daemon().await?;
    let statuses = client.bootstrap().await?.mcp;
    if statuses.is_empty() {
        println!("No MCP servers configured.");
    } else {
        for s in statuses {
            println!(
                "{}\t{}\t{} tool(s){}",
                s.server_name,
                if s.connected { "connected" } else { "failed" },
                s.tool_count,
                s.error.as_ref().map(|e| format!("\t{e}")).unwrap_or_default()
            );
        }
    }
    Ok(())
}

async fn run_skills(SkillsCommands::List: SkillsCommands) -> Result<()> {
    let (_, client) = connect_daemon().await?;
    let skills = client.bootstrap().await?.skills;
    if skills.is_empty() {
        println!("No skills loaded.");
    } else {
        for s in skills {
            println!("{}\t{}\t{} script(s)\t{}", s.id, s.name, s.scripts.len(), s.root_path);
        }
    }
    Ok(())
}

fn terminal_safe(value: &str) -> String {
    use std::fmt::Write as _;
    let mut safe = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => safe.push_str("\\n"),
            '\r' => safe.push_str("\\r"),
            '\t' => safe.push_str("\\t"),
            c if c.is_control() => write!(safe, "\\u{{{:x}}}", c as u32).unwrap(),
            c => safe.push(c),
        }
    }
    safe
}

fn terminal_safe_bounded(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{} … [truncated; {} bytes]", terminal_safe(&prefix), value.len())
    } else {
        terminal_safe(value)
    }
}

async fn run_catalog(subcommand: CatalogCommands) -> Result<()> {
    let (_, client) = connect_daemon().await?;
    let response: Value = match subcommand {
        CatalogCommands::Show { provider } => {
            let query = provider.map(|p| vec![("provider", p)]).unwrap_or_default();
            client.get_json("/v1/catalog", &query).await?
        }
        CatalogCommands::Refresh => client.post_json("/v1/catalog/refresh", &json!({})).await?,
        CatalogCommands::Reset => client.post_json("/v1/catalog/reset", &json!({})).await?,
        CatalogCommands::Diff => client.post_json("/v1/catalog/diff", &json!({})).await?,
    };
    print_json(&response)
}

async fn run_log(subcommand: LogCommands) -> Result<()> {
    let (_, client) = connect_daemon().await?;
    let LogCommands::Turns { limit } = subcommand;
    let logs: miumiu::daemon::protocol::RecentLogs =
        client.get_json("/v1/logs", &[("limit", limit.to_string())]).await?;
    print_json(&logs.turns)
}

#[derive(Debug, PartialEq, Eq)]
enum TurnEnd {
    Finished,
    Cancelled,
}

/// Exits the way an interrupted command does. The pending stdin read runs on a
/// blocking thread that cannot be cancelled, so returning through the runtime could
/// hang until Enter is pressed.
fn exit_interrupted() -> ! {
    let _ = io::stdout().flush();
    std::process::exit(130);
}

/// Prints one streamed turn, the message `message_id` began, asking on
/// `terminal` about each approval the turn waits on; until the turn begins,
/// it says what the message waits for in its session's queue. The first
/// Ctrl-C asks the daemon to cancel the turn (or withdraw the message) and
/// keeps printing until it ends; a second one stops waiting and exits.
async fn print_turn_until_done(
    client: &daemon_client::DaemonClient,
    session_id: &str,
    message_id: &str,
    events: daemon_client::OwnedAgentEvents,
    terminal: Option<&mut StdinLines>,
) -> Result<TurnEnd> {
    let prompt = ApprovalPrompt { client, terminal, flush_terminal: flush_stdin, waiting: VecDeque::new(), cancelled: false };
    let queue = QueueWatch::new(client, session_id, message_id);
    let output = print_daemon_agent_output(events, prompt, queue);
    tokio::pin!(output);
    tokio::select! {
        result = &mut output => return result,
        signal = tokio::signal::ctrl_c() => signal?,
    }
    eprintln!("\n[cancelling the turn; press Ctrl-C again to stop waiting]");
    client.cancel_chat(session_id).await?;
    tokio::select! {
        result = &mut output => match result {
            Ok(end) => Ok(end),
            // A turn the user cancelled ends with the daemon's error event.
            Err(error) => {
                eprintln!("[turn cancelled: {error:#}]");
                Ok(TurnEnd::Cancelled)
            }
        },
        signal = tokio::signal::ctrl_c() => {
            signal?;
            eprintln!("[stopped waiting for the cancelled turn]");
            exit_interrupted();
        }
    }
}

async fn print_daemon_agent_output(
    mut events: daemon_client::OwnedAgentEvents,
    mut prompt: ApprovalPrompt<'_, BufReader<tokio::io::Stdin>>,
    mut queue: QueueWatch<'_>,
) -> Result<TurnEnd> {
    loop {
        let event = tokio::select! {
            event = events.recv() => event,
            line = prompt.read_answer() => {
                prompt.answer(line?).await;
                continue;
            }
            line = queue.next_line() => {
                eprintln!("{line}");
                continue;
            }
        };
        let Some(event) = event else { break };
        let event = event.map_err(anyhow::Error::msg)?;
        // The session's approvals reach its streams before the message's
        // turn begins; any other event is the turn's, and it no longer waits.
        if !matches!(event, AgentEvent::ApprovalRequested { .. } | AgentEvent::ApprovalResolved { .. }) {
            queue.stop();
        }
        match event {
            AgentEvent::TextDelta { delta } => {
                print!("{delta}");
                io::stdout().flush()?;
            }
            AgentEvent::Done { .. } => {
                println!("\n");
                break;
            }
            // The owner's own cancel ends the turn the way Ctrl-C does.
            AgentEvent::Error { message } if prompt.cancelled => {
                eprintln!("[turn cancelled: {}]", terminal_safe_bounded(&message, 512));
                return Ok(TurnEnd::Cancelled);
            }
            AgentEvent::Error { message } => anyhow::bail!(message),
            AgentEvent::ApprovalRequested { approval } => prompt.requested(approval),
            AgentEvent::ApprovalResolved { resolution } => prompt.resolved(&resolution),
            AgentEvent::ToolStart { .. }
            | AgentEvent::ToolEnd { .. }
            | AgentEvent::HarnessDraft { .. }
            | AgentEvent::Reasoning { .. }
            | AgentEvent::TurnStart { .. }
            | AgentEvent::Progress { .. } => {}
        }
    }
    Ok(TurnEnd::Finished)
}

type StdinLines = tokio::io::Lines<BufReader<tokio::io::Stdin>>;

/// Says on the terminal what a submitted message waits for while its
/// session's queue holds it, as the daemon's view of the session tells it
/// (`wait_line`): it reads the view two seconds after the submission, then
/// every ten, and gives a line whenever it says something new, until the
/// message is no longer queued or an event of its turn arrives (the
/// session's approvals, which its stream carries meanwhile, are not).
struct QueueWatch<'a> {
    client: &'a daemon_client::DaemonClient,
    session_id: &'a str,
    message_id: &'a str,
    /// When the view is read next; `None` once the message no longer waits.
    next: Option<tokio::time::Instant>,
    shown: Option<String>,
}

impl<'a> QueueWatch<'a> {
    const FIRST: Duration = Duration::from_secs(2);
    const EVERY: Duration = Duration::from_secs(10);

    fn new(client: &'a daemon_client::DaemonClient, session_id: &'a str, message_id: &'a str) -> Self {
        Self { client, session_id, message_id, next: Some(tokio::time::Instant::now() + Self::FIRST), shown: None }
    }

    /// The next line to give, once there is a new one. A view that cannot
    /// be read is read again at the next time.
    async fn next_line(&mut self) -> String {
        loop {
            let Some(at) = self.next else { return std::future::pending().await };
            tokio::time::sleep_until(at).await;
            self.next = Some(at + Self::EVERY);
            let Ok(view) = self.client.session_harness(self.session_id).await else { continue };
            let Some(line) = wait_line(&view, self.message_id) else {
                self.stop();
                continue;
            };
            if self.shown.as_ref() != Some(&line) {
                self.shown = Some(line.clone());
                return line;
            }
        }
    }

    fn stop(&mut self) {
        self.next = None;
    }
}

/// The line that says what the message `message_id` waits for, as the
/// daemon's view of its session tells it (`waits_for`), and, while that is
/// a reply waiting to be saved, the command that stops waiting for it;
/// `None` once the view lists it as queued no more.
fn wait_line(view: &miumiu::daemon::harness::SessionHarnessView, message_id: &str) -> Option<String> {
    use miumiu::daemon::harness::WaitsFor;
    let queued = view.queued.iter().find(|q| q.receipt.message_id == message_id)?;
    // The owner's exit from a held reply, by its attempt's key.
    let stop = match &queued.waits_for {
        WaitsFor::Projection(hold) if !hold.abandoning => format!(
            "; `miumiu harness abandon-projection {} {} --fence {}` stops waiting for it",
            hold.key.run_id, hold.key.attempt_id, hold.key.fence
        ),
        _ => String::new(),
    };
    let why = match &queued.waits_for {
        WaitsFor::EarlierInput => "an earlier message in this session starts first".to_owned(),
        WaitsFor::Reconciliation { key } => format!(
            "the previous turn waits for you to say how its attempt {} of run {} ended (the desktop app, or `miumiu harness control … reconcile`)",
            key.attempt_id, key.run_id
        ),
        WaitsFor::Projection(hold) if hold.abandoning => {
            format!("the previous turn is being ended without its reply, which could not be saved; next try at {}", clock(hold.next_try_at_ms))
        }
        WaitsFor::Projection(hold) => {
            let mut why = format!(
                "the previous turn's reply is not saved into the conversation yet ({} of {} tries failed, next try at {})",
                hold.failed,
                hold.allowed,
                clock(hold.next_try_at_ms)
            );
            if let Some(error) = &hold.last_error {
                why = format!("{why}: {}", terminal_safe_bounded(error, 512));
            }
            why
        }
        WaitsFor::RunningTurn { .. } => "the previous turn is still running".to_owned(),
        WaitsFor::OpenTurn => "another turn open in this session to end (a tool call made directly, say)".to_owned(),
        WaitsFor::TurnSlot => "a free turn: the daemon already runs as many turns at once as it may".to_owned(),
    };
    Some(format!("[waiting: {why}; Ctrl-C withdraws this message{stop}]"))
}

/// The local time of day at `ms` (Unix ms).
fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| at.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "an unknown time".to_owned())
}

/// Drops what was typed on standard input that nothing has read yet. Input
/// that is no terminal has nothing to drop (`ENOTTY`, ignored).
fn flush_stdin() {
    // SAFETY: tcflush takes a descriptor and a queue selector and touches no
    // memory of ours.
    unsafe { libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH) };
}

/// The approvals a streaming turn waits on, asked on the terminal one at a
/// time. Without a terminal to ask on, it says how to answer them instead.
struct ApprovalPrompt<'a, R> {
    client: &'a daemon_client::DaemonClient,
    terminal: Option<&'a mut tokio::io::Lines<R>>,
    /// Drops what the terminal holds that nothing has read yet.
    flush_terminal: fn(),
    /// The front one is being asked.
    waiting: VecDeque<ApprovalView>,
    /// The owner answered `cancel`, which stops the turn.
    cancelled: bool,
}

impl<R: tokio::io::AsyncBufRead + Unpin> ApprovalPrompt<'_, R> {
    fn requested(&mut self, approval: ApprovalView) {
        if self.terminal.is_none() {
            eprintln!("{}", approval_hint(&approval));
            return;
        }
        self.waiting.push_back(approval);
        if self.waiting.len() == 1 {
            self.ask();
        }
    }

    fn resolved(&mut self, resolution: &ApprovalResolution) {
        let asked = self.waiting.front().is_some_and(|approval| approval.id == resolution.id);
        self.waiting.retain(|approval| approval.id != resolution.id);
        if asked {
            let how = resolution
                .decision
                .map_or_else(|| "no longer waits".to_owned(), |decision| format!("was answered elsewhere: {}", wire_name(decision)));
            println!("\n[approval {} {how}]", resolution.id);
            self.ask();
        }
    }

    /// The next line typed in answer to the request being asked; never ends
    /// while none is asked.
    async fn read_answer(&mut self) -> io::Result<Option<String>> {
        match (&mut self.terminal, self.waiting.is_empty()) {
            (Some(lines), false) => lines.next_line().await,
            _ => std::future::pending().await,
        }
    }

    async fn answer(&mut self, line: Option<String>) {
        let Some(line) = line else {
            // The terminal closed: what waits is left to another client.
            self.terminal = None;
            for approval in self.waiting.drain(..) {
                eprintln!("{}", approval_hint(&approval));
            }
            return;
        };
        let Some(approval) = self.waiting.front().cloned() else { return };
        let Some(decision) = approval_answer(&line, &approval.source) else {
            self.ask();
            return;
        };
        match self.client.decide(&approval.id, decision).await {
            Ok(_) => {
                self.cancelled |= decision == ApprovalDecision::Cancel;
                println!("[{}]", wire_name(decision));
            }
            Err(error) => eprintln!("[approval {} not answered: {error:#}]", approval.id),
        }
        self.waiting.retain(|waiting| waiting.id != approval.id);
        self.ask();
    }

    /// Asks about the front request, if any. Only a line typed after the
    /// question shows answers it: what was typed before, such as a reply to
    /// the model while the turn streamed or a second `y`, is dropped.
    fn ask(&mut self) {
        let Some(approval) = self.waiting.front() else { return };
        let choices = match approval.source {
            ApprovalSource::Attempt { .. } => "[y]es / [s]ession / [n]o / [c]ancel",
            ApprovalSource::Graph { .. } => "[y]es / [n]o",
        };
        let question = format!("\n[approval] {}\n{choices}: ", terminal_safe_bounded(&approval.description, 512));
        self.discard_typed_ahead();
        print!("{question}");
        let _ = io::stdout().flush();
    }

    /// Drops the lines typed so far: those the terminal holds, then those a
    /// read already took in, from a read an earlier question left running or
    /// from the reader's buffer. Waits for nothing.
    fn discard_typed_ahead(&mut self) {
        use futures::FutureExt as _;
        let Some(lines) = self.terminal.as_deref_mut() else { return };
        (self.flush_terminal)();
        while let Some(Ok(Some(_))) = tokio::task::unconstrained(lines.next_line()).now_or_never() {}
    }
}

fn approval_hint(approval: &ApprovalView) -> String {
    format!(
        "[approval {} waits: {}; answer with `miumiu approve {}`]",
        approval.id,
        terminal_safe_bounded(&approval.description, 512),
        approval.id
    )
}

/// The decision a typed answer gives, if the request takes it: a graph's
/// approval step takes only yes or no.
fn approval_answer(answer: &str, source: &ApprovalSource) -> Option<ApprovalDecision> {
    let attempt = matches!(source, ApprovalSource::Attempt { .. });
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(ApprovalDecision::Accept),
        "n" | "no" => Some(ApprovalDecision::Decline),
        "s" | "session" if attempt => Some(ApprovalDecision::AcceptForSession),
        "c" | "cancel" if attempt => Some(ApprovalDecision::Cancel),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The waiting line renders what the daemon's view says a queued
    /// message waits for: the unsaved reply of the turn before it, with the
    /// tries, the next try and the last error made safe for the terminal,
    /// and the `abandon-projection` command for that reply's attempt,
    /// the turn waiting for reconciliation, another open turn of the
    /// session, or a free turn; nothing once the view does not list the
    /// message (another session's view, or nothing queued).
    #[test]
    fn a_waiting_message_says_what_it_waits_for() {
        let key = json!({ "run_id": "run-held", "attempt_id": "attempt-1", "fence": 1 });
        let receipt = |message: &str| json!({
            "sessionId": "s", "messageId": message, "requestId": "r", "sequence": 2, "kind": "followup", "delivery": { "phase": "pending" }
        });
        let hold = json!({
            "key": key, "failed": 3, "allowed": 12, "next_try_at_ms": 1_766_000_000_000_i64, "tried_at_ms": 1_765_999_990_000_i64,
            "abandoning": false, "last_error": "harness run record missing\nat <path>"
        });
        let view = |queued: Value| -> miumiu::daemon::harness::SessionHarnessView {
            serde_json::from_value(json!({ "settings": {}, "latest": null, "queued": queued })).unwrap()
        };
        let mut waits = hold.clone();
        waits["kind"] = json!("projection");
        let held = view(json!([{ "receipt": receipt("msg-next"), "waits_for": waits }, { "receipt": receipt("msg-after"), "waits_for": { "kind": "earlier_input" } }]));
        assert_eq!(
            wait_line(&held, "msg-next").unwrap(),
            format!(
                "[waiting: the previous turn's reply is not saved into the conversation yet (3 of 12 tries failed, next try at {}): harness run record missing\\nat <path>; Ctrl-C withdraws this message; `miumiu harness abandon-projection run-held attempt-1 --fence 1` stops waiting for it]",
                clock(1_766_000_000_000)
            )
        );
        assert_eq!(wait_line(&held, "msg-after").unwrap(), "[waiting: an earlier message in this session starts first; Ctrl-C withdraws this message]");

        let reconciling = view(json!([{ "receipt": receipt("msg-next"), "waits_for": { "kind": "reconciliation", "key": key } }]));
        let line = wait_line(&reconciling, "msg-next").unwrap();
        assert!(line.starts_with("[waiting: the previous turn waits for you to say how its attempt attempt-1 of run run-held ended"), "{line}");

        let behind = |kind: &str| wait_line(&view(json!([{ "receipt": receipt("msg-next"), "waits_for": { "kind": kind } }])), "msg-next").unwrap();
        assert_eq!(behind("open_turn"), "[waiting: another turn open in this session to end (a tool call made directly, say); Ctrl-C withdraws this message]");
        assert_eq!(behind("turn_slot"), "[waiting: a free turn: the daemon already runs as many turns at once as it may; Ctrl-C withdraws this message]");

        assert_eq!(wait_line(&held, "msg-elsewhere"), None, "another message, or another session's view");
        assert_eq!(wait_line(&view(json!([])), "msg-next"), None, "nothing queued");
    }

    /// A typed answer gives the decision it names, in either case and with
    /// spaces around it; a graph's approval step takes only yes or no, and
    /// anything else is no answer.
    #[test]
    fn a_typed_answer_names_its_decision() {
        let key = miumiu_contracts::harness::AttemptKey { run_id: "r".into(), attempt_id: "a".into(), fence: 1 };
        let attempt = ApprovalSource::Attempt {
            key,
            approval_id: "call".into(),
            kind: miumiu_contracts::permission::RequestKind::Command,
            work_id: None,
            expires_at_ms: 0,
        };
        let graph = ApprovalSource::Graph { run_id: "g".into(), node_id: "ask".into() };
        for (typed, decision) in [
            ("y", ApprovalDecision::Accept),
            (" Yes ", ApprovalDecision::Accept),
            ("s", ApprovalDecision::AcceptForSession),
            ("session", ApprovalDecision::AcceptForSession),
            ("n", ApprovalDecision::Decline),
            ("NO", ApprovalDecision::Decline),
            ("c", ApprovalDecision::Cancel),
            ("cancel", ApprovalDecision::Cancel),
        ] {
            assert_eq!(approval_answer(typed, &attempt), Some(decision), "{typed:?}");
        }
        assert_eq!((approval_answer("y", &graph), approval_answer("n", &graph)), (Some(ApprovalDecision::Accept), Some(ApprovalDecision::Decline)));
        for typed in ["s", "c", "session", "cancel"] {
            assert_eq!(approval_answer(typed, &graph), None, "{typed:?}");
        }
        for typed in ["", "maybe", "yy", "always"] {
            assert_eq!(approval_answer(typed, &attempt), None, "{typed:?}");
        }
    }

    /// The chat asks about a waiting approval, asks again after an answer the
    /// request does not take, and decides the one it takes; a cancel is
    /// remembered, so the turn it stops ends as the owner's own cancel. Lines
    /// typed before the question shows answer nothing. A terminal that closes
    /// leaves what waits to another client.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_chat_prompt_decides_what_it_is_told_and_remembers_a_cancel() {
        use miumiu::harness::ledger::{ApprovalPhase, ApprovalRequest, AttemptPhase, AttemptScope};
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let route = json!({"provider": "openai", "model": "gpt-4o"});
        let mut cfg = json!({
            "agents": miumiu::runtime::config::AgentProfilesConfig::default(),
            "workspaceRoot": temp.path(),
            "llm": {"providers": {"openai": {"apiKey": "stub", "baseUrl": "http://127.0.0.1:1"}}, "routing": {"chat": route, "general": route}}
        });
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        let runtime = std::sync::Arc::new(
            miumiu::runtime::chat_runtime::Runtime::start::<miumiu::composition::DefaultBundle>(&paths).await.unwrap(),
        );
        let cap = miumiu::daemon::protocol::load_or_create_capability(&paths.memory_operator_capability()).unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let server = miumiu::daemon::server::ChatServer::start(runtime.clone(), 0, None, cap, receiver).await.unwrap();
        cfg["daemon"] = json!({"port": server.port});
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        std::fs::write(&paths.pid_file, std::process::id().to_string()).unwrap();

        let ledger = runtime.harness().ledger();
        let ask = |session: &str, id: &str| {
            let mut run = miumiu_core::RunContext::root(session, miumiu_core::RunKind::Chat, &Default::default());
            run.run_id = format!("run-{session}");
            let decision = serde_json::from_value(json!({
                "policy_version": 1, "selected": "builtin", "reason": "builtin_default", "candidates": [], "workspace": null, "profile_rev": null
            }))
            .unwrap();
            let attempt = ledger.dispatch(&run, None, decision, AttemptScope::default()).unwrap();
            let attempt = ledger.accepted(&attempt.key, None).unwrap();
            let expires_at_ms = chrono::Utc::now().timestamp_millis() + 60_000;
            let request = ApprovalRequest { id, digest: "digest", kind: miumiu_contracts::permission::RequestKind::Command, subject: "shell:abc", description: "shell · printf x", expires_at_ms };
            ledger.request_approval(&attempt.key, &request).unwrap();
            attempt.key
        };
        let key = ask("prompted", "call-1");
        let client = daemon_client::DaemonClient::connect_or_start(&paths).await.unwrap();
        let (mut keys, screen) = tokio::io::duplex(1024);
        let mut typed = tokio::io::BufReader::new(screen).lines();
        let mut prompt = ApprovalPrompt { client: &client, terminal: Some(&mut typed), flush_terminal: || {}, waiting: VecDeque::new(), cancelled: false };
        // Typed while the turn streamed, before anything was asked.
        keys.write_all(b"yes\ns\n").await.unwrap();
        prompt.requested(client.approvals().await.unwrap().remove(0));
        for answer in ["maybe\n", "c\n"] {
            keys.write_all(answer.as_bytes()).await.unwrap();
            let line = tokio::time::timeout(Duration::from_secs(10), prompt.read_answer()).await;
            prompt.answer(line.expect("the request is still asked").unwrap()).await;
        }
        assert!(prompt.cancelled && prompt.waiting.is_empty());
        let attempt = ledger.attempt(&key).unwrap().unwrap();
        assert_eq!(attempt.phase, AttemptPhase::Stopping);
        assert_eq!((attempt.approvals[0].phase, attempt.approvals[0].decision), (ApprovalPhase::Denied, Some(ApprovalDecision::Cancel)));

        ask("unanswered", "call-2");
        drop(keys);
        prompt.requested(client.approvals().await.unwrap().remove(0));
        let line = prompt.read_answer().await.unwrap();
        assert_eq!(line, None, "the terminal closed");
        prompt.answer(line).await;
        assert!(prompt.terminal.is_none() && prompt.waiting.is_empty());
        assert_eq!(client.approvals().await.unwrap().len(), 1, "the request still waits for another client");

        shutdown.send(true).unwrap();
        server.wait_for_shutdown(Duration::from_secs(2)).await.unwrap();
        runtime.shutdown(Duration::from_secs(2)).await.unwrap();
    }

    #[test]
    fn workflow_json_and_terminal_safety_invariants() {
        assert!(parse_json_argument("payload", &" ".repeat(MAX_WORKFLOW_JSON_ARGUMENT_BYTES + 1))
            .unwrap_err()
            .to_string()
            .contains("maximum"));

        let safe = terminal_safe("v1\nserver\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07");
        assert_eq!(safe, "v1\\nserver\\u{1b}]8;;https://example.invalid\\u{7}link\\u{1b}]8;;\\u{7}");
        assert!(!safe.chars().any(char::is_control));

        let truncated = terminal_safe_bounded(
            &format!("{}\x1b]52;c;secret\x07tail", "x".repeat(MAX_MEMORY_TERMINAL_EXCERPT_CHARS + 32)),
            MAX_MEMORY_TERMINAL_EXCERPT_CHARS,
        );
        assert!(truncated.contains("[truncated;") && truncated.len() < MAX_MEMORY_TERMINAL_EXCERPT_CHARS + 128);
        assert!(!truncated.chars().any(char::is_control) && !truncated.contains("secret"));
    }

    #[test]
    fn capability_is_private_and_daemon_config_is_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(&paths.config, serde_json::to_vec(&json!({"daemon":{"port":43141,"authToken":"local-secret"}})).unwrap()).unwrap();
        let installed = miumiu::daemon::protocol::load_or_create_capability(&paths.memory_operator_capability()).unwrap();
        assert_eq!(miumiu::daemon::protocol::read_capability(&paths.memory_operator_capability()).unwrap(), installed);
        assert_eq!(std::fs::metadata(paths.memory_operator_capability()).unwrap().permissions().mode() & 0o777, 0o600);
        let daemon = load_daemon_config(&paths).unwrap();
        assert_eq!((daemon.port, daemon.effective_auth_token().as_deref()), (43141, Some("local-secret")));
    }

    #[tokio::test]
    async fn context_cli_reads_reopened_originals_and_rejects_unknown_positions() {
        use miumiu::transport::cli::ContextCommands;
        use mmdb::context::{ContextAccess, HistoryInput, HistoryKind};
        use mmdb::{Actor, Scope};
        let temp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(temp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let db = Database::create(&paths.memory_store_dir).unwrap();
        let store = db.context(ContextAccess::new("local-user", Actor::System)).unwrap();
        store.append_history(
            OperationId::new(),
            HistoryInput {
                sources: Vec::new(), session: "cli-source".into(), topic_id: None, event_id: "cli-original".into(),
                scope: Scope::Personal, kind: HistoryKind::Notice, turn: mmdb::context::TurnMark::once(mmdb::context::TurnKind::Notice), media_type: "text/plain".into(),
                occurred_at_ms: 1, expected_sequence: None,
            },
            "完整原文😀".repeat(1100).as_bytes(),
        ).unwrap();
        drop(store);
        drop(db);

        let mut cfg = json!({
            "agents": miumiu::runtime::config::AgentProfilesConfig::default(),
            "workspaceRoot": temp.path(),
            "llm": {
                "providers": {"openai":{"apiKey":"stub","baseUrl":"http://127.0.0.1:1"}},
                "routing": {
                    "chat":{"provider":"openai","model":"gpt-4o"},
                    "general":{"provider":"openai","model":"gpt-4o"}
                }
            }
        });
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        let runtime = std::sync::Arc::new(
            miumiu::runtime::chat_runtime::Runtime::start::<miumiu::composition::DefaultBundle>(&paths).await.unwrap(),
        );
        let cap = miumiu::daemon::protocol::load_or_create_capability(&paths.memory_operator_capability()).unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let server = miumiu::daemon::server::ChatServer::start(runtime.clone(), 0, None, cap, receiver).await.unwrap();
        cfg["daemon"] = json!({"port": server.port});
        std::fs::write(&paths.config, cfg.to_string()).unwrap();
        std::fs::write(&paths.pid_file, std::process::id().to_string()).unwrap();

        run_context_at(&paths, ContextCommands::History { session: "cli-source".into(), after: 0, limit: 10 }).await.unwrap();
        for offset in [0, 16] {
            run_context_at(&paths, ContextCommands::Source { session: "cli-source".into(), sequence: 1, offset, limit: 16 }).await.unwrap();
        }
        assert!(run_context_at(&paths, ContextCommands::Source { session: "cli-source".into(), sequence: 2, offset: 0, limit: 16 }).await.is_err());

        shutdown.send(true).unwrap();
        server.wait_for_shutdown(Duration::from_secs(2)).await.unwrap();
        runtime.shutdown(Duration::from_secs(2)).await.unwrap();
        drop(runtime);
        let db2 = Database::open(&paths.memory_store_dir).unwrap();
        assert_eq!(db2.context(ContextAccess::new("local-user", Actor::System)).unwrap().history_position("cli-source").unwrap(), 1);
    }
}
