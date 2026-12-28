use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use futures::StreamExt;
use miumiu::composition::reset;
use miumiu::daemon::service;
use miumiu::transport::cli::{
    parse_args_help, run_chat, CatalogCommands, Cli, Commands, DecisionArg, HarnessCommands,
    InboxCommands, McpCommands, MemoryCommands, ResolutionArg, ServiceCommands, SessionCommands,
    SkillsCommands,
};
use miumiu_client::{
    Answer, Client, Evidence, Forget, ForkRequest, GateCommand, HistoryQuery, Memory, MemoryClass,
    MemoryQuery, Mode, Open, Remember, Resolution, Revise, Scope, Tier,
};
use miumiu_core::permission::InteractionMode;
use plugin_config::RuntimePaths;
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

const MAX_MEMORY_TERMINAL_EXCERPT_CHARS: usize = 1_024;

fn main() {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("--rpc-fd")) {
        use std::os::fd::{FromRawFd, OwnedFd};
        let result = args
            .next()
            .and_then(|fd| fd.to_str()?.parse().ok())
            .filter(|&fd| fd >= 3 && args.next().is_none())
            // SAFETY: before any runtime or threads start, the helper owns
            // the valid non-stdio descriptor inherited from its parent.
            .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0)
            .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
            .context("expected --rpc-fd <fd>")
            .and_then(miumiu::rpc::run_helper);
        match result {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("core failed: {error:#}");
                std::process::exit(1);
            }
        }
    }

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

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("error: failed to start runtime: {error}");
            std::process::exit(1);
        }
    };
    if let Err(error) = runtime.block_on(run(cli)) {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn resolve_paths() -> RuntimePaths {
    let root = std::env::var("MIUMIU_DAEMON_DATA_ROOT")
        .ok()
        .filter(|r| !r.trim().is_empty())
        .unwrap_or_else(RuntimePaths::default_root);
    RuntimePaths::resolve(&root)
}

fn resolve_data_root(data_root: Option<PathBuf>) -> Result<RuntimePaths> {
    match data_root {
        Some(path) => {
            anyhow::ensure!(path.is_absolute(), "--data-root must be an absolute path");
            Ok(RuntimePaths::resolve(
                path.to_str().context("--data-root is not UTF-8")?,
            ))
        }
        None => Ok(resolve_paths()),
    }
}

async fn connect_daemon(data_root: Option<PathBuf>) -> Result<Client> {
    let paths = resolve_data_root(data_root)?;
    if !service::service_status(&paths).running {
        reset::check_store_formats(&paths)?;
    }
    let client = Client::connect_or_start(&paths, &std::env::current_exe()?).await?;
    anyhow::ensure!(
        !client.setup_status().await?.needs_setup,
        "configuration required. Complete setup in MiuMiu Desktop or configure {}",
        paths.config
    );
    Ok(client)
}

fn print_json(value: &impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

async fn run(cli: Cli) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(io::stderr)
        .init();

    match cli.command {
        Commands::Desktop => unreachable!("handled before tokio runtime starts"),
        Commands::Service { subcommand } => run_service(subcommand).await,
        Commands::Config => run_config(),
        Commands::Reset => run_reset(),
        Commands::Harness {
            data_root,
            subcommand,
        } => {
            let client = connect_daemon(data_root).await?;
            match subcommand {
                HarnessCommands::Profiles => print_json(&client.profiles().await?),
                HarnessCommands::Candidates => print_json(&client.candidates().await?),
            }
        }
        Commands::Chat { session, message } => {
            run_chat(&connect_daemon(None).await?, session, message).await
        }
        Commands::Memory { subcommand } => {
            run_memory(&connect_daemon(None).await?, subcommand).await
        }
        Commands::Inbox { subcommand } => {
            run_inbox(
                &connect_daemon(None).await?,
                subcommand.unwrap_or(InboxCommands::List),
            )
            .await
        }
        Commands::Session { subcommand } => {
            run_session(&connect_daemon(None).await?, subcommand).await
        }
        Commands::Mcp {
            subcommand: McpCommands::Status,
        } => run_mcp(&connect_daemon(None).await?).await,
        Commands::Skills {
            subcommand: SkillsCommands::List,
        } => run_skills(&connect_daemon(None).await?).await,
        Commands::Catalog { subcommand } => {
            run_catalog(&connect_daemon(None).await?, subcommand).await
        }
    }
}

/// Prints the outcome; a failed start or stop is an error so the exit code shows it.
fn report_service_status(
    ok: bool,
    yes: &str,
    no: &str,
    pid: Option<u32>,
    reason: Option<String>,
) -> Result<()> {
    let reason = reason.map(|r| format!(": {r}")).unwrap_or_default();
    match (ok, pid) {
        (true, Some(pid)) => println!("{yes} (pid: {pid})"),
        (true, None) => println!("{yes}"),
        (false, _) => anyhow::bail!("{no}{reason}"),
    }
    Ok(())
}

async fn run_service(subcommand: ServiceCommands) -> Result<()> {
    let paths = resolve_paths();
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

async fn run_memory(client: &Client, subcommand: MemoryCommands) -> Result<()> {
    match subcommand {
        MemoryCommands::List { class, json } => {
            list_memories(client, class.map(Into::into), false, json).await?
        }
        MemoryCommands::Review { class, json } => {
            list_memories(client, class.map(Into::into), true, json).await?
        }
        MemoryCommands::Confirm {
            id,
            expected_revision,
            text,
        } => {
            let request = miumiu_client::ConfirmMemory {
                operation: Uuid::new_v4(),
                expected_revision,
                text,
            };
            print_memory(&client.confirm_memory(id, &request).await?);
        }
        MemoryCommands::Show { id, json } => show_memory(client, id, json).await?,
        MemoryCommands::Add {
            class,
            project,
            text,
        } => {
            let request = Remember {
                class: class.into(),
                scope: project.map_or(Scope::Global, Scope::Project),
                text,
                operation: Uuid::new_v4(),
            };
            print_memory(&client.remember(&request).await?);
        }
        MemoryCommands::Edit {
            id,
            text,
            expected_revision,
        } => {
            let request = Revise {
                text,
                expected_revision: revision(client, id, expected_revision).await?,
                operation: Uuid::new_v4(),
            };
            print_memory(&client.revise(id, &request).await?);
        }
        MemoryCommands::Forget {
            id,
            expected_revision,
        } => {
            let request = Forget {
                expected_revision: revision(client, id, expected_revision).await?,
                operation: Uuid::new_v4(),
            };
            let memory = client.forget(id, &request).await?;
            println!("{}@{} forgotten", memory.id, memory.revision);
        }
        MemoryCommands::Clear { yes } => {
            if !yes {
                print!("This clears unconfirmed suggestions. They may be proposed again.\nType `clear` to continue: ");
                io::stdout().flush()?;
                let mut confirmation = String::new();
                io::stdin().read_line(&mut confirmation)?;
                anyhow::ensure!(confirmation.trim() == "clear", "nothing was forgotten");
            }
            let cleared = client.clear_memory().await?;
            println!("{} suggestions cleared", cleared);
        }
    }
    Ok(())
}

async fn revision(client: &Client, id: Uuid, expected: Option<u64>) -> Result<u64> {
    match expected {
        Some(revision) => Ok(revision),
        None => Ok(client.memory(id).await?.memory.revision),
    }
}

async fn list_memories(
    client: &Client,
    class: Option<MemoryClass>,
    review: bool,
    json: bool,
) -> Result<()> {
    use miumiu_client::DistillationState;
    use serde::ser::{SerializeSeq, Serializer};
    let mut query = MemoryQuery {
        review,
        class,
        after: None,
        limit: Some(100),
    };
    let mut page = client.memories(&query).await?;
    let mut serializer = serde_json::Serializer::pretty(io::stdout());
    let mut output = if json {
        Some(serializer.serialize_seq(None)?)
    } else {
        match page.distillation {
            DistillationState::Disabled => eprintln!("Memory distillation is off."),
            DistillationState::Unrouted => {
                eprintln!("No route is trusted for memory distillation.")
            }
            DistillationState::Active => {}
        }
        if page.memories.is_empty() {
            println!("No memories.");
        }
        None
    };
    loop {
        for memory in &page.memories {
            match &mut output {
                Some(seq) => seq.serialize_element(memory)?,
                None => print_memory(memory),
            }
        }
        let Some(next) = page.next else { break };
        query.after = Some(next);
        page = client.memories(&query).await?;
    }
    if let Some(seq) = output {
        seq.end()?;
        println!();
    }
    Ok(())
}

async fn show_memory(client: &Client, id: Uuid, json: bool) -> Result<()> {
    let detail = client.memory(id).await?;
    if json {
        return print_json(&detail);
    }
    print_memory(&detail.memory);
    if detail.memory.forgotten {
        println!("  (forgotten)");
    }
    for (source, evidence) in detail.memory.sources.iter().zip(&detail.evidence) {
        let text = match evidence {
            Evidence::Expired(at) => format!("expired at {at}"),
            Evidence::Available(entry) => serde_json::to_string(&entry.content)?,
        };
        println!(
            "  from {}#{}: {}",
            source.session,
            source.seq,
            terminal_safe_bounded(&text, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
        );
    }
    Ok(())
}

fn print_memory(memory: &Memory) {
    let class = match memory.class {
        MemoryClass::Personal => "personal",
        MemoryClass::Knowledge => "knowledge",
        MemoryClass::Feedback => "feedback",
        MemoryClass::Project => "project",
    };
    let tier = match memory.tier {
        Tier::OwnerStated => "owner_stated",
        Tier::OwnerConfirmed => "owner_confirmed",
        Tier::Observed => "observed",
        Tier::Inferred => "inferred",
    };
    let scope = match &memory.scope {
        Scope::Global => "global".to_owned(),
        Scope::Project(id) => format!(
            "project {}",
            terminal_safe_bounded(id, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
        ),
    };
    println!(
        "{}@{} [{class}, {tier}, {scope}] {}",
        memory.id,
        memory.revision,
        terminal_safe_bounded(&memory.text, MAX_MEMORY_TERMINAL_EXCERPT_CHARS)
    );
}

async fn run_inbox(client: &Client, subcommand: InboxCommands) -> Result<()> {
    let (id, command) = match subcommand {
        InboxCommands::List => {
            let snapshot = tokio::time::timeout(
                std::time::Duration::from_secs(45),
                client.inbox(None).next(),
            )
            .await
            .context("timed out reading the inbox")?
            .context("inbox closed")??;
            return print_json(&snapshot.data.gates);
        }
        InboxCommands::Answer {
            gate,
            revision,
            decision,
            text,
        } => {
            let answer = match decision {
                Some(DecisionArg::Accept) => Answer::Accept,
                Some(DecisionArg::AcceptForSession) => Answer::AcceptForSession,
                Some(DecisionArg::Decline) => Answer::Decline,
                Some(DecisionArg::Cancel) => Answer::Cancel,
                None => Answer::Text(text.context("a text answer is required")?),
            };
            (gate, GateCommand::Answer { revision, answer })
        }
        InboxCommands::Resolve {
            gate,
            evidence,
            resolution,
        } => {
            let resolution = match resolution {
                ResolutionArg::Applied => Resolution::Applied,
                ResolutionArg::Absent => Resolution::Absent,
                ResolutionArg::AbandonedWithRisk => Resolution::AbandonedWithRisk,
            };
            (
                gate,
                GateCommand::Resolve {
                    evidence,
                    resolution,
                },
            )
        }
    };
    client
        .gate(id, &command)
        .await
        .context("could not close gate. Check the current revision with `miumiu inbox`")?;
    println!("Closed gate {id}");
    Ok(())
}

async fn run_session(client: &Client, subcommand: SessionCommands) -> Result<()> {
    match subcommand {
        SessionCommands::List => print_json(&client.sessions().await?),
        SessionCommands::Show { session, before } => {
            let view = client.session(session).await?;
            let history = client
                .history(
                    session,
                    &HistoryQuery {
                        before,
                        limit: None,
                    },
                )
                .await?;
            print_json(&json!({"session":view, "history":history}))
        }
        SessionCommands::Fork { session, at } => {
            let fork = client
                .open(&Open {
                    fork: Some(ForkRequest { session, at: Some(at) }),
                    options: None,
                })
                .await?;
            println!("{fork}");
            Ok(())
        }
        SessionCommands::Purge { session, yes } => purge_session(client, session, yes).await,
        SessionCommands::Mode {
            session,
            mode,
            plan,
        } => {
            let ceiling = client.session(session).await?.head.ceiling;
            let mode = Mode {
                runtime: Some(mode.runtime_mode().unwrap_or(ceiling.runtime)),
                interaction: Some(if plan {
                    InteractionMode::Plan
                } else {
                    ceiling.interaction
                }),
            };
            let result = client.change_mode(session, &mode).await?;
            anyhow::ensure!(
                result == miumiu_client::ModeChange::Applied,
                "changing this mode requires a new session"
            );
            print_json(&client.session(session).await?.mode)
        }
    }
}

async fn purge_session(client: &Client, session: Uuid, yes: bool) -> Result<()> {
    let preview = client.preview_purge(session).await?;
    println!(
        "Purging {} erases the following sessions and sourced memories.",
        preview.root
    );
    for id in &preview.sessions {
        println!("  session {id}");
    }
    for (id, revision) in &preview.memories {
        println!("  memory {id}@{revision}");
    }
    for fork in &preview.forks {
        println!("Fork {fork} keeps its own copy.");
    }
    anyhow::ensure!(
        preview.blocked.is_empty(),
        "purge blocked by {:?}",
        preview.blocked
    );
    let prefix = preview.digest.get(..8).unwrap_or(&preview.digest);
    if !yes {
        print!("Type `{prefix}` or `purge` to purge it: ");
        io::stdout().flush()?;
        let mut confirmation = String::new();
        io::stdin().read_line(&mut confirmation)?;
        let typed = confirmation.trim();
        anyhow::ensure!(typed == "purge" || typed == prefix, "nothing was purged");
    }
    let receipt = client.purge(session, preview.digest).await?;
    anyhow::ensure!(receipt.purged, "purge was not confirmed");
    println!(
        "Purged {}. {} memories erased.",
        receipt.root,
        receipt.memories.len()
    );
    Ok(())
}

fn run_reset() -> Result<()> {
    let paths = resolve_paths();
    let status = service::service_status(&paths);
    if status.running {
        let owner = status
            .pid
            .map(|pid| format!(" (pid {pid})"))
            .unwrap_or_default();
        anyhow::bail!(
            "the miumiu service{owner} is running; stop it with `miumiu service stop` first"
        );
    }
    println!(
        "This moves all sessions, memories, projects and layout state from {} to {}.\nThe next start begins with an empty {} store. Config, skills and workspace files stay.",
        paths.state_dir, paths.retired_dir, reset::STORE_FORMAT_ID
    );
    print!("Type `reset` to continue: ");
    io::stdout().flush()?;
    let mut confirmation = String::new();
    io::stdin().read_line(&mut confirmation)?;
    anyhow::ensure!(confirmation.trim() == "reset", "nothing was reset");
    let retired = reset::retire_state(&paths)?;
    println!(
        "Old state moved to {}. Delete it when you no longer need it.",
        retired.display()
    );
    Ok(())
}

async fn run_mcp(client: &Client) -> Result<()> {
    let statuses = client.bootstrap().await?.mcp;
    if statuses.is_empty() {
        println!("No MCP servers configured.");
    } else {
        for s in statuses {
            println!(
                "{}\t{}\t{} tool(s){}",
                terminal_safe(&s.server_name),
                if s.connected { "connected" } else { "failed" },
                s.tool_count,
                s.error
                    .as_ref()
                    .map(|e| format!("\t{}", terminal_safe(e)))
                    .unwrap_or_default()
            );
        }
    }
    Ok(())
}

async fn run_skills(client: &Client) -> Result<()> {
    let skills = client.bootstrap().await?.skills;
    if skills.is_empty() {
        println!("No skills loaded.");
    } else {
        for s in skills {
            println!(
                "{}\t{}\t{} script(s)\t{}",
                terminal_safe(&s.id),
                terminal_safe(&s.name),
                s.scripts.len(),
                terminal_safe(&s.root_path)
            );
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
        format!(
            "{} … [truncated; {} bytes]",
            terminal_safe(&prefix),
            value.len()
        )
    } else {
        terminal_safe(value)
    }
}

async fn run_catalog(client: &Client, subcommand: CatalogCommands) -> Result<()> {
    match subcommand {
        CatalogCommands::Show { provider } => {
            print_json(&client.catalog(provider.as_deref()).await?)
        }
        CatalogCommands::Refresh => print_json(&client.refresh_catalog().await?),
        CatalogCommands::Reset => print_json(&client.reset_catalog().await?),
        CatalogCommands::Diff => print_json(&client.diff_catalog().await?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_config::load_daemon_config;

    #[test]
    fn terminal_safety_invariants() {
        let safe = terminal_safe("v1\nserver\x1b]8;;https://example.invalid\x07link\x1b]8;;\x07");
        assert_eq!(
            safe,
            "v1\\nserver\\u{1b}]8;;https://example.invalid\\u{7}link\\u{1b}]8;;\\u{7}"
        );
        assert!(!safe.chars().any(char::is_control));

        let truncated = terminal_safe_bounded(
            &format!(
                "{}\x1b]52;c;secret\x07tail",
                "x".repeat(MAX_MEMORY_TERMINAL_EXCERPT_CHARS + 32)
            ),
            MAX_MEMORY_TERMINAL_EXCERPT_CHARS,
        );
        assert!(
            truncated.contains("[truncated;")
                && truncated.len() < MAX_MEMORY_TERMINAL_EXCERPT_CHARS + 128
        );
        assert!(!truncated.chars().any(char::is_control) && !truncated.contains("secret"));
    }

    #[test]
    fn daemon_config_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(dir.path().to_string_lossy().as_ref());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            &paths.config,
            serde_json::to_vec(&json!({"daemon":{"port":43141,"authToken":"local-secret"}}))
                .unwrap(),
        )
        .unwrap();
        let daemon = load_daemon_config(&paths).unwrap();
        assert_eq!(
            (daemon.port, daemon.effective_auth_token().as_deref()),
            (43141, Some("local-secret"))
        );
    }
}
