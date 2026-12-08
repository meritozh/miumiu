use std::future::Future;
use std::path::Path;

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

use crate::daemon::protocol::{path_segment, DaemonBootstrap, SessionCommand, SessionCommandRequest};
use crate::llm::registry::{KeySource, ModelSource};
use crate::llm::types::{ProviderId, RouteConfig};
use crate::memory::system::{MemoryCitation, MemoryResponse, OperatorMemoryCommand};
use crate::runtime::conversation::{
    ConversationDisposition, ConversationEvent, ConversationItemContent, ConversationTurnRecord,
    NoticeLevel,
};
use crate::runtime::memory_record::{
    inspected_record_revision, parse_record_ref, record_ref_label,
};
use miumiu_contracts::progress::{TaskKind, TaskStatus};

use super::slash::{SlashCommand, SlashEntry, SlashEntryKind, SlashRegistry};
use super::state::{AppEvent, ChatTuiApp, FocusPane, PendingOp, SessionPickerEntry};
use super::support::{char_byte_index, load_skill_entries, truncate};

const MAX_FILE_COMPLETIONS: usize = 50;
const MAX_GRAPH_LIST_LIMIT: usize = 50;
const DEFAULT_GRAPH_LIST_LIMIT: usize = 20;
const MAX_GRAPH_EVENT_LIMIT: usize = 50;
const DEFAULT_GRAPH_EVENT_LIMIT: usize = 12;
const MAX_GRAPH_GOAL_BYTES: usize = 32 * 1024;
const MAX_GRAPH_JSON_BYTES: usize = 64 * 1024;
const MAX_GRAPH_IDENTIFIER_BYTES: usize = 256;

const GRAPH_COMMAND_HELP: &str = "\
Graph workflow commands:
/graph list [limit]
/graph inspect <run-id> [event-limit]
/graph goal <goal> [--inputs <json-object>]
/graph cancel <run-id>
/graph suspend <run-id> [reason-json]
/graph resume <run-id>
/graph approve <run-id> [approve|reject] [payload-json]
/graph effect <run-id> committed <output-json> [--receipt <id>]
/graph effect <run-id> not-committed [retry|fail]

Limits: list <= 50, inspect events <= 50, goal <= 32 KiB, JSON <= 64 KiB.";

const TEMPLATE_COMMAND_HELP: &str = "\
Published graph template commands:
/template list [template-id]
/template run <template-id> latest [--inputs <json-object>]
/template run <template-id> version <number> [--inputs <json-object>]

Only published immutable versions are runnable.";

#[derive(Debug, PartialEq)]
enum DaemonUiRequest {
    Get {
        path: String,
        query: Vec<(String, String)>,
    },
    Post {
        path: String,
        body: Value,
    },
}

struct FileReferenceQuery {
    query: String,
    start: usize,
    end: usize,
}

impl ChatTuiApp {
    fn show_context_page(&mut self, text: &str) {
        self.push_system_message(text);
        if let Some(block) = super::timeline::build_timeline(&self.conversation).last() {
            self.expansion_overrides.insert(block.key.clone(), true);
        }
    }

    fn require_idle(&mut self, msg: &str) -> bool {
        if self.is_pending() {
            self.push_system_message(msg);
            false
        } else {
            true
        }
    }

    async fn post_session_json<R: DeserializeOwned, B: Serialize>(
        &self,
        suffix: &str,
        body: &B,
    ) -> Result<R> {
        let seg = path_segment(&self.active_session).unwrap_or_else(|_| self.active_session.clone());
        self.daemon
            .post_json(&format!("/v1/sessions/{seg}/{suffix}"), body)
            .await
    }

    fn spawn_daemon_op<F>(&mut self, fut: F)
    where
        F: Future<Output = Result<String>> + Send + 'static,
    {
        let operation_id = self.next_op_id();
        self.pending_op = Some(PendingOp::Daemon(operation_id));
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let result = fut.await.map_err(|e| e.to_string());
            let _ = events_tx
                .send(AppEvent::DaemonResult {
                    operation_id,
                    result,
                })
                .await;
        });
    }

    async fn harness_command(&mut self, input: &str) -> Result<String> {
        use crate::daemon::client::ChatSubmission;
        use crate::daemon::harness::BoundCommand;
        use crate::harness::{
            inbox::InputKind, ledger::ControlReceipt, HarnessSelection, RoutingDecision,
        };

        let (action, args) = split_command_head(input);
        let args = args.trim();
        let session = &self.active_session;
        let value = match action {
            "" | "show" => {
                let view = self.daemon.session_harness(session).await?;
                self.inspected_attempt = view
                    .latest
                    .as_ref()
                    .and_then(|run| run.key.clone().map(|key| (key, run.control_revision)));
                serde_json::to_value(view)?
            }
            "control" => {
                let (key, revision) = self
                    .inspected_attempt
                    .clone()
                    .context("Inspect an attempt with /harness show before controlling it.")?;
                let receipt: ControlReceipt = self
                    .daemon
                    .post_json(
                        "/v1/harness/attempts/control",
                        &BoundCommand::observed(key, revision, serde_json::from_str(args)?),
                    )
                    .await?;
                serde_json::to_value(receipt)?
            }
            "prefer" => {
                let profile = (!args.is_empty() && args != "auto").then_some(args);
                self.daemon.prefer_harness(session, profile).await?;
                return Ok("Session preference updated.".into());
            }
            "next-json" => {
                self.next_harness = serde_json::from_str(args)?;
                serde_json::to_value(&self.next_harness)?
            }
            "next" => {
                let (profile, checkout) = split_command_head(args);
                anyhow::ensure!(!profile.is_empty(), "Usage: /harness next <profile|auto> [checkout]");
                let checkout = checkout.trim();
                self.next_harness = HarnessSelection {
                    fixed: (profile != "auto").then(|| profile.into()),
                    read_only: !checkout.is_empty(),
                    workspace: (!checkout.is_empty()).then(|| checkout.into()),
                    ..Default::default()
                };
                serde_json::to_value(&self.next_harness)?
            }
            "candidates" => {
                let decision: RoutingDecision = self
                    .daemon
                    .post_json("/v1/harness/candidates", &self.next_harness)
                    .await?;
                serde_json::to_value(decision)?
            }
            "goals" => {
                let url = format!("/v1/sessions/{}/goals", path_segment(session)?);
                self.daemon.get_json(&url, &[]).await?
            }
            "followup" | "steer" | "inject" => {
                anyhow::ensure!(!args.is_empty(), "Enter the text to deliver.");
                let mut request = ChatSubmission::new(args.into(), args.into());
                request.input_kind = match action {
                    "steer" => InputKind::Steer,
                    "inject" => InputKind::Inject,
                    _ => InputKind::Followup,
                };
                if request.input_kind == InputKind::Followup {
                    request.harness = std::mem::take(&mut self.next_harness);
                }
                self.retry_submission = Some(request.clone());
                self.daemon.admit_chat(session, &request).await?
            }
            "retry" => {
                let request = self
                    .retry_submission
                    .as_ref()
                    .context("No previous submission in this session.")?;
                self.daemon.admit_chat(session, request).await?
            }
            _ => {
                return Ok(concat!(
                    "/harness show | prefer <profile|auto> | next <profile|auto> [checkout] | ",
                    "next-json <selection> | candidates | goals | control <action JSON> | ",
                    "followup <text> | steer <text> | inject <text> | retry"
                )
                .into())
            }
        };
        Ok(serde_json::to_string_pretty(&value)?)
    }

    pub(crate) async fn handle_command(&mut self, input: &str) {
        let (token, tail) = split_command_head(input);
        let command = token.trim_start_matches('/');
        let Some(entry) = self.slash_registry.find_exact(command).cloned() else {
            self.push_system_message(&format!("Unknown command: /{command}. Try /help"));
            return;
        };

        let trimmed = tail.trim();
        match entry.kind {
            SlashEntryKind::Command(SlashCommand::Help) => {
                let help = self.help_text();
                self.push_system_message(&help);
            }
            SlashEntryKind::Command(SlashCommand::Harness) => {
                let result = self.harness_command(trimmed).await;
                self.push_system_message(&result.unwrap_or_else(|e| e.to_string()));
            }
            SlashEntryKind::Command(SlashCommand::Model) => self.handle_model_command(trimmed).await,
            SlashEntryKind::Command(SlashCommand::Abort) => self.handle_abort_command().await,
            SlashEntryKind::Command(SlashCommand::Panel) => {
                self.toggle_panel();
                let state = if self.panel_visible { "shown" } else { "hidden" };
                self.push_system_message(&format!("Details panel {state}."));
            }
            SlashEntryKind::Command(SlashCommand::Status) => self.handle_status_command().await,
            SlashEntryKind::Command(SlashCommand::Memory) => self.handle_memory_command(trimmed).await,
            SlashEntryKind::Command(SlashCommand::Logs) => self.handle_logs_command(trimmed).await,
            SlashEntryKind::Command(SlashCommand::Reload) => self.handle_reload_command().await,
            SlashEntryKind::Command(SlashCommand::Tasks) => self.handle_tasks_command(),
            SlashEntryKind::Command(SlashCommand::Sessions) => self.handle_sessions_command().await,
            SlashEntryKind::Command(SlashCommand::Export) => self.handle_export_command(trimmed).await,
            SlashEntryKind::Command(SlashCommand::Undo) => self.handle_undo_command().await,
            SlashEntryKind::Command(SlashCommand::Redo) => self.handle_redo_command().await,
            SlashEntryKind::Command(SlashCommand::Compact) => self.handle_compact_command().await,
            SlashEntryKind::Command(SlashCommand::Thinking) => {
                self.thinking_visible = !self.thinking_visible;
                let state = if self.thinking_visible { "shown" } else { "hidden" };
                self.push_system_message(&format!("Reasoning blocks are now {state}."));
            }
            SlashEntryKind::Command(SlashCommand::Providers) => self.handle_providers_command(),
            SlashEntryKind::Command(SlashCommand::Models) => self.handle_models_command(trimmed),
            SlashEntryKind::Command(SlashCommand::Exit) => self.should_quit = true,
            SlashEntryKind::Command(SlashCommand::Clear) => {
                if let Err(error) = self.post_session_json::<Value, _>("clear", &json!({})).await {
                    self.push_system_message(&format!("Could not clear the conversation: {error}"));
                    return;
                }
                self.conversation.clear();
                self.activity.clear();
                self.redo_inputs.clear();
                self.expansion_overrides.clear();
                self.selected_block = None;
                self.push_durable_notice("Transcript cleared and agent history reset.", NoticeLevel::Info).await;
            }
            SlashEntryKind::Command(SlashCommand::New) => {
                let new_id = uuid::Uuid::new_v4().to_string();
                self.switch_to_session(&new_id, true).await;
            }
            SlashEntryKind::Command(SlashCommand::Session) => self.handle_session_command(trimmed).await,
            SlashEntryKind::Command(SlashCommand::Tools) => {
                let body = self
                    .tools
                    .iter()
                    .map(|t| format!("- {}: {}", t.name, t.description))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&body);
            }
            SlashEntryKind::Command(SlashCommand::Tool) => match self.tools.iter().find(|t| t.name == trimmed) {
                Some(tool) => {
                    let schema = serde_json::to_string_pretty(&tool.parameters_schema).unwrap_or_default();
                    self.push_system_message(&format!("{}\n{}\n{}", tool.name, tool.description, schema));
                }
                None => self.push_system_message(&format!("Unknown tool: {trimmed}")),
            },
            SlashEntryKind::Command(SlashCommand::Agents) => {
                let body = self.agents.iter().map(|a| format!("- {a}")).collect::<Vec<_>>().join("\n");
                self.push_system_message(&body);
            }
            SlashEntryKind::Command(SlashCommand::Agent) => match trimmed {
                "" => self.push_system_message("Usage: /agent <name|off>"),
                "off" => self.apply_agent_target(None),
                name => self.apply_agent_target(Some(name.to_string())),
            },
            SlashEntryKind::Command(SlashCommand::Skills) => {
                if self.skills.is_empty() {
                    self.push_system_message("No skills found.");
                } else {
                    let body = self
                        .skills
                        .iter()
                        .map(|s| format!("- /{}: {}", s.name, s.preview))
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_system_message(&body);
                }
            }
            SlashEntryKind::Command(SlashCommand::Skill) => match trimmed {
                "" => self.push_system_message("Usage: /skill <name|off>"),
                "off" => {
                    self.active_skill = None;
                    self.push_system_message("Cleared active skill.");
                }
                name => match self.skills.iter().find(|s| s.name == name) {
                    Some(skill) => {
                        self.active_skill = Some(skill.name.clone());
                        self.push_system_message(&format!(
                            "Activated skill '{}' from {}",
                            skill.name,
                            skill.path.display()
                        ));
                    }
                    None => self.push_system_message(&format!("Unknown skill: {name}")),
                },
            },
            SlashEntryKind::Skill { skill_name } => match trimmed {
                "" => {
                    self.active_skill = Some(skill_name.clone());
                    self.push_system_message(&format!("Activated skill '/{skill_name}'"));
                }
                prompt => self.start_slash_skill_turn(skill_name, prompt.to_string()).await,
            },
            SlashEntryKind::Command(SlashCommand::Workflows) => {
                if self.rhai_workflows.is_empty() {
                    self.push_system_message(
                        "No Rhai workflow scripts found. Place .rhai files in your workflows directory.",
                    );
                } else {
                    let body = self
                        .rhai_workflows
                        .iter()
                        .map(|s| format!("- {} ({})", s.name, s.path))
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_system_message(&format!("Rhai workflows:\n{body}"));
                }
            }
            SlashEntryKind::Command(SlashCommand::Workflow) => {
                if trimmed.is_empty() {
                    self.push_system_message("Usage: /workflow <name>  — run a Rhai workflow script");
                } else {
                    self.start_workflow_run(trimmed.to_string());
                }
            }
            SlashEntryKind::Command(SlashCommand::History) => self.handle_history_command(trimmed).await,
            SlashEntryKind::Command(SlashCommand::Source) => self.handle_source_command(tail).await,
            SlashEntryKind::Command(SlashCommand::Graph) => self.run_ui_command(
                parse_graph_command(tail, &self.active_session),
                GRAPH_COMMAND_HELP,
                format!("/graph {tail}"),
            ),
            SlashEntryKind::Command(SlashCommand::Template) => self.run_ui_command(
                parse_template_command(tail, &self.active_session),
                TEMPLATE_COMMAND_HELP,
                format!("/template {tail}"),
            ),
        }
    }

    fn help_text(&self) -> String {
        let mut commands = self
            .slash_registry
            .entries()
            .iter()
            .filter_map(|entry| match entry.kind {
                SlashEntryKind::Command(_) => Some(format!(
                    "/{:<12} {}",
                    if entry.accepts_argument {
                        format!("{} …", entry.name)
                    } else {
                        entry.name.clone()
                    },
                    entry.description
                )),
                SlashEntryKind::Skill { .. } => None,
            })
            .collect::<Vec<_>>();
        commands.dedup();
        let skill_hint = if self.skills.is_empty() {
            "No loaded skills.".to_string()
        } else {
            format!("{} loaded skill slash command(s). Type /skills to inspect them.", self.skills.len())
        };
        format!(
            "Commands:\n{}\n\nKeyboard: Ctrl+P actions, Ctrl+B runtime details, Ctrl+O fold operations, Ctrl+T thinking. Esc closes the innermost surface, aborts active work, or asks for unmodified Enter confirmation before clearing a draft. Ctrl+C aborts without quitting, asks for unmodified Enter confirmation before clearing an idle draft, or asks for one before quitting from an idle empty composer.\nEditing: Shift+Enter newline where supported, Up/Down history, Ctrl+A/E move, Ctrl+W/U/K delete.\nInline: @agent routes, @path attaches file context, !cmd runs shell when the active profile includes process/shell.\n\n{skill_hint}",
            commands.join("\n")
        )
    }

    async fn handle_history_command(&mut self, tail: &str) {
        let result: Result<String> = async {
            let after = if tail.is_empty() { 0 } else { tail.parse::<u64>()? };
            let page: mmdb::context::HistoryPage = serde_json::from_value(
                self.daemon
                    .post_json::<Value, _>(
                        "/context/read",
                        &crate::runtime::context::ContextReadRequest::History {
                            session: self.active_session.clone(),
                            after,
                            limit: 20,
                        },
                    )
                    .await?,
            )?;
            let rows = page
                .entries
                .iter()
                .filter_map(|header| {
                    header.history.as_ref().map(|h| {
                        format!("{}  {:?}  {} bytes", h.sequence, h.kind, header.payload.bytes)
                    })
                })
                .collect::<Vec<_>>();
            Ok(format!(
                "{}\nRead: /source <sequence> [offset]\nNext history position: {:?}",
                rows.join("\n"),
                page.next_sequence
            ))
        }
        .await;
        self.show_context_page(&result.unwrap_or_else(|e| format!("History read failed: {e}")));
    }

    async fn handle_source_command(&mut self, tail: &str) {
        let result: Result<String> = async {
            let mut args = tail.split_whitespace();
            let sequence = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("Usage: /source <sequence> [offset]"))?
                .parse::<u64>()?;
            let offset = args.next().map(str::parse::<u64>).transpose()?.unwrap_or(0);
            anyhow::ensure!(args.next().is_none(), "Usage: /source <sequence> [offset]");
            let source: crate::daemon::protocol::ContextTextResponse = self
                .daemon
                .post_json(
                    "/context/source-text",
                    &crate::daemon::protocol::ContextTextRequest {
                        session: self.active_session.clone(),
                        sequence,
                        offset,
                        limit: 8192,
                    },
                )
                .await?;
            Ok(format!(
                "Source {sequence} at byte {offset}:\n{}\nNext offset: {:?}",
                source.text, source.next_offset
            ))
        }
        .await;
        self.show_context_page(&result.unwrap_or_else(|e| format!("Source read failed: {e}")));
    }

    fn run_ui_command(
        &mut self,
        parsed: Result<Option<DaemonUiRequest>>,
        help: &str,
        input: String,
    ) {
        let request = match parsed {
            Ok(Some(req)) => req,
            Ok(None) => {
                self.push_system_message(help);
                return;
            }
            Err(error) => {
                self.push_system_message(&format!("{error}\n\n{help}"));
                return;
            }
        };
        if !self.require_idle("A turn is already running. Wait for it to finish.") {
            return;
        }
        let daemon = self.daemon.clone();
        let session_id = self.active_session.clone();
        let events_tx = self.events_tx.clone();
        self.spawn_daemon_op(async move {
            match request {
                DaemonUiRequest::Get { path, query } => {
                    let query = query
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.clone()))
                        .collect::<Vec<_>>();
                    let value: Value = daemon.get_json(&path, &query).await?;
                    let text = serde_json::to_string_pretty(&value)?;
                    Ok(if path.starts_with("/graph/runs/") {
                        format!("Graph run snapshot\n{text}")
                    } else {
                        text
                    })
                }
                DaemonUiRequest::Post { path, body } => {
                    let value: Value = daemon.post_json(&path, &body).await?;
                    if let Some(run_id) = value.pointer("/run/runId").and_then(Value::as_str) {
                        let turn: ConversationTurnRecord = daemon
                            .post_json(
                                &format!("/v1/sessions/{}/commands", path_segment(&session_id)?),
                                &SessionCommandRequest {
                                    operation_id: uuid::Uuid::new_v4().to_string(),
                                    command: SessionCommand::GraphSnapshot {
                                        run_id: run_id.to_string(),
                                        input,
                                    },
                                },
                            )
                            .await?;
                        let _ = events_tx
                            .send(AppEvent::Conversation(ConversationEvent::TurnStarted {
                                session_id,
                                run_id: turn.run_id.clone(),
                                turn,
                            }))
                            .await;
                        Ok(String::new())
                    } else {
                        Ok(serde_json::to_string_pretty(&value)?)
                    }
                }
            }
        });
    }

    pub(crate) async fn handle_abort_command(&mut self) {
        if !self.is_pending() {
            self.push_system_message("No turn is currently running.");
            return;
        }
        if !matches!(self.pending_op, Some(PendingOp::Turn(_))) {
            self.push_system_message(
                "The current daemon operation cannot be cancelled; waiting for its result.",
            );
            return;
        }
        match self.daemon.cancel_chat(&self.active_session).await {
            Ok(()) => {
                self.finish_streaming_assistant();
                self.push_system_message("Abort requested for the current daemon-owned turn.");
            }
            Err(error) => self.push_system_message(&format!("Abort failed: {error}")),
        }
    }

    async fn handle_status_command(&mut self) {
        let bootstrap = match self.daemon.bootstrap().await {
            Ok(bootstrap) => bootstrap,
            Err(error) => {
                self.push_system_message(&format!("Could not read daemon status: {error}"));
                return;
            }
        };
        let model = self
            .active_chat_model()
            .unwrap_or_else(|| "not configured".to_string());
        let enabled_providers = self.providers.iter().filter(|p| p.enabled).count();
        let connected_mcp = bootstrap.mcp.iter().filter(|s| s.connected).count();
        let mcp_tools: usize = bootstrap.mcp.iter().map(|s| s.tool_count).sum();
        let metrics = &bootstrap.metrics;
        let named_sessions = bootstrap.sessions.len();
        let running_tasks = self
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Running)
            .count();
        let running_sub_agents = self
            .sub_agents
            .iter()
            .filter(|a| {
                matches!(
                    a.status,
                    crate::agent::subagent::SubAgentStatus::Spawning
                        | crate::agent::subagent::SubAgentStatus::Running
                )
            })
            .count();
        let fp = &bootstrap.feature_snapshot;
        let feature_ids = fp
            .grants
            .values()
            .map(|g| g.feature.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let body = format!(
            "Bundle: {}\nProfile: {} r{} ({})\nFeatures: {feature_ids}\nSession: {}\nModel: {model}\nAgent: {}\nSkill: {}\nProviders: {enabled_providers}/{} enabled\nMCP: {connected_mcp}/{} connected, {mcp_tools} tool(s)\nWorkflows: {} Rhai script(s)\nTasks: {running_tasks} running, {} visible\nSub-agents: {running_sub_agents} running, {} visible\nSessions: {} named, {} total\nMetrics: {} turn(s), {} active, {} tool call(s), {} memory write(s), {}s uptime",
            bootstrap.bundle_name,
            fp.profile_id,
            fp.profile_revision,
            fp.digest,
            self.active_session,
            self.active_agent.as_deref().map_or_else(|| "@main".to_string(), |a| format!("@{a}")),
            self.active_skill.as_deref().unwrap_or("none"),
            self.providers.len(),
            bootstrap.mcp.len(),
            bootstrap.rhai_workflows.len(),
            self.tasks.len(),
            self.sub_agents.len(),
            named_sessions,
            named_sessions + 1,
            metrics.turns_processed,
            metrics.active_turns,
            metrics.tool_calls,
            metrics.memory_writes,
            metrics.uptime_secs,
        );
        self.push_system_message(&body);
    }

    async fn handle_memory_command(&mut self, query: &str) {
        if query.is_empty() || query == "retract" {
            self.push_system_message("Usage: /memory <query> | /memory retract <typed-id>");
            return;
        }
        if let Some(id) = query.strip_prefix("retract ").map(str::trim) {
            let record = match parse_record_ref(id) {
                Ok(record) => record,
                Err(error) => {
                    self.push_system_message(&format!("Memory id is invalid: {error}"));
                    return;
                }
            };
            let inspected = match self
                .daemon
                .execute_memory(&OperatorMemoryCommand::Inspect {
                    record,
                    revision: None,
                })
                .await
            {
                Ok(MemoryResponse::Inspected { record }) => record,
                Ok(_) => {
                    self.push_system_message("Memory inspect returned an unexpected response.");
                    return;
                }
                Err(error) => {
                    self.push_system_message(&format!("Memory inspect failed: {error}"));
                    return;
                }
            };
            match self
                .daemon
                .execute_memory(&OperatorMemoryCommand::Retract {
                    record,
                    expected_revision: inspected_record_revision(&inspected),
                })
                .await
            {
                Ok(MemoryResponse::Retraction { record, revision }) => {
                    self.push_system_message(&format!(
                        "Retracted {} at revision {revision}. This is not erasure: immutable evidence and audit history remain available; use purge preview/confirm for privacy removal.",
                        record_ref_label(record)
                    ));
                }
                Ok(_) => {
                    self.push_system_message("Memory retract returned an unexpected response.")
                }
                Err(error) => self.push_system_message(&format!("Memory retract failed: {error}")),
            }
            return;
        }

        match self
            .daemon
            .execute_memory(&OperatorMemoryCommand::Recall {
                query: query.to_string(),
                limit: 10,
            })
            .await
        {
            Ok(MemoryResponse::Recall { batch }) if batch.citations.is_empty() => {
                self.push_system_message("No matching memories found.");
            }
            Ok(MemoryResponse::Recall { batch }) => {
                let body = batch
                    .citations
                    .iter()
                    .map(format_memory_search_result)
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&format!("Memory recall case {}:\n{body}", batch.case_id));
            }
            Ok(_) => self.push_system_message("Memory recall returned an unexpected response."),
            Err(error) => self.push_system_message(&format!("Memory recall failed: {error}")),
        }
    }

    async fn handle_logs_command(&mut self, tail: &str) {
        let (kind, limit) = parse_log_args(tail);
        let logs: crate::daemon::protocol::RecentLogs =
            match self.daemon.get_json("/v1/logs", &[("limit", limit.to_string())]).await {
                Ok(logs) => logs,
                Err(error) => {
                    self.push_system_message(&format!("Log query failed: {error}"));
                    return;
                }
            };
        let suffix_err = |status: &str, err: Option<&str>, width| match err {
            Some(e) => format!("{status} ({})", truncate(e, width)),
            None => status.to_string(),
        };
        match kind {
            "turns" if logs.turns.is_empty() => self.push_system_message("No chat turns recorded yet."),
            "turns" => {
                let body = logs
                    .turns
                    .iter()
                    .map(|t| {
                        format!(
                            "- {}  {:<12}  session={}  {}",
                            short_id(&t.turn_id),
                            suffix_err(&t.status, t.error.as_deref(), 42),
                            short_id(&t.session_id),
                            format_ts(t.started_at_ts)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&format!("Recent turns:\n{body}"));
            }
            "tools" if logs.tools.is_empty() => {
                self.push_system_message("No tool calls recorded yet.");
            }
            "tools" => {
                let body = logs
                    .tools
                    .iter()
                    .map(|c| {
                        format!(
                            "- {:<28} {:<12} {}",
                            truncate(&c.tool_name, 28),
                            suffix_err(&c.status, c.error.as_deref(), 38),
                            format_ts(c.started_at_ts)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&format!("Recent tool calls:\n{body}"));
            }
            _ => self.push_system_message("Usage: /logs [turns|tools] [limit]"),
        }
    }

    async fn handle_reload_command(&mut self) {
        match self.daemon.post_json::<Value, _>("/reload", &json!({})).await {
            Ok(summary) => {
                if let Ok(bootstrap) = self.daemon.bootstrap().await {
                    self.apply_bootstrap(bootstrap);
                }
                let summary = serde_json::to_string_pretty(&summary).unwrap_or_default();
                self.push_system_message(&format!(
                    "Runtime config reloaded:\n{summary}\n\nStanding orders apply to new sessions. Restart the TUI to refresh skill and agent lists."
                ));
            }
            Err(error) => self.push_system_message(&format!("Reload failed: {error}")),
        }
    }

    fn handle_tasks_command(&mut self) {
        if self.tasks.is_empty() {
            self.push_system_message("No background tasks are visible.");
            return;
        }
        let body = self
            .tasks
            .iter()
            .map(|task| {
                let mut line = format!(
                    "- {} {:<12} {}",
                    task_status_label(task.status),
                    task_kind_label(&task.kind),
                    truncate(&task.label, 56)
                );
                if let Some(progress) = &task.progress {
                    line.push_str(&format!(" — {}", truncate(progress, 56)));
                }
                if let Some(error) = &task.error {
                    line.push_str(&format!(" ({})", truncate(error, 48)));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.push_system_message(&format!("Background tasks:\n{body}"));
    }

    pub(crate) async fn handle_sessions_command(&mut self) {
        if !self.require_idle("Wait for the current turn before switching conversations.") {
            return;
        }
        self.save_current_session_conversation();
        let current = self.active_session.clone();
        let persisted = match self.daemon.bootstrap().await {
            Ok(bootstrap) => bootstrap.sessions,
            Err(error) => {
                self.push_system_message(&format!("Could not load conversations: {error}"));
                return;
            }
        };
        let mut entries = Vec::with_capacity(persisted.len() + self.known_sessions.len());
        for s in persisted {
            entries.push(SessionPickerEntry {
                id: s.session_id,
                title: one_line(&s.title),
                preview: one_line(&s.preview),
                turn_count: s.turn_count,
                updated_at_ts: s.updated_at_ts,
            });
        }
        for id in self.known_sessions.clone() {
            if entries.iter().any(|entry| entry.id == id) {
                continue;
            }
            let conversation = if id == current {
                self.conversation.as_slice()
            } else {
                self.session_conversations
                    .get(&id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            };
            let title = conversation
                .iter()
                .find_map(turn_user_text)
                .map(one_line)
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| id.clone());
            let preview = conversation
                .iter()
                .rev()
                .find_map(turn_assistant_text)
                .map(one_line)
                .unwrap_or_default();
            entries.push(SessionPickerEntry {
                id,
                title,
                preview,
                turn_count: conversation
                    .iter()
                    .filter(|t| {
                        t.disposition == ConversationDisposition::Visible
                            && turn_user_text(t).is_some()
                    })
                    .count(),
                updated_at_ts: 0,
            });
        }
        entries.sort_by(|left, right| {
            (right.id == current)
                .cmp(&(left.id == current))
                .then_with(|| right.updated_at_ts.cmp(&left.updated_at_ts))
                .then_with(|| left.id.cmp(&right.id))
        });
        self.session_picker_entries = entries;
        self.session_picker_query.clear();
        self.session_picker_open = true;
        self.focus = FocusPane::Input;
        self.refresh_session_picker_matches();
    }

    async fn handle_session_command(&mut self, tail: &str) {
        if tail.is_empty() {
            self.push_system_message(&format!(
                "Current session: {}\nUsage: /session <id> or /session list",
                self.active_session
            ));
        } else if tail == "list" {
            self.handle_sessions_command().await;
        } else {
            let mut parts = tail.split_whitespace();
            match (parts.next(), parts.next()) {
                (Some(id), None) => self.switch_to_session(id, false).await,
                _ => self.push_system_message("Usage: /session <id>"),
            }
        }
    }

    pub(crate) async fn switch_to_session(&mut self, id: &str, fresh: bool) {
        if !self.require_idle("A turn is already running. Wait for the stream to finish.") {
            return;
        }
        if !fresh && self.active_session == id {
            self.push_system_message(&format!("Already on session: {id}"));
            return;
        }

        self.save_current_session_conversation();
        let snapshot = match self.daemon.session(id).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.push_system_message(&format!("Could not open session {id}: {error}"));
                return;
            }
        };

        self.active_session = id.to_string();
        self.harness = Default::default();
        self.next_harness = Default::default();
        self.retry_submission = None;
        self.inspected_attempt = None;
        self.tools = snapshot.tools;
        self.spawn_runtime_subscribers();
        self.ensure_known_session(id);
        self.redo_inputs.clear();
        self.activity.clear();
        self.session_conversations.remove(id);
        self.conversation = if fresh {
            Vec::new()
        } else {
            snapshot.conversations
        };

        let action = if fresh {
            "Started a new session"
        } else {
            "Switched session"
        };
        self.push_system_message(&format!("{action}: {id}"));
    }

    fn save_current_session_conversation(&mut self) {
        self.session_conversations
            .insert(self.active_session.clone(), self.conversation.clone());
    }

    fn ensure_known_session(&mut self, id: &str) {
        if !self.known_sessions.iter().any(|known| known == id) {
            self.known_sessions.push(id.to_string());
        }
    }

    pub(crate) async fn restore_initial_session(&mut self) {
        let id = self.active_session.clone();
        if let Ok(snapshot) = self.daemon.session(&id).await {
            self.tools = snapshot.tools;
            self.conversation = snapshot.conversations;
            if !self.conversation.is_empty() {
                self.ensure_known_session(&id);
            }
        }
    }

    pub(crate) fn close_session_picker(&mut self) {
        self.session_picker_open = false;
        self.session_picker_query.clear();
        self.session_picker.clear();
    }

    pub(crate) fn refresh_session_picker_matches(&mut self) {
        let query = self.session_picker_query.trim().to_lowercase();
        let matches = self
            .session_picker_entries
            .iter()
            .filter(|entry| {
                query.is_empty()
                    || format!("{} {} {}", entry.id, entry.title, entry.preview)
                        .to_lowercase()
                        .contains(&query)
            })
            .cloned()
            .collect();
        self.session_picker.set_items(matches);
    }

    pub(crate) async fn activate_selected_session(&mut self) {
        let Some(entry) = self.session_picker.items.get(self.session_picker.selected).cloned()
        else {
            return;
        };
        self.close_session_picker();
        if entry.id != self.active_session {
            self.switch_to_session(&entry.id, false).await;
        }
    }

    async fn handle_export_command(&mut self, path: &str) {
        let path = if path.is_empty() {
            default_export_path()
        } else {
            path.to_string()
        };
        let content = export_conversation_markdown(&self.active_session, &self.conversation);
        let operation_id = uuid::Uuid::new_v4().to_string();
        match self
            .daemon
            .post_json::<crate::daemon::protocol::ToolExecuteResponse, _>(
                "/v1/tools/execute",
                &crate::daemon::protocol::ToolExecuteRequest {
                    operation_id: operation_id.clone(),
                    session_id: self.active_session.clone(),
                    tool: "write".to_string(),
                    input: json!({ "path": path, "content": content }),
                },
            )
            .await
        {
            Ok(response) if response.result.success => {
                self.push_system_message(&format!("Exported transcript to {path}"));
            }
            Ok(response) => {
                let error = response
                    .result
                    .error
                    .unwrap_or_else(|| "write failed".to_string());
                self.push_system_message(&format!(
                    "Export failed: {error} (operation: {})",
                    response.operation_id
                ));
            }
            Err(error) => self.push_system_message(&format!(
                "Export failed: {error} (operation: {operation_id})"
            )),
        }
    }

    async fn handle_undo_command(&mut self) {
        if !self.require_idle("A turn is already running. Wait for the stream to finish.") {
            return;
        }
        match self
            .post_session_json::<crate::daemon::protocol::SessionHistoryResponse, _>(
                "history",
                &crate::daemon::protocol::SessionHistoryRequest::Undo,
            )
            .await
        {
            Ok(response) => match response.input {
                Some(input) => {
                    let _ = self.remove_last_visible_user_turn();
                    self.redo_inputs.push(input);
                    self.push_system_message("Undid the last user turn.");
                }
                None => self.push_system_message("Nothing to undo."),
            },
            Err(error) => {
                self.push_system_message(&format!("Undo could not be persisted: {error}"))
            }
        }
    }

    async fn handle_redo_command(&mut self) {
        if !self.require_idle("A turn is already running. Wait for the stream to finish.") {
            return;
        }
        let Some(input) = self.redo_inputs.pop() else {
            self.push_system_message("Nothing to redo.");
            return;
        };
        if input.trim_start().starts_with('!') {
            self.start_shell_command_inner(input, false);
        } else if let Some(name) = input.trim().strip_prefix("/workflow ") {
            self.start_workflow_run(name.trim().to_string());
        } else {
            self.replay_turn(input).await;
        }
    }

    async fn handle_compact_command(&mut self) {
        if !self.require_idle("A turn is already running. Wait for the stream to finish.") {
            return;
        }
        match self
            .post_session_json::<crate::daemon::protocol::SessionHistoryResponse, _>(
                "history",
                &crate::daemon::protocol::SessionHistoryRequest::Compact { keep_recent: 6 },
            )
            .await
        {
            Ok(response) if response.compaction_requested => {
                self.push_durable_notice(
                    "A checkpoint will be saved before the next model call. The visible timeline is unchanged.",
                    NoticeLevel::Info,
                )
                .await;
            }
            Ok(_) => self.push_system_message("Nothing to compact yet."),
            Err(error) => self.push_system_message(&format!("Compaction failed: {error}")),
        }
    }

    async fn push_durable_notice(&mut self, text: &str, level: NoticeLevel) {
        match self
            .post_session_json::<ConversationTurnRecord, _>(
                "notices",
                &crate::daemon::protocol::SessionNoticeRequest {
                    text: text.to_string(),
                    level,
                },
            )
            .await
        {
            Ok(turn) => self.handle_conversation_event(ConversationEvent::TurnStarted {
                session_id: turn.session_id.clone(),
                run_id: turn.run_id.clone(),
                turn,
            }),
            Err(error) => self.push_system_message(&format!("Could not persist notice: {error}")),
        }
    }

    fn remove_last_visible_user_turn(&mut self) -> Option<String> {
        let turn = self.conversation.iter_mut().rev().find(|turn| {
            turn.disposition == ConversationDisposition::Visible && turn_user_text(turn).is_some()
        })?;
        let input = turn_user_text(turn)?.to_string();
        turn.disposition = ConversationDisposition::Undone;
        Some(input)
    }

    pub(crate) fn start_shell_command(&mut self, original_input: String) {
        self.start_shell_command_inner(original_input, true);
    }

    fn start_shell_command_inner(&mut self, original_input: String, clear_redo: bool) {
        if !self.require_idle("A turn is already running. Wait for it to finish.") {
            return;
        }
        if clear_redo {
            self.redo_inputs.clear();
        }
        if !original_input.trim_start_matches('!').trim().is_empty() {
            self.start_session_command(SessionCommand::Shell {
                input: original_input,
            });
        }
    }

    fn start_session_command(&mut self, command: SessionCommand) {
        let daemon = self.daemon.clone();
        let session_id = self.active_session.clone();
        let events_tx = self.events_tx.clone();
        self.spawn_daemon_op(async move {
            let path = format!("/v1/sessions/{}/commands", path_segment(&session_id)?);
            let turn: ConversationTurnRecord = daemon
                .post_json(
                    &path,
                    &SessionCommandRequest {
                        operation_id: uuid::Uuid::new_v4().to_string(),
                        command,
                    },
                )
                .await?;
            let _ = events_tx
                .send(AppEvent::Conversation(ConversationEvent::TurnStarted {
                    session_id,
                    run_id: turn.run_id.clone(),
                    turn,
                }))
                .await;
            Ok(String::new())
        });
    }

    pub(crate) fn apply_bootstrap(&mut self, bootstrap: DaemonBootstrap) {
        self.tools = bootstrap.tools;
        self.models = bootstrap.models;
        self.chat_route = bootstrap.chat_route;
        self.tasks = bootstrap.tasks;
        self.sub_agents = bootstrap.sub_agents;
        self.rhai_workflows = bootstrap.rhai_workflows;
        self.skills = load_skill_entries(&bootstrap.skills);
        self.slash_registry = SlashRegistry::new().register_defaults(&self.skills);
        self.providers = bootstrap.providers;
    }

    fn start_workflow_run(&mut self, name: String) {
        if !self.require_idle("A turn is already running. Wait for it to finish.") {
            return;
        }
        self.redo_inputs.clear();
        self.start_session_command(SessionCommand::Workflow { name });
    }

    async fn start_slash_skill_turn(&mut self, skill_name: String, prompt: String) {
        let previous = self.active_skill.replace(skill_name);
        self.start_turn_inner(prompt, true).await;
        self.active_skill = previous;
    }

    fn handle_providers_command(&mut self) {
        let lines: Vec<String> = self
            .providers
            .iter()
            .map(|p| {
                let key = match &p.key_source {
                    KeySource::None => "no key".to_string(),
                    KeySource::Env(name) => format!("env {name}"),
                    KeySource::Config => "config".to_string(),
                    KeySource::Subscription => "ChatGPT subscription".to_string(),
                };
                let state = if p.enabled { "enabled" } else { "disabled" };
                format!(
                    "{:14}  {:7}  {:>3} models  {key}",
                    p.id.as_route_name(),
                    state,
                    p.model_count,
                )
            })
            .collect();
        self.push_system_message(&lines.join("\n"));
    }

    fn handle_models_command(&mut self, filter: &str) {
        let filter_id = (!filter.is_empty()).then(|| ProviderId::from_route_name(filter)).flatten();
        if !filter.is_empty() && filter_id.is_none() {
            self.push_system_message("No models for that provider.");
            return;
        }
        let models = self
            .models
            .iter()
            .filter(|m| filter_id.is_none_or(|p| m.info.provider == p))
            .collect::<Vec<_>>();
        if models.is_empty() {
            self.push_system_message(if filter.is_empty() {
                "No models in catalog."
            } else {
                "No models for that provider."
            });
            return;
        }
        let lines: Vec<String> = models
            .into_iter()
            .map(|m| {
                let modalities: String = m.info.capabilities.modalities.input.iter().map(|x| x.badge()).collect();
                let cost = m
                    .info
                    .cost
                    .as_ref()
                    .map_or_else(|| "—".to_string(), |c| format!("${:.2}/${:.2}", c.input, c.output));
                format!(
                    "  {:14}/{:32}  ctx={:>7}  out={:>6}  [{}]  {}{}{}  {}",
                    m.info.provider.as_route_name(),
                    truncate(&m.info.id, 32),
                    m.info.limit.context,
                    m.info.limit.output,
                    modalities,
                    if m.info.capabilities.tools { "tool " } else { "" },
                    if m.info.capabilities.reasoning { "R " } else { "" },
                    if m.info.capabilities.attachment { "attach " } else { "" },
                    cost,
                )
            })
            .collect();
        self.push_system_message(&lines.join("\n"));
    }

    async fn handle_model_command(&mut self, tail: &str) {
        if tail.is_empty() {
            self.input = "/model ".to_string();
            self.cursor = 7;
            self.focus = FocusPane::Input;
            self.refresh_slash_matches();
            if self.slash_popup.is_empty() {
                self.input.clear();
                self.cursor = 0;
                self.push_system_message(
                    "No switchable configured models. Add models under llm.providers.<provider>.models.",
                );
            }
            return;
        }
        let Some((provider, model)) = tail.split_once('/') else {
            self.push_system_message(
                "Usage: /model <provider>/<model-id>  (e.g. anthropic/claude-sonnet-4-6)",
            );
            return;
        };
        match self
            .daemon
            .post_json::<Value, _>(
                "/v1/models/chat-route",
                &crate::daemon::protocol::ModelRouteRequest {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    reasoning_effort: None,
                },
            )
            .await
        {
            Ok(_) => {
                self.chat_route = Some(RouteConfig {
                    provider: provider.to_string(),
                    model: model.to_string(),
                    fallback: None,
                    reasoning_effort: None,
                });
                self.push_system_message(&format!(
                    "Chat route switched to {provider}/{model}. Next turn uses it."
                ));
            }
            Err(error) => self.push_system_message(&format!("Cannot switch model: {error}")),
        }
    }

    pub(crate) fn active_chat_model(&self) -> Option<String> {
        self.chat_route
            .as_ref()
            .map(|route| format!("{}/{}", route.provider, route.model))
    }

    pub(crate) fn apply_agent_target(&mut self, target: Option<String>) {
        self.active_agent = target;
        match self.active_agent.as_deref() {
            Some(agent) => self.push_system_message(&format!("Active agent set to @{agent}")),
            None => self.push_system_message("Cleared active agent. Routing back to @main."),
        }
    }

    pub(crate) fn refresh_slash_matches(&mut self) {
        if let Some(query) = self.current_model_query().map(str::to_string) {
            let matches = self.configured_model_matches(&query);
            self.slash_popup.set_items(matches);
            return;
        }
        let Some(query) = self.current_slash_query() else {
            self.slash_popup.clear();
            return;
        };
        let matches = self.slash_registry.suggestions(query);
        self.slash_popup.set_items(matches);
    }

    fn configured_model_matches(&self, query: &str) -> Vec<SlashEntry> {
        let current = self.active_chat_model();
        let normalized = query.trim().to_lowercase();
        let mut models = self
            .models
            .iter()
            .filter(|m| m.source != ModelSource::Catalog && m.selectable)
            .map(|m| (format!("{}/{}", m.info.provider.as_route_name(), m.info.id), m.info.name.clone()))
            .collect::<Vec<_>>();

        if let Some(route) = current.as_ref() {
            if !models.iter().any(|(candidate, _)| candidate == route) {
                let Some((provider, model)) = route.split_once('/') else {
                    return Vec::new();
                };
                let Some(provider_id) = ProviderId::from_route_name(provider) else {
                    return Vec::new();
                };
                if let Some(info) = self
                    .models
                    .iter()
                    .find(|info| info.info.provider == provider_id && info.info.id == model)
                {
                    models.push((route.clone(), info.info.name.clone()));
                }
            }
        }

        models.sort_by(|left, right| {
            let left_current = current.as_deref() == Some(left.0.as_str());
            let right_current = current.as_deref() == Some(right.0.as_str());
            right_current.cmp(&left_current).then(left.0.cmp(&right.0))
        });
        models.dedup_by(|left, right| left.0 == right.0);

        models
            .into_iter()
            .filter(|(route, name)| {
                normalized.is_empty()
                    || route.to_lowercase().contains(&normalized)
                    || name.to_lowercase().contains(&normalized)
            })
            .map(|(route, name)| SlashEntry {
                name: format!("model {route}"),
                description: name,
                kind: SlashEntryKind::Command(SlashCommand::Model),
                accepts_argument: false,
                source: if current.as_deref() == Some(route.as_str()) {
                    "Current"
                } else {
                    "Model"
                },
            })
            .collect()
    }

    pub(crate) fn current_model_query(&self) -> Option<&str> {
        self.input.strip_prefix("/model ").map(str::trim_start)
    }

    pub(crate) fn model_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input
            && self.current_model_query().is_some()
            && !self.slash_popup.is_empty()
    }

    pub(crate) fn current_slash_query(&self) -> Option<&str> {
        let query = self.input.strip_prefix('/')?;
        (!query.contains(char::is_whitespace)).then_some(query)
    }

    pub(crate) fn slash_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input && !self.slash_popup.is_empty()
    }

    pub(crate) fn should_complete_slash_on_enter(&self) -> bool {
        let Some(query) = self.current_slash_query() else {
            return false;
        };
        if self.slash_registry.find_exact(query).is_some() {
            return false;
        }
        self.slash_popup
            .items
            .get(self.slash_popup.selected)
            .is_some_and(|selected| selected.name != query || self.slash_popup.len() > 1)
    }

    pub(crate) fn apply_selected_slash_completion(&mut self) -> bool {
        let Some(selected) = self.slash_popup.items.get(self.slash_popup.selected).cloned() else {
            return false;
        };
        self.input = format!("/{}", selected.name);
        if selected.accepts_argument {
            self.input.push(' ');
        }
        self.cursor = self.input.chars().count();
        self.refresh_slash_matches();
        true
    }

    pub(crate) fn complete_slash_at_index(&mut self, index: usize) -> bool {
        if index >= self.slash_popup.len() {
            return false;
        }
        self.slash_popup.selected = index;
        self.apply_selected_slash_completion()
    }

    pub(crate) async fn refresh_file_matches(&mut self) {
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents) else {
            self.file_popup.clear();
            return;
        };
        if self.file_candidates.is_none() {
            let files = self
                .daemon
                .get_json::<crate::daemon::protocol::WorkspaceFiles>("/v1/workspace/files", &[])
                .await
                .map(|w| w.files)
                .unwrap_or_default();
            self.file_candidates = Some(files);
        }
        let candidates = self.file_candidates.as_deref().unwrap_or(&[]);
        let matches = fuzzy_file_matches(candidates, &query.query, MAX_FILE_COMPLETIONS);
        self.file_popup.set_items(matches);
    }

    pub(crate) fn file_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input
            && self.slash_popup.is_empty()
            && !self.file_popup.is_empty()
    }

    pub(crate) fn should_complete_file_on_enter(&self) -> bool {
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents) else {
            return false;
        };
        self.file_popup
            .items
            .get(self.file_popup.selected)
            .is_some_and(|selected| selected != &query.query || self.file_popup.len() > 1)
    }

    pub(crate) fn apply_selected_file_completion(&mut self) -> bool {
        let Some(selected) = self.file_popup.items.get(self.file_popup.selected).cloned() else {
            return false;
        };
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents) else {
            return false;
        };
        let replacement = format!("@{selected} ");
        let start_byte = char_byte_index(&self.input, query.start);
        let end_byte = char_byte_index(&self.input, query.end);
        self.input.replace_range(start_byte..end_byte, &replacement);
        self.cursor = query.start + replacement.chars().count();
        self.refresh_slash_matches();
        self.file_popup.clear();
        true
    }

    pub(crate) fn complete_file_at_index(&mut self, index: usize) -> bool {
        if index >= self.file_popup.len() {
            return false;
        }
        self.file_popup.selected = index;
        self.apply_selected_file_completion()
    }
}

fn format_memory_search_result(memory: &MemoryCitation) -> String {
    let text = memory.text.replace('\n', " ");
    format!(
        "- {} [r{} · {:?}] {}",
        record_ref_label(memory.record),
        memory.revision,
        memory.scope,
        truncate(&text, 150)
    )
}

fn detect_file_reference_query(
    input: &str,
    cursor: usize,
    agents: &[String],
) -> Option<FileReferenceQuery> {
    let trimmed = input.trim_start();
    if trimmed.starts_with('/') || trimmed.starts_with('!') {
        return None;
    }
    let chars: Vec<char> = input.chars().collect();
    let cursor = cursor.min(chars.len());
    let token_start = chars[..cursor]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |index| index + 1);
    if token_start >= cursor || chars.get(token_start) != Some(&'@') {
        return None;
    }
    let query: String = chars[token_start + 1..cursor].iter().collect();
    let first_non_ws = chars.iter().position(|c| !c.is_whitespace()).unwrap_or(0);
    if token_start == first_non_ws && agents.iter().any(|agent| agent == &query) {
        return None;
    }
    Some(FileReferenceQuery {
        query,
        start: token_start,
        end: cursor,
    })
}

fn fuzzy_file_matches(candidates: &[String], query: &str, limit: usize) -> Vec<String> {
    let mut scored = candidates
        .iter()
        .filter_map(|path| file_match_score(path, query).map(|score| (score, path)))
        .collect::<Vec<_>>();
    scored.sort_by(|(ls, lp), (rs, rp)| ls.cmp(rs).then(lp.len().cmp(&rp.len())).then(lp.cmp(rp)));
    scored.into_iter().take(limit).map(|(_, p)| p.clone()).collect()
}

fn file_match_score(path: &str, query: &str) -> Option<u8> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Some(9);
    }
    let path_lower = path.to_lowercase();
    let name_lower = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_lowercase();
    if path_lower == query || name_lower == query {
        Some(0)
    } else if name_lower.starts_with(&query) {
        Some(1)
    } else if path_lower.starts_with(&query) {
        Some(2)
    } else if name_lower.contains(&query) {
        Some(3)
    } else if path_lower.contains(&query) {
        Some(4)
    } else if is_ordered_subsequence(&path_lower, &query) {
        Some(5)
    } else {
        None
    }
}

fn is_ordered_subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|w| chars.any(|c| c == w))
}

fn parse_log_args(tail: &str) -> (&str, usize) {
    let mut parts = tail.split_whitespace();
    let first = parts.next().unwrap_or("turns");
    let (kind, raw_limit) = match first {
        "turns" | "tools" => (first, parts.next()),
        maybe_limit if maybe_limit.parse::<usize>().is_ok() => ("turns", Some(maybe_limit)),
        other => (other, parts.next()),
    };
    let limit = raw_limit
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(10)
        .clamp(1, 50);
    (kind, limit)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn split_command_head(input: &str) -> (&str, &str) {
    let trimmed = input.trim();
    match trimmed.find(char::is_whitespace) {
        Some(i) => (&trimmed[..i], trimmed[i..].trim_start()),
        None => (trimmed, ""),
    }
}

fn take_word(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    Some(match trimmed.find(char::is_whitespace) {
        Some(i) => (&trimmed[..i], trimmed[i..].trim_start()),
        None => (trimmed, ""),
    })
}

fn parse_graph_command(input: &str, session_id: &str) -> Result<Option<DaemonUiRequest>> {
    let Some((verb, rest)) = take_word(input) else {
        return Ok(None);
    };
    let post = |path, body| Ok(Some(DaemonUiRequest::Post { path, body }));
    match verb {
        "help" => {
            require_no_trailing_arguments(rest)?;
            Ok(None)
        }
        "list" => {
            let limit = parse_optional_limit(
                rest,
                DEFAULT_GRAPH_LIST_LIMIT,
                MAX_GRAPH_LIST_LIMIT,
                "graph run list limit",
            )?;
            Ok(Some(DaemonUiRequest::Get {
                path: "/graph/runs".to_string(),
                query: vec![("limit".to_string(), limit.to_string())],
            }))
        }
        "inspect" => {
            let (run_id, rest) = required_word(rest, "run ID")?;
            validate_graph_identifier("run ID", run_id)?;
            let event_limit = parse_optional_limit(
                rest,
                DEFAULT_GRAPH_EVENT_LIMIT,
                MAX_GRAPH_EVENT_LIMIT,
                "graph event limit",
            )?;
            Ok(Some(DaemonUiRequest::Get {
                path: format!("/graph/runs/{run_id}"),
                query: vec![("eventsLimit".to_string(), event_limit.to_string())],
            }))
        }
        "goal" => {
            let (goal, inputs) = parse_goal_and_inputs(rest)?;
            post(
                "/graph/runs/dynamic".to_string(),
                json!({ "threadId": session_id, "goal": goal, "inputs": inputs }),
            )
        }
        "cancel" | "resume" => {
            let run_id = parse_single_identifier(rest, "run ID")?;
            post(format!("/graph/runs/{run_id}/{verb}"), json!({}))
        }
        "suspend" => {
            let (run_id, reason) = required_word(rest, "run ID")?;
            validate_graph_identifier("run ID", run_id)?;
            let reason = if reason.trim().is_empty() {
                json!({})
            } else {
                parse_bounded_json("suspension reason", reason)?
            };
            post(format!("/graph/runs/{run_id}/suspend"), json!({ "reason": reason }))
        }
        "approve" => {
            let (run_id, rest) = required_word(rest, "run ID")?;
            validate_graph_identifier("run ID", run_id)?;
            let (approved, raw_payload) = match take_word(rest) {
                None => (true, ""),
                Some(("approve", p)) => (true, p),
                Some(("reject", p)) => (false, p),
                Some(_) => (true, rest),
            };
            let payload = if raw_payload.trim().is_empty() {
                json!({})
            } else {
                parse_bounded_json("approval payload", raw_payload)?
            };
            post(
                format!("/graph/runs/{run_id}/approval"),
                json!({ "approved": approved, "payload": payload }),
            )
        }
        "effect" => {
            let (run_id, rest) = required_word(rest, "run ID")?;
            validate_graph_identifier("run ID", run_id)?;
            let (outcome, rest) = required_word(rest, "effect resolution")?;
            let body = match outcome {
                "committed" => {
                    let rest = rest.trim();
                    anyhow::ensure!(!rest.is_empty(), "committed effect resolution requires output JSON");
                    let (raw_output, receipt) = match rest.rsplit_once(" --receipt ") {
                        Some((output, receipt)) => {
                            let receipt = receipt.trim();
                            validate_graph_identifier("external receipt ID", receipt)?;
                            (output.trim(), Some(receipt.to_string()))
                        }
                        None => {
                            anyhow::ensure!(!rest.ends_with(" --receipt"), "--receipt requires an ID");
                            (rest, None)
                        }
                    };
                    json!({
                        "committed": true,
                        "output": parse_bounded_json("effect output", raw_output)?,
                        "externalReceiptId": receipt,
                    })
                }
                "not-committed" => {
                    let retry = match rest.trim() {
                        "" | "fail" => false,
                        "retry" => true,
                        other => anyhow::bail!(
                            "unknown not-committed action '{other}'; expected retry or fail"
                        ),
                    };
                    json!({ "committed": false, "retry": retry })
                }
                _ => anyhow::bail!(
                    "effect resolution must be 'committed <output-json>' or 'not-committed [retry|fail]'"
                ),
            };
            post(format!("/graph/runs/{run_id}/effect"), body)
        }
        _ => anyhow::bail!("Unknown /graph operation '{verb}'."),
    }
}

fn parse_template_command(input: &str, session_id: &str) -> Result<Option<DaemonUiRequest>> {
    let Some((verb, rest)) = take_word(input) else {
        return Ok(None);
    };
    match verb {
        "help" => {
            require_no_trailing_arguments(rest)?;
            Ok(None)
        }
        "list" => {
            let template_id = (!rest.trim().is_empty())
                .then(|| parse_single_identifier(rest, "template ID"))
                .transpose()?;
            Ok(Some(DaemonUiRequest::Get {
                path: template_id.map_or_else(
                    || "/graph/templates".to_string(),
                    |id| format!("/graph/templates/{id}/versions"),
                ),
                query: vec![("limit".to_string(), "100".to_string())],
            }))
        }
        "run" => {
            let (template_id, rest) = required_word(rest, "template ID")?;
            validate_graph_identifier("template ID", template_id)?;
            let (selector_word, rest) = required_word(rest, "template selector")?;
            let (mut body, rest) = match selector_word {
                "latest" => (json!({ "selector": "latest" }), rest),
                "version" => {
                    let (version, rest) = required_word(rest, "template version")?;
                    (
                        json!({ "selector": "version", "version": parse_template_version(version)? }),
                        rest,
                    )
                }
                compact if compact.starts_with('v') => (
                    json!({ "selector": "version", "version": parse_template_version(&compact[1..])? }),
                    rest,
                ),
                _ => anyhow::bail!("template selector must be 'latest' or 'version <number>'"),
            };
            body["threadId"] = json!(session_id);
            body["inputs"] = parse_inputs_flag(rest)?;
            Ok(Some(DaemonUiRequest::Post {
                path: format!("/graph/templates/{template_id}/runs"),
                body,
            }))
        }
        _ => anyhow::bail!("Unknown /template operation '{verb}'."),
    }
}

fn parse_goal_and_inputs(input: &str) -> Result<(String, Value)> {
    let input = input.trim();
    anyhow::ensure!(!input.is_empty(), "graph goal must not be empty");
    let (goal, inputs) = match input.rsplit_once(" --inputs ") {
        Some((goal, raw_inputs)) => {
            let goal = goal.trim();
            anyhow::ensure!(!goal.is_empty(), "graph goal must not be empty");
            (goal, parse_bounded_json_object("graph inputs", raw_inputs.trim())?)
        }
        None => {
            anyhow::ensure!(!input.ends_with(" --inputs"), "--inputs requires a JSON object");
            (input, json!({}))
        }
    };
    anyhow::ensure!(
        goal.len() <= MAX_GRAPH_GOAL_BYTES,
        "graph goal is {} bytes; maximum is {}",
        goal.len(),
        MAX_GRAPH_GOAL_BYTES
    );
    Ok((goal.to_string(), inputs))
}

fn parse_inputs_flag(input: &str) -> Result<Value> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(json!({}));
    }
    let (flag, raw) = required_word(input, "--inputs")?;
    if flag != "--inputs" {
        anyhow::bail!("unexpected template argument '{flag}'; expected --inputs <json-object>");
    }
    anyhow::ensure!(!raw.trim().is_empty(), "--inputs requires a JSON object");
    parse_bounded_json_object("template inputs", raw)
}

fn parse_optional_limit(input: &str, default: usize, maximum: usize, label: &str) -> Result<usize> {
    if input.trim().is_empty() {
        return Ok(default);
    }
    let (raw, trailing) = required_word(input, label)?;
    require_no_trailing_arguments(trailing)?;
    let value = raw
        .parse::<usize>()
        .with_context(|| format!("{label} must be a positive integer"))?;
    anyhow::ensure!(
        (1..=maximum).contains(&value),
        "{label} must be between 1 and {maximum}"
    );
    Ok(value)
}

fn parse_template_version(raw: &str) -> Result<u64> {
    let version = raw
        .parse::<u64>()
        .context("template version must be a positive integer")?;
    anyhow::ensure!(version > 0, "template version must be at least 1");
    Ok(version)
}

fn parse_single_identifier(input: &str, label: &str) -> Result<String> {
    let (id, trailing) = required_word(input, label)?;
    require_no_trailing_arguments(trailing)?;
    validate_graph_identifier(label, id)?;
    Ok(id.to_string())
}

fn validate_graph_identifier(label: &str, value: &str) -> Result<()> {
    anyhow::ensure!(!value.is_empty(), "{label} must not be empty");
    anyhow::ensure!(
        value.len() <= MAX_GRAPH_IDENTIFIER_BYTES,
        "{label} is {} bytes; maximum is {}",
        value.len(),
        MAX_GRAPH_IDENTIFIER_BYTES
    );
    anyhow::ensure!(
        !value.chars().any(char::is_control),
        "{label} must not contain control characters"
    );
    Ok(())
}

fn required_word<'a>(input: &'a str, label: &str) -> Result<(&'a str, &'a str)> {
    take_word(input).ok_or_else(|| anyhow::anyhow!("{label} is required"))
}

fn require_no_trailing_arguments(input: &str) -> Result<()> {
    anyhow::ensure!(
        input.trim().is_empty(),
        "unexpected trailing arguments: {}",
        input.trim()
    );
    Ok(())
}

fn parse_bounded_json(label: &str, input: &str) -> Result<Value> {
    anyhow::ensure!(
        input.len() <= MAX_GRAPH_JSON_BYTES,
        "{label} is {} bytes; maximum is {}",
        input.len(),
        MAX_GRAPH_JSON_BYTES
    );
    serde_json::from_str(input).with_context(|| format!("{label} must be valid JSON"))
}

fn parse_bounded_json_object(label: &str, input: &str) -> Result<Value> {
    let value = parse_bounded_json(label, input)?;
    anyhow::ensure!(value.is_object(), "{label} must be a JSON object");
    Ok(value)
}

fn format_ts(ts: u64) -> String {
    match chrono::DateTime::from_timestamp(ts as i64 / 1000, 0) {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => format!("{ts}ms"),
    }
}

fn short_id(id: &str) -> String {
    if id.len() <= 12 {
        id.to_string()
    } else {
        format!("{}…", &id[..10])
    }
}

fn task_kind_label(kind: &TaskKind) -> &str {
    match kind {
        TaskKind::Shell => "shell",
        TaskKind::MemoryDream => "memory",
        TaskKind::Mcp => "mcp",
        TaskKind::Workflow => "workflow",
        TaskKind::Other(label) => label,
    }
}

fn task_status_label(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "pending",
        TaskStatus::Running => "running",
        TaskStatus::Completed => "done",
        TaskStatus::Failed => "failed",
    }
}

fn default_export_path() -> String {
    format!(
        "miumiu-chat-{}.md",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    )
}

fn export_conversation_markdown(
    session_id: &str,
    conversation: &[ConversationTurnRecord],
) -> String {
    let mut out = format!("# miumiu chat export\n\nSession: `{session_id}`\n\n");
    for turn in conversation
        .iter()
        .filter(|turn| turn.disposition == ConversationDisposition::Visible)
    {
        for item in &turn.items {
            let (label, body) = match &item.content {
                ConversationItemContent::UserMessage { text, .. } => ("User", text.clone()),
                ConversationItemContent::AssistantMessage { text } => ("Assistant", text.clone()),
                ConversationItemContent::Reasoning { text } => ("Reasoning", text.clone()),
                ConversationItemContent::ToolCall { tool_name, summary, .. } => {
                    (tool_name.as_str(), summary.clone())
                }
                ConversationItemContent::Command {
                    command,
                    output,
                    exit_code,
                } => (
                    "Command",
                    format!(
                        "`{command}`\n\nExit code: `{}`\n\n```text\n{output}\n```",
                        exit_code.map_or_else(|| "unknown".to_string(), |c| c.to_string())
                    ),
                ),
                ConversationItemContent::Workflow { name, output } => (
                    "Workflow",
                    format!(
                        "`{name}`\n\n```json\n{}\n```",
                        serde_json::to_string_pretty(output).unwrap_or_else(|_| output.to_string())
                    ),
                ),
                ConversationItemContent::Notice { text, .. } => ("Notice", text.clone()),
            };
            out.push_str(&format!("## {label}\n\n{}\n\n", body.trim_end()));
        }
    }
    out
}

fn turn_user_text(turn: &ConversationTurnRecord) -> Option<&str> {
    turn.items.iter().find_map(|item| match &item.content {
        ConversationItemContent::UserMessage { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

fn turn_assistant_text(turn: &ConversationTurnRecord) -> Option<&str> {
    turn.items.iter().rev().find_map(|item| match &item.content {
        ConversationItemContent::AssistantMessage { text } if !text.trim().is_empty() => {
            Some(text.as_str())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::llm::types::ChatContentPart;
    use crate::memory::paths::RuntimePaths;
    use crate::runtime::chat_runtime::Runtime;
    use crate::runtime::conversation::{ConversationItemRecord, ConversationStatus};
    use crate::runtime::run::{RunContext, RunKind};
    use crate::transport::input::{
        build_file_reference_prefix, extract_file_references, truncate_utf8_bytes,
        MAX_FILE_REFERENCES,
    };
    use crate::transport::tui::support::buffer_text;
    use mmdb::native_memory::{ClaimId, EvidenceId, RecordRef, Scope, TemporalFacts};

    struct TestHarness {
        tmp: tempfile::TempDir,
        runtime: Arc<Runtime>,
        app: ChatTuiApp,
        _server: crate::daemon::testing::TestServer,
    }

    impl TestHarness {
        async fn start(models: &[(&str, &str)], rhai_script: Option<(&str, &str)>) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
            paths.bootstrap_directories().unwrap();
            if let Some((name, src)) = rhai_script {
                std::fs::write(Path::new(&paths.workflows_dir).join(name), src).unwrap();
            }
            let models_json: serde_json::Map<String, Value> = models
                .iter()
                .map(|(id, name)| {
                    (
                        id.to_string(),
                        json!({
                            "name": name,
                            "limit": { "context": 4096, "output": 512 },
                            "capabilities": {
                                "tools": true,
                                "reasoning": true,
                                "attachment": false,
                                "modalities": { "input": ["text"], "output": ["text"] }
                            }
                        }),
                    )
                })
                .collect();
            let default_model = models.first().map_or("stub-model", |(id, _)| *id);
            let mut provider = json!({ "apiKey": "stub", "baseUrl": "http://127.0.0.1:1" });
            if !models_json.is_empty() {
                provider["models"] = Value::Object(models_json);
            }
            let route = json!({ "provider": "openrouter", "model": default_model });
            let cfg = json!({
                "workspaceRoot": tmp.path().to_string_lossy(),
                "llm": {
                    "providers": { "openrouter": provider },
                    "routing": {
                        "chat": route,
                        "memory_dream": route,
                        "memory_lawyer": route,
                        "general": route
                    }
                },
                "agents": crate::runtime::config::AgentProfilesConfig::default()
            });
            std::fs::write(&paths.config, serde_json::to_string_pretty(&cfg).unwrap()).unwrap();
            let runtime = Arc::new(
                Runtime::start::<crate::composition::DefaultBundle>(&paths)
                    .await
                    .unwrap(),
            );
            let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
            let bootstrap = server.client.bootstrap().await.unwrap();
            let app = ChatTuiApp::new(server.client.clone(), bootstrap, paths);
            Self {
                tmp,
                runtime,
                app,
                _server: server,
            }
        }

        async fn shutdown(self) {
            self.runtime
                .shutdown(std::time::Duration::from_secs(1))
                .await
                .unwrap();
        }
    }

    async fn seed_completed_turn(
        runtime: &Runtime,
        run: RunContext,
        user_text: &str,
        assistant_text: &str,
    ) {
        let record = ConversationTurnRecord::new("default", &run.run_id, RunKind::Chat, user_text);
        let context = runtime
            .context
            .begin_turn(run, vec![ChatContentPart::text(user_text)], record, None)
            .await
            .unwrap();
        context
            .emit(crate::agent::types::AgentEvent::TextDelta {
                delta: assistant_text.into(),
            })
            .await
            .unwrap();
        context
            .finish_model(&rig_core::message::Message::assistant(assistant_text))
            .await
            .unwrap();
        context
            .emit(crate::agent::types::AgentEvent::Done {
                stop_reason: crate::llm::types::StopReason::Stop,
                usage: Default::default(),
            })
            .await
            .unwrap();
        let (record, _) = context.projected_turn().await;
        runtime.store.upsert_conversation_turn(&record).await.unwrap();
    }

    #[test]
    fn memory_search_result_displays_the_full_operator_id() {
        let claim_id = ClaimId::new();
        let memory = MemoryCitation {
            record: RecordRef::Claim(claim_id),
            revision: 2,
            scope: Scope::Personal,
            temporal: TemporalFacts::observed_at(1),
            evidence_ids: vec![EvidenceId::new()],
            evidence: Vec::new(),
            text: "prefers oolong tea".to_string(),
            exact_match: false,
            matched_term_count: 2,
        };
        assert_eq!(
            format_memory_search_result(&memory),
            format!("- claim:{claim_id} [r2 · Personal] prefers oolong tea")
        );
    }

    #[test]
    fn graph_and_template_command_parsers() {
        let (_, tail) = split_command_head(r#"/graph goal compare  both --inputs {"query":"a  b"}"#);
        assert_eq!(
            parse_graph_command(tail, "s1").unwrap().unwrap(),
            DaemonUiRequest::Post {
                path: "/graph/runs/dynamic".into(),
                body: json!({"threadId": "s1", "goal": "compare  both", "inputs": {"query": "a  b"}}),
            }
        );
        assert_eq!(
            parse_graph_command(r#"approve run-1 reject {"reason":"unsafe"}"#, "s1")
                .unwrap()
                .unwrap(),
            DaemonUiRequest::Post {
                path: "/graph/runs/run-1/approval".into(),
                body: json!({"approved": false, "payload": {"reason": "unsafe"}}),
            }
        );
        assert_eq!(
            parse_graph_command(r#"effect run-1 committed {"id":7} --receipt external-42"#, "s1")
                .unwrap()
                .unwrap(),
            DaemonUiRequest::Post {
                path: "/graph/runs/run-1/effect".into(),
                body: json!({"committed": true, "output": {"id": 7}, "externalReceiptId": "external-42"}),
            }
        );
        assert_eq!(
            parse_graph_command("effect run-1 not-committed retry", "s1").unwrap().unwrap(),
            DaemonUiRequest::Post {
                path: "/graph/runs/run-1/effect".into(),
                body: json!({"committed": false, "retry": true}),
            }
        );
        for bad in [
            "list 51",
            "inspect run-1 0",
            "goal do it --inputs [1,2]",
            "effect run-1 not-committed maybe",
        ] {
            assert!(parse_graph_command(bad, "s1").is_err(), "{bad}");
        }

        assert_eq!(
            parse_template_command(r#"run report latest --inputs {"region":"cn"}"#, "s1")
                .unwrap()
                .unwrap(),
            DaemonUiRequest::Post {
                path: "/graph/templates/report/runs".into(),
                body: json!({"selector": "latest", "threadId": "s1", "inputs": {"region": "cn"}}),
            }
        );
        assert_eq!(
            parse_template_command("run report version 3", "s1").unwrap().unwrap(),
            DaemonUiRequest::Post {
                path: "/graph/templates/report/runs".into(),
                body: json!({"selector": "version", "version": 3, "threadId": "s1", "inputs": {}}),
            }
        );
        for bad in ["run report", "run report draft", "run report version 0"] {
            assert!(parse_template_command(bad, "s1").is_err(), "{bad}");
        }
    }

    #[test]
    fn file_references_markdown_export_and_fuzzy_matching() {
        assert_eq!(
            extract_file_references("explain @Cargo.toml, @src/main.rs:42 and @person plus @src/main.rs"),
            vec!["Cargo.toml", "src/main.rs"]
        );
        let many = (0..10).map(|i| format!("@src/{i}.rs")).collect::<Vec<_>>().join(" ");
        assert_eq!(extract_file_references(&many).len(), MAX_FILE_REFERENCES);
        assert_eq!(truncate_utf8_bytes("你好world", 5), ("你", true));

        let mut turn = ConversationTurnRecord::new("session-1", "run-1", RunKind::Chat, "hello");
        turn.status = ConversationStatus::Completed;
        turn.items.push(ConversationItemRecord {
            source: None,
            item_id: "run-1:1".to_string(),
            sequence: 1,
            revision: 1,
            status: ConversationStatus::Completed,
            started_at_ts: 1,
            completed_at_ts: Some(1),
            content: ConversationItemContent::AssistantMessage {
                text: "hi back".to_string(),
            },
        });
        let markdown = export_conversation_markdown("session-1", &[turn]);
        for expected in ["Session: `session-1`", "## User", "hello", "## Assistant", "hi back"] {
            assert!(markdown.contains(expected));
        }

        let input = "explain @src/mai now";
        let query = detect_file_reference_query(input, "explain @src/mai".chars().count(), &[]).unwrap();
        assert_eq!(query.query, "src/mai");
        assert_eq!(
            &input[char_byte_index(input, query.start)..char_byte_index(input, query.end)],
            "@src/mai"
        );
        let agents = vec!["main".to_string()];
        assert!(detect_file_reference_query("@main summarize", 5, &agents).is_none());
        assert!(detect_file_reference_query("read @main.rs", 13, &agents).is_some());

        let candidates = vec![
            "src/transport/tui/app.rs".to_string(),
            "Cargo.toml".to_string(),
            "src/main.rs".to_string(),
        ];
        assert_eq!(fuzzy_file_matches(&candidates, "cargo", 10)[0], "Cargo.toml");
        assert_eq!(fuzzy_file_matches(&candidates, "tuiapp", 10)[0], "src/transport/tui/app.rs");
    }

    #[tokio::test]
    async fn workspace_file_candidates_and_reference_prefix() {
        let h = TestHarness::start(&[("vendor/model", "Model")], None).await;
        std::fs::write(h.tmp.path().join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(h.tmp.path().join("note.txt"), "hello from file").unwrap();
        std::fs::create_dir_all(h.tmp.path().join("target/debug")).unwrap();
        std::fs::write(h.tmp.path().join("target/debug/noise"), "compiled").unwrap();

        let files = h
            .app
            .daemon
            .get_json::<crate::daemon::protocol::WorkspaceFiles>("/v1/workspace/files", &[])
            .await
            .unwrap()
            .files;
        assert!(files.contains(&"Cargo.toml".to_string()));
        assert!(!files.iter().any(|path| path.starts_with("target/")));

        let prefix =
            build_file_reference_prefix(&h._server.client, "default", "summarize @note.txt").await;
        assert!(prefix.contains(r#"<file path="note.txt">"#));
        assert!(prefix.contains("hello from file"));
        h.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model_command_opens_picker_and_switches_configured_model() {
        let mut h = TestHarness::start(
            &[("vendor/model-one", "Model One"), ("vendor/model-two", "Model Two")],
            None,
        )
        .await;
        h.app.handle_command("/model").await;
        assert_eq!(h.app.input, "/model ");
        assert!(h.app.model_popup_visible());
        assert_eq!(h.app.slash_popup.len(), 2);
        assert_eq!(h.app.slash_popup.items[0].source, "Current");

        h.app.input = "/model two".to_string();
        h.app.cursor = h.app.input.chars().count();
        h.app.refresh_slash_matches();
        assert_eq!(h.app.slash_popup.len(), 1);
        assert!(h.app.slash_popup.items[0].name.ends_with("vendor/model-two"));

        assert!(h.app.apply_selected_slash_completion());
        let selected = h.app.input.clone();
        assert_eq!(selected, "/model openrouter/vendor/model-two");

        h.app.handle_command(&selected).await;
        assert_eq!(
            h.app.active_chat_model().as_deref(),
            Some("openrouter/vendor/model-two")
        );
        h.shutdown().await;
    }

    #[cfg(all(feature = "feature-shell", feature = "feature-workflow"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_commands_are_durable_and_undo_redo_keeps_model_history() {
        let mut h = TestHarness::start(
            &[("vendor/model", "Model")],
            Some(("typed.rhai", "#{ answer: 42 }")),
        )
        .await;
        h.app.conversation.clear();
        let run = RunContext::chat("default", h.runtime.default_session().feature_snapshot());
        seed_completed_turn(&h.runtime, run, "model turn", "model answer").await;
        h.runtime.default_session().restore_messages().await.unwrap();
        let model_history: Vec<(String, String)> = h
            .runtime
            .default_session()
            .agent
            .messages()
            .await
            .into_iter()
            .map(|m| (m.role().to_string(), m.text_for_storage()))
            .collect();
        assert!(model_history.iter().any(|(_, t)| t == "model turn"));
        assert!(model_history.iter().any(|(_, t)| t == "model answer"));

        h.app.start_shell_command("!printf typed-shell".to_string());
        finish_pending_turn(&mut h.app).await;
        assert!(h.app.conversation.iter().any(|turn| {
            turn.items.iter().any(|item| {
                matches!(
                    &item.content,
                    ConversationItemContent::Command { output, exit_code: Some(0), .. }
                        if output.contains("typed-shell")
                )
            })
        }));

        h.app.start_workflow_run("typed".to_string());
        finish_pending_turn(&mut h.app).await;
        assert!(h.app.conversation.iter().any(|turn| {
            turn.run_kind == RunKind::Workflow
                && turn.items.iter().any(|item| {
                    matches!(
                        &item.content,
                        ConversationItemContent::Workflow { name, output }
                            if name == "typed" && output["answer"] == 42
                    )
                })
        }));

        h.app.start_shell_command("!false".to_string());
        finish_pending_turn(&mut h.app).await;
        let failed_run_id = h
            .app
            .conversation
            .iter()
            .rev()
            .find(|t| turn_user_text(t) == Some("!false"))
            .map(|t| t.run_id.clone())
            .unwrap();
        assert_eq!(
            h.app.conversation.iter().find(|t| t.run_id == failed_run_id).unwrap().status,
            ConversationStatus::Failed
        );

        h.app.handle_undo_command().await;
        let after_undo: Vec<(String, String)> = h
            .runtime
            .default_session()
            .agent
            .messages()
            .await
            .into_iter()
            .map(|m| (m.role().to_string(), m.text_for_storage()))
            .collect();
        assert_eq!(after_undo, model_history);
        assert_eq!(
            h.runtime
                .store
                .get_conversation_turn("default", &failed_run_id)
                .await
                .unwrap()
                .unwrap()
                .disposition,
            ConversationDisposition::Undone
        );

        h.app.handle_redo_command().await;
        finish_pending_turn(&mut h.app).await;
        assert!(h.app.conversation.iter().any(|t| {
            t.run_id != failed_run_id
                && t.disposition == ConversationDisposition::Visible
                && turn_user_text(t) == Some("!false")
        }));

        h.app.handle_command("/clear").await;
        assert!(h.runtime.context.restore_window("default").await.unwrap().is_empty());
        let restored = h.runtime.store.load_conversation_turns("default").await.unwrap();
        assert!(restored.iter().all(|t| turn_user_text(t).is_none()));
        h.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compact_queues_a_checkpoint_without_removing_original_history() {
        let mut h = TestHarness::start(&[("vendor/model", "Model")], None).await;
        let run = RunContext::external(
            "default",
            "visible-run",
            h.runtime.default_session().feature_snapshot(),
        );
        seed_completed_turn(&h.runtime, run, "keep me", "retained answer").await;
        h.app.conversation = h.runtime.store.load_conversation_turns("default").await.unwrap();
        let original = h.app.conversation[0].clone();
        let before = h.runtime.context.history("default", 0, 100).await.unwrap();
        h.app.handle_compact_command().await;
        assert_eq!(h.app.conversation[0], original);
        assert!(h.app.conversation.iter().any(|turn| {
            turn.items.iter().any(|item| {
                matches!(&item.content, ConversationItemContent::Notice { text, .. } if text.contains("checkpoint will be saved"))
            })
        }));
        let after = h.runtime.context.history("default", 0, 100).await.unwrap();
        assert_eq!(&after.entries[..before.entries.len()], before.entries);
        let loaded = h.runtime.store.load_conversation_turns("default").await.unwrap();
        assert_eq!(loaded[0].run_id, "visible-run");
        assert!(serde_json::to_string(&loaded).unwrap().contains("retained answer"));
        h.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn original_history_commands_render_populated_pages_without_copying_history() {
        let mut h = TestHarness::start(&[("vendor/model", "Model")], None).await;
        let run = RunContext::chat("default", h.runtime.default_session().feature_snapshot());
        let original = h
            .runtime
            .context
            .append(
                &run,
                "tui-original".into(),
                mmdb::context::HistoryKind::Notice,
                json!({"a_text": "可展开的原文 Original source", "detail": "page two".repeat(1300)}),
            )
            .await
            .unwrap();
        let sequence = original.history_sequence.unwrap();
        let initial_count = h.runtime.context.history("default", 0, 100).await.unwrap().entries.len();

        h.app.handle_command("/history").await;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| h.app.draw(frame)).unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Read: /source"), "{rendered}");
        assert!(rendered.contains("Notice"));

        h.app.handle_command(&format!("/source {sequence}")).await;
        assert!(serde_json::to_string(&h.app.conversation).unwrap().contains("Original source"));
        h.app.handle_command(&format!("/source {sequence} 8192")).await;
        terminal.draw(|frame| h.app.draw(frame)).unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("page two"));
        assert!(rendered.contains("Next offset"));
        assert_eq!(
            h.runtime.context.history("default", 0, 100).await.unwrap().entries.len(),
            initial_count
        );
        h.shutdown().await;
    }

    #[cfg(feature = "feature-workflow")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_inspect_and_resume_project_durable_state() {
        use crate::runtime::graph::model::{
            EffectClass, GraphDefinition, GraphLimits, GraphNode, NodeKind, Predicate, RetryPolicy,
            ValueBinding, GRAPH_SCHEMA_VERSION,
        };
        let test_graph = |graph_id: &str| GraphDefinition {
            schema_version: GRAPH_SCHEMA_VERSION,
            graph_id: graph_id.to_string(),
            entry_node_id: "ready-node".to_string(),
            terminal_node_ids: vec!["ready-node".to_string()],
            nodes: vec![GraphNode {
                node_id: "ready-node".to_string(),
                kind: NodeKind::Guard {
                    predicate: Predicate::Truthy {
                        value: ValueBinding::Literal {
                            value: Value::Bool(true),
                        },
                    },
                },
                effect_class: EffectClass::Pure,
                input_bindings: Vec::new(),
                output_pointer: None,
                idempotency_key: None,
                retry_policy: RetryPolicy::default(),
                timeout_ms: None,
            }],
            edges: Vec::new(),
            limits: GraphLimits::default(),
        };

        let mut h = TestHarness::start(&[("vendor/model", "Model")], None).await;
        h.app.conversation.clear();
        let run = h
            .runtime
            .graph_engine()
            .unwrap()
            .create_run(crate::runtime::graph::GraphRunRequest::new(
                "tui-test",
                test_graph("tui-inspect"),
                json!({}),
            ))
            .await
            .unwrap();
        h.app.handle_command(&format!("/graph inspect {} 5", run.run_id)).await;
        finish_pending_turn(&mut h.app).await;
        let notice = h
            .app
            .conversation
            .iter()
            .flat_map(|t| &t.items)
            .find_map(|item| match &item.content {
                ConversationItemContent::Notice { text, .. } if text.contains("Graph run snapshot") => {
                    Some(text)
                }
                _ => None,
            })
            .expect("graph snapshot notice");
        assert!(notice.contains(r#""status": "planned""#));
        assert!(notice.contains(r#""activePlanRevision": 1"#));
        assert!(notice.contains("ready-node"));
        assert!(notice.contains("events"));

        let run2 = h
            .runtime
            .graph_engine()
            .unwrap()
            .create_run(crate::runtime::graph::GraphRunRequest::new(
                "tui-test",
                test_graph("tui-complete"),
                json!({}),
            ))
            .await
            .unwrap();
        h.runtime
            .run_graph_op(run2.run_id.clone(), |e, id| async move {
                e.suspend(&id, json!({"reason": "test"})).await
            })
            .await
            .unwrap();
        h.app.handle_command(&format!("/graph resume {}", run2.run_id)).await;
        assert!(h.app.is_pending());
        finish_pending_turn(&mut h.app).await;
        assert!(!h.app.is_pending());
        let output = h
            .app
            .conversation
            .iter()
            .flat_map(|t| &t.items)
            .find_map(|item| match &item.content {
                ConversationItemContent::Workflow { name, output } if name == "Graph workflow" => {
                    Some(output)
                }
                _ => None,
            })
            .expect("typed graph workflow output");
        assert_eq!(output["run"]["value"]["status"], "completed");
        assert_eq!(output["run"]["value"]["activePlanRevision"], 1);
        assert_eq!(output["nodeExecutions"][0]["value"]["nodeId"], "ready-node");
        assert_eq!(output["nodeExecutions"][0]["value"]["status"], "succeeded");
        assert!(output["events"].as_array().is_some_and(|e| !e.is_empty()));
        let restored = h.runtime.store.load_conversation_turns("default").await.unwrap();
        assert!(restored.iter().flat_map(|t| &t.items).any(|item| matches!(
            &item.content,
            ConversationItemContent::Workflow { name, .. } if name == "Graph workflow"
        )));
        h.shutdown().await;
    }

    #[cfg(feature = "feature-workflow")]
    async fn finish_pending_turn(app: &mut ChatTuiApp) {
        loop {
            let event = tokio::time::timeout(std::time::Duration::from_secs(5), app.events_rx.recv())
                .await
                .expect("turn timed out")
                .expect("event channel closed");
            let finished = matches!(
                &event,
                AppEvent::TurnFinished { .. } | AppEvent::DaemonResult { .. }
            );
            app.handle_app_event(event).await;
            if finished {
                break;
            }
        }
    }
}
