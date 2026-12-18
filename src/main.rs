use std::io::{self, Write};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::time::Duration;

use anyhow::{Context, Result};
use miumiu::agent::types::AgentEvent;
use miumiu::daemon::{client as daemon_client, service};
use miumiu::memory::paths::RuntimePaths;
use miumiu::memory::reset::{commit_memory_reset, preview_memory_reset};
use miumiu::memory::system::{
    MemoryResponse, OperatorMemoryCommand, PurgeSelector, UserClaimDomain,
};
#[cfg(test)]
use miumiu::runtime::config::load_daemon_config;
use miumiu::runtime::memory_record::{parse_record_ref, record_ref_label};
use miumiu::transport::cli::{
    parse_args_help, CatalogCommands, Cli, Commands, EffectCommands, GraphCommands, LogCommands,
    McpCommands, MemoryClaimDomainArg, MemoryCommands, MemoryFeedbackKindArg, MemoryPurgeCommands,
    ServiceCommands, SessionCommands, SkillsCommands, WorkflowCommands,
};
use miumiu_contracts::memory::{
    EditMemoryRequest, ForgetMemoryQuery, MemoryClass, MemoryListQuery, MemoryOrigin, MemoryState,
    MemoryView, NewMemoryRequest,
};
#[cfg(test)]
use mmdb::Database;
use mmdb::OperationId;
use mmdb::memory::{RecallCaseId, RecallFeedbackKind, RecordRef, RecordRevisionPin};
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
                if print_turn_until_done(&client, &session_id, events).await? == TurnEnd::Cancelled {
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
                print_turn_until_done(&client, &session_id, events).await?;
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

fn print_recall_batch(batch: &miumiu::memory::system::MemoryRecallBatch, json: bool) -> Result<()> {
    if json {
        return print_json(batch);
    }
    if batch.hits.is_empty() {
        println!("No matching memories found.");
        return Ok(());
    }
    println!("recall-case:{}@{}", batch.case_id, batch.case_revision);
    for hit in &batch.hits {
        use miumiu::memory::system::MemoryRecallHit;
        match hit {
            MemoryRecallHit::Knowledge { preview } => println!(
                "knowledge:{}@{} {}",
                preview.pin.record.id,
                preview.pin.revision,
                terminal_safe_bounded(&preview.excerpt, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
            ),
            MemoryRecallHit::Evidence { citation: c } => {
                println!(
                    "{}@{} [{} term(s){}] {}",
                    record_ref_label(c.record),
                    c.revision,
                    c.matched_term_count,
                    if c.exact_match { ", exact" } else { "" },
                    terminal_safe_bounded(&c.text, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
                );
            }
        }
    }
    Ok(())
}

async fn run_memory(subcommand: MemoryCommands) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    if let MemoryCommands::Reset = &subcommand {
        return run_memory_reset(&paths);
    }
    let operator = daemon_client::DaemonClient::connect_or_start(&paths).await?;

    macro_rules! expect_ref {
        ($raw:expr, $var:ident, $err:literal) => {
            match parse_record_ref(&$raw)? {
                RecordRef::$var(id) => id,
                _ => anyhow::bail!($err),
            }
        };
    }
    macro_rules! exec_op {
        ($cmd:expr, $pat:pat => $body:expr, $msg:literal) => {{
            let response = operator.execute_memory(&$cmd).await?;
            let $pat = response else { anyhow::bail!($msg) };
            $body
        }};
    }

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
        MemoryCommands::Search { query, limit, json } => {
            exec_op!(
                OperatorMemoryCommand::Recall { query, limit },
                MemoryResponse::Recall { batch } => print_recall_batch(&batch, json)?,
                "native memory returned an unexpected recall response"
            );
        }
        MemoryCommands::Remember { operation_id, domain, evidence, proposition } => {
            let operation_id = parse_operation_id(&operation_id)?;
            let observed_at_ms = operation_observed_at_ms(operation_id)?;
            exec_op!(
                OperatorMemoryCommand::RememberUserClaim {
                    operation_id,
                    domain: match domain {
                        MemoryClaimDomainArg::Profile => UserClaimDomain::Profile,
                        MemoryClaimDomainArg::Preference => UserClaimDomain::Preference,
                        MemoryClaimDomainArg::Note => UserClaimDomain::Note,
                    },
                    proposition: proposition.unwrap_or_else(|| evidence.clone()),
                    evidence_text: evidence,
                    observed_at_ms,
                },
                MemoryResponse::Remembered { evidence_id, evidence_revision, claim_id, claim_revision } => {
                    println!("operation:{operation_id}\nevidence:{evidence_id}@{evidence_revision}\nclaim:{claim_id}@{claim_revision}");
                },
                "native memory returned an unexpected remember response"
            );
        }
        MemoryCommands::Inspect { record, revision } => {
            let record = parse_record_ref(&record)?;
            exec_op!(
                OperatorMemoryCommand::Inspect { record, revision },
                MemoryResponse::Inspected { record } => print_json(&record)?,
                "native memory returned an unexpected inspect response"
            );
        }
        MemoryCommands::Correct { operation_id, claim, expected_revision, evidence, proposition } => {
            let operation_id = parse_operation_id(&operation_id)?;
            let observed_at_ms = operation_observed_at_ms(operation_id)?;
            let claim_id = expect_ref!(claim, Claim, "correction target must use claim:<ulid>");
            exec_op!(
                OperatorMemoryCommand::CorrectUserClaim {
                    operation_id, claim_id, expected_revision, evidence_text: evidence, replacement_proposition: proposition, observed_at_ms,
                },
                MemoryResponse::Corrected {
                    correction_evidence_id, superseded_claim_id, superseded_claim_revision,
                    replacement_claim_id, replacement_claim_revision, supersedes_relation_id,
                    supersedes_relation_revision, invalidation_count,
                } => {
                    println!("operation:{operation_id}");
                    println!("evidence:{correction_evidence_id}@1");
                    println!("claim:{superseded_claim_id}@{superseded_claim_revision} superseded");
                    println!("claim:{replacement_claim_id}@{replacement_claim_revision} active");
                    println!("relation:{supersedes_relation_id}@{supersedes_relation_revision} supersedes");
                    println!("invalidated dependants: {invalidation_count}");
                },
                "native memory returned an unexpected correction response"
            );
        }
        MemoryCommands::Retract { record, expected_revision } => {
            let record = parse_record_ref(&record)?;
            exec_op!(
                OperatorMemoryCommand::Retract { record, expected_revision },
                MemoryResponse::Retraction { record, revision } => println!("{}@{revision} retracted", record_ref_label(record)),
                "native memory returned an unexpected retraction response"
            );
        }
        MemoryCommands::Purge { subcommand } => match subcommand {
            MemoryPurgeCommands::Preview { record } => {
                let record = parse_record_ref(&record)?;
                exec_op!(
                    OperatorMemoryCommand::PreviewPurge { selector: PurgeSelector::Record { record } },
                    MemoryResponse::PurgePreview { preview_token, target, payloads_to_make_unavailable, invalidation_count, expires_at_ms } => {
                        println!("target: {}", record_ref_label(target));
                        println!("payloads made unavailable: {payloads_to_make_unavailable}");
                        println!("dependants invalidated: {invalidation_count}");
                        println!("expires at (unix ms): {expires_at_ms}");
                        println!("confirm with: miumiu memory purge confirm {preview_token}");
                    },
                    "native memory returned an unexpected purge preview response"
                );
            }
            MemoryPurgeCommands::Confirm { preview_token } => {
                exec_op!(
                    OperatorMemoryCommand::ConfirmPurge { preview_token },
                    MemoryResponse::PurgeCommitted { target, invalidated_count, payloads_made_unavailable } => {
                        println!("{} payload unavailable", record_ref_label(target));
                        println!("payloads made unavailable: {payloads_made_unavailable}");
                        println!("dependants invalidated: {invalidated_count}");
                    },
                    "native memory returned an unexpected purge response"
                );
            }
        },
        MemoryCommands::Feedback { operation_id, case_id, case_revision, kind, candidate, candidate_revision } => {
            let operation_id = parse_operation_id(&operation_id)?;
            let recall_case_id = RecallCaseId(parse_ulid(&case_id, "recall case")?);
            let candidate = match (candidate, candidate_revision) {
                (Some(record), Some(revision)) => Some(RecordRevisionPin { record: parse_record_ref(&record)?, revision }),
                (None, None) => None,
                _ => anyhow::bail!("candidate and candidate-revision must be supplied together"),
            };
            let kind = match kind {
                MemoryFeedbackKindArg::Relevant => RecallFeedbackKind::Relevant,
                MemoryFeedbackKindArg::Irrelevant => RecallFeedbackKind::Irrelevant,
                MemoryFeedbackKindArg::Outdated => RecallFeedbackKind::Outdated,
                MemoryFeedbackKindArg::Unsafe => RecallFeedbackKind::Unsafe,
                MemoryFeedbackKindArg::MissingExpectedRecord => RecallFeedbackKind::MissingExpectedRecord,
            };
            exec_op!(
                OperatorMemoryCommand::RecordRecallFeedback { operation_id, recall_case_id, recall_case_revision: case_revision, candidate, kind },
                MemoryResponse::RecallFeedbackRecorded { feedback } => print_json(&feedback)?,
                "native memory returned an unexpected feedback response"
            );
        }
        MemoryCommands::SourceExport { evidence, output } => {
            let evidence_id = expect_ref!(evidence, Evidence, "source export requires evidence:<ulid>");
            let receipt = operator.download_evidence_source(evidence_id, Path::new(&output)).await?;
            println!(
                "wrote {} verified canonical bytes from {} / {} to {output}",
                receipt.byte_len,
                receipt.source_session_id.as_deref().unwrap_or("unknown-session"),
                receipt.source_run_id.as_deref().unwrap_or("unknown-run")
            );
        }
        MemoryCommands::Reset => unreachable!(),
    }
    Ok(())
}

async fn list_memories(client: &daemon_client::DaemonClient, class: Option<MemoryClass>, json: bool) -> Result<()> {
    let mut query = MemoryListQuery { class, cursor: None, limit: Some(100) };
    let mut memories = Vec::new();
    loop {
        let page = client.memories(&query).await?;
        memories.extend(page.memories);
        match page.next {
            Some(next) => query.cursor = Some(next),
            None => break,
        }
    }
    if json {
        return print_json(&memories);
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

async fn run_session(subcommand: SessionCommands) -> Result<()> {
    let paths = resolve_paths();
    paths.bootstrap_directories()?;
    let client = daemon_client::DaemonClient::connect_or_start(&paths).await?;
    match subcommand {
        SessionCommands::Purge { session, yes } => purge_session(&client, &session, yes).await,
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

fn run_memory_reset(paths: &RuntimePaths) -> Result<()> {
    ensure_memory_cli_database_available(paths)?;
    let workspace_roots = vec![std::env::current_dir()?];
    let preview = preview_memory_reset(paths, &workspace_roots)?;
    println!(
        "This resets the full context store, including original conversation and tool history. Execution identities and effect states remain in runtime state.\ntarget: {}\nold era: {}\nnew era: {}\nentries: {}\nfile bytes: {}\nexpires at (unix ms): {}\nThe old era will be quarantined beside the new store and will not be deleted automatically.\nconfirmation digest: {}",
        preview.canonical_root().display(), preview.old_store_era_id(), preview.new_store_era_id(),
        preview.entry_count(), preview.total_file_bytes(), preview.expires_at_unix_ms(), preview.confirmation_digest()
    );
    print!("Type the full confirmation digest to continue: ");
    io::stdout().flush()?;
    let mut confirmation = String::new();
    io::stdin().read_line(&mut confirmation)?;
    anyhow::ensure!(
        confirmation.trim() == preview.confirmation_digest(),
        "confirmation digest did not match; memory was not reset"
    );
    let receipt = commit_memory_reset(&preview, confirmation.trim(), &workspace_roots)?;
    println!(
        "memory reset committed\nactive era: {}\nquarantine: {}",
        receipt.new_store_era_id(),
        receipt.quarantine_path().display()
    );
    Ok(())
}

fn parse_operation_id(value: &str) -> Result<OperationId> {
    parse_ulid(value, "operation").map(OperationId)
}

fn operation_observed_at_ms(operation_id: OperationId) -> Result<i64> {
    i64::try_from(operation_id.0.timestamp_ms())
        .context("operation ULID timestamp exceeds the supported observation range")
}

fn parse_ulid(value: &str, kind: &str) -> Result<ulid::Ulid> {
    value.parse::<ulid::Ulid>().with_context(|| format!("invalid {kind} ULID `{value}`"))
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

fn ensure_memory_cli_database_available(paths: &RuntimePaths) -> Result<()> {
    let status = service::service_status(paths);
    if status.running {
        let owner = status.pid.map(|pid| format!(" (pid {pid})")).unwrap_or_default();
        anyhow::bail!(
            "the running miumiu service{owner} owns the memory database; ordinary memory commands are forwarded to its authenticated local operator endpoint, while reset requires stopping the service"
        );
    }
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

/// Prints one streamed turn. The first Ctrl-C asks the daemon to cancel the turn and
/// keeps printing until it ends; a second one stops waiting and exits.
async fn print_turn_until_done(
    client: &daemon_client::DaemonClient,
    session_id: &str,
    events: daemon_client::OwnedAgentEvents,
) -> Result<TurnEnd> {
    let output = print_daemon_agent_output(events);
    tokio::pin!(output);
    tokio::select! {
        result = &mut output => return result.map(|()| TurnEnd::Finished),
        signal = tokio::signal::ctrl_c() => signal?,
    }
    eprintln!("\n[cancelling the turn; press Ctrl-C again to stop waiting]");
    client.cancel_chat(session_id).await?;
    tokio::select! {
        result = &mut output => match result {
            Ok(()) => Ok(TurnEnd::Finished),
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

async fn print_daemon_agent_output(mut events: daemon_client::OwnedAgentEvents) -> Result<()> {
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
    fn workflow_json_terminal_safety_and_retry_timestamp_invariants() {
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

        let op_id = OperationId::new();
        let t1 = operation_observed_at_ms(op_id).unwrap();
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(t1, operation_observed_at_ms(op_id).unwrap());
        assert_eq!(t1 as u64, op_id.0.timestamp_ms());
    }

    #[test]
    fn memory_cli_refuses_service_db_and_reads_capability_with_private_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(&paths.pid_file, std::process::id().to_string()).unwrap();
        let err = ensure_memory_cli_database_available(&paths).unwrap_err().to_string();
        assert!(err.contains("owns the memory database") && err.contains("reset requires stopping"));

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
