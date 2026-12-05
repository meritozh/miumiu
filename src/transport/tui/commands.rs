use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{json, Value};

#[cfg(test)]
use crate::llm::types::ChatMessage;
use crate::memory::system::{MemoryCitation, MemoryResponse, OperatorMemoryCommand};
use crate::runtime::conversation::{
    ConversationDisposition, ConversationEvent, ConversationItemContent, ConversationTurnRecord,
    NoticeLevel,
};
#[cfg(test)]
use crate::runtime::conversation::{ConversationItemRecord, ConversationStatus, ToolCategory};
#[cfg(test)]
use crate::runtime::graph::model::GraphRunStatus;
use crate::runtime::graph::templates::TemplateSelector;
use crate::runtime::graph::EffectResolution;
use crate::runtime::memory_record::{
    inspected_record_revision, parse_record_ref, record_ref_label,
};
use crate::runtime::run::RunKind;
use crate::runtime::task_broker::{TaskKind, TaskStatus};

use super::slash::{SlashCommand, SlashEntry, SlashEntryKind};
use super::state::{AppEvent, ChatTuiApp, FocusPane, ProviderSummary, SessionPickerEntry};

pub(crate) use crate::transport::input::build_file_reference_prefix;
#[cfg(test)]
use crate::transport::input::truncate_utf8_bytes;
#[cfg(test)]
use crate::transport::input::{extract_file_references, MAX_FILE_REFERENCES};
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
/template run <template-id> active [--inputs <json-object>]
/template run <template-id> version <number> [--inputs <json-object>]

Only published immutable versions are runnable. These commands never promote or activate candidates.";

#[derive(Debug, Clone, PartialEq)]
enum GraphSlashOperation {
    Help,
    List {
        limit: usize,
    },
    Inspect {
        run_id: String,
        event_limit: usize,
    },
    Goal {
        goal: String,
        inputs: Value,
    },
    Cancel {
        run_id: String,
    },
    Suspend {
        run_id: String,
        reason: Value,
    },
    Resume {
        run_id: String,
    },
    Approve {
        run_id: String,
        approved: bool,
        payload: Value,
    },
    ResolveEffect {
        run_id: String,
        resolution: EffectResolution,
    },
}

#[derive(Debug, Clone, PartialEq)]
enum TemplateSlashOperation {
    Help,
    List {
        template_id: Option<String>,
    },
    Run {
        template_id: String,
        selector: TemplateSelector,
        inputs: Value,
    },
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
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

    async fn harness_command(&mut self, input: &str) -> Result<String> {
        use crate::daemon::client::{ChatSubmission, DaemonClient};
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
                let command = BoundCommand::observed(key, revision, serde_json::from_str(args)?);
                let receipt: ControlReceipt = self
                    .daemon
                    .post_json("/v1/harness/attempts/control", &command)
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
                anyhow::ensure!(
                    !profile.is_empty(),
                    "Usage: /harness next <profile|auto> [checkout]"
                );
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
                let url = format!(
                    "/v1/sessions/{}/goals",
                    DaemonClient::path_segment(session)?
                );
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

    pub(crate) async fn handle_command(&mut self, input: &str) -> Result<()> {
        let (token, tail) = split_command_head(input);
        let command = token.trim_start_matches('/');

        let Some(entry) = self.slash_registry.find_exact(command).cloned() else {
            self.push_system_message(&format!("Unknown command: /{command}. Try /help"));
            return Ok(());
        };

        match entry.kind {
            SlashEntryKind::Command(SlashCommand::Help) => {
                let help = self.help_text();
                self.push_system_message(&help);
            }
            SlashEntryKind::Command(SlashCommand::Harness) => {
                let result = self.harness_command(tail.trim()).await;
                self.push_system_message(&result.unwrap_or_else(|e| e.to_string()));
            }
            SlashEntryKind::Command(SlashCommand::Model) => {
                self.handle_model_command(tail.trim()).await
            }
            SlashEntryKind::Command(SlashCommand::Abort) => self.handle_abort_command().await,
            SlashEntryKind::Command(SlashCommand::Panel) => self.handle_panel_command(),
            SlashEntryKind::Command(SlashCommand::Status) => self.handle_status_command().await,
            SlashEntryKind::Command(SlashCommand::Memory) => {
                self.handle_memory_command(tail.trim()).await
            }
            SlashEntryKind::Command(SlashCommand::Logs) => {
                self.handle_logs_command(tail.trim()).await
            }
            SlashEntryKind::Command(SlashCommand::Reload) => self.handle_reload_command().await,
            SlashEntryKind::Command(SlashCommand::Tasks) => self.handle_tasks_command(),
            SlashEntryKind::Command(SlashCommand::Sessions) => self.handle_sessions_command().await,
            SlashEntryKind::Command(SlashCommand::Export) => {
                self.handle_export_command(tail.trim()).await
            }
            SlashEntryKind::Command(SlashCommand::Undo) => self.handle_undo_command().await,
            SlashEntryKind::Command(SlashCommand::Redo) => self.handle_redo_command().await?,
            SlashEntryKind::Command(SlashCommand::Compact) => self.handle_compact_command().await,
            SlashEntryKind::Command(SlashCommand::Thinking) => {
                self.thinking_visible = !self.thinking_visible;
                let state = if self.thinking_visible {
                    "shown"
                } else {
                    "hidden"
                };
                self.push_system_message(&format!("Reasoning blocks are now {state}."));
            }
            SlashEntryKind::Command(SlashCommand::Providers) => self.handle_providers_command(),
            SlashEntryKind::Command(SlashCommand::Models) => {
                self.handle_models_command(tail.trim())
            }
            SlashEntryKind::Command(SlashCommand::Exit) => {
                self.should_quit = true;
            }
            SlashEntryKind::Command(SlashCommand::Clear) => {
                let session_id = self.active_session.as_str().to_string();
                if let Err(error) = self.daemon.clear_session(&session_id).await {
                    self.push_system_message(&format!("Could not clear the conversation: {error}"));
                    return Ok(());
                }
                self.conversation.clear();
                self.activity.clear();
                self.redo_inputs.clear();
                self.expansion_overrides.clear();
                self.selected_block = None;
                self.push_durable_notice(
                    "Transcript cleared and agent history reset.",
                    NoticeLevel::Info,
                )
                .await;
            }
            SlashEntryKind::Command(SlashCommand::New) => {
                let new_id = uuid::Uuid::new_v4().to_string();
                self.switch_to_session(&new_id, true).await;
            }
            SlashEntryKind::Command(SlashCommand::Session) => {
                self.handle_session_command(tail.trim()).await;
            }
            SlashEntryKind::Command(SlashCommand::Tools) => {
                let body = self
                    .tools
                    .iter()
                    .map(|tool| format!("- {}: {}", tool.name, tool.description))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&body);
            }
            SlashEntryKind::Command(SlashCommand::Tool) => {
                let name = tail.trim();
                match self.tools.iter().find(|tool| tool.name == name) {
                    Some(tool) => {
                        let schema = serde_json::to_string_pretty(&tool.parameters_schema)
                            .unwrap_or_default();
                        self.push_system_message(&format!(
                            "{}\n{}\n{}",
                            tool.name, tool.description, schema
                        ));
                    }
                    None => self.push_system_message(&format!("Unknown tool: {name}")),
                }
            }
            SlashEntryKind::Command(SlashCommand::Agents) => {
                let agents = self
                    .agents
                    .iter()
                    .map(|agent| format!("- {agent}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&agents);
            }
            SlashEntryKind::Command(SlashCommand::Agent) => match tail.trim() {
                "" => self.push_system_message("Usage: /agent <name|off>"),
                "off" => {
                    self.apply_agent_target(None);
                }
                name => self.apply_agent_target(Some(name.to_string())),
            },
            SlashEntryKind::Command(SlashCommand::Skills) => {
                if self.skills.is_empty() {
                    self.push_system_message("No skills found.");
                } else {
                    let body = self
                        .skills
                        .iter()
                        .map(|skill| format!("- /{}: {}", skill.name, skill.preview))
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_system_message(&body);
                }
            }
            SlashEntryKind::Command(SlashCommand::Skill) => match tail.trim() {
                "" => self.push_system_message("Usage: /skill <name|off>"),
                "off" => {
                    self.active_skill = None;
                    self.push_system_message("Cleared active skill.");
                }
                name => match self.skills.iter().find(|skill| skill.name == name) {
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
            SlashEntryKind::Skill { skill_name } => match tail.trim() {
                "" => {
                    self.active_skill = Some(skill_name.clone());
                    self.push_system_message(&format!("Activated skill '/{skill_name}'"));
                }
                prompt => {
                    self.start_slash_skill_turn(skill_name, prompt.to_string())
                        .await?;
                }
            },
            SlashEntryKind::Command(SlashCommand::Workflows) => {
                if self.rhai_workflows.is_empty() {
                    self.push_system_message("No Rhai workflow scripts found. Place .rhai files in your workflows directory.");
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
                let name = tail.trim();
                if name.is_empty() {
                    self.push_system_message(
                        "Usage: /workflow <name>  — run a Rhai workflow script",
                    );
                } else {
                    self.start_workflow_run(name.to_string()).await?;
                }
            }
            SlashEntryKind::Command(SlashCommand::History) => {
                let result = async {
                    let after = if tail.trim().is_empty() {
                        0
                    } else {
                        tail.trim().parse::<u64>()?
                    };
                    let page: mmdb::context::HistoryPage = serde_json::from_value(
                        self.daemon
                            .read_context(&crate::runtime::context::ContextReadRequest::History {
                                session: self.active_session.clone(),
                                after,
                                limit: 20,
                            })
                            .await?,
                    )?;
                    let rows = page
                        .entries
                        .iter()
                        .filter_map(|header| {
                            header.history.as_ref().map(|history| {
                                format!(
                                    "{}  {:?}  {} bytes",
                                    history.sequence, history.kind, header.payload.bytes
                                )
                            })
                        })
                        .collect::<Vec<_>>();
                    Ok::<_, anyhow::Error>(format!(
                        "{}\nRead: /source <sequence> [offset]\nNext history position: {:?}",
                        rows.join("\n"),
                        page.next_sequence
                    ))
                }
                .await;
                self.show_context_page(
                    &result.unwrap_or_else(|error| format!("History read failed: {error}")),
                );
            }
            SlashEntryKind::Command(SlashCommand::Source) => {
                let result = async {
                    let mut args = tail.split_whitespace();
                    let sequence = args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("Usage: /source <sequence> [offset]"))?
                        .parse::<u64>()?;
                    let offset = args.next().map(str::parse::<u64>).transpose()?.unwrap_or(0);
                    anyhow::ensure!(args.next().is_none(), "Usage: /source <sequence> [offset]");
                    let source = self
                        .daemon
                        .read_context_text(&crate::daemon::protocol::ContextTextRequest {
                            session: self.active_session.clone(),
                            sequence,
                            offset,
                            limit: 8192,
                        })
                        .await?;
                    Ok::<_, anyhow::Error>(format!(
                        "Source {sequence} at byte {offset}:\n{}\nNext offset: {:?}",
                        source.text, source.next_offset
                    ))
                }
                .await;
                self.show_context_page(
                    &result.unwrap_or_else(|error| format!("Source read failed: {error}")),
                );
            }
            SlashEntryKind::Command(SlashCommand::Graph) => {
                self.handle_graph_workflow_command(tail).await;
            }
            SlashEntryKind::Command(SlashCommand::Template) => {
                self.handle_graph_template_command(tail).await;
            }
        }

        Ok(())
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
            format!(
                "{} loaded skill slash command(s). Type /skills to inspect them.",
                self.skills.len()
            )
        };

        format!(
            "Commands:\n{}\n\nKeyboard: Ctrl+P actions, Ctrl+B runtime details, Ctrl+O fold operations, Ctrl+T thinking. Esc closes the innermost surface, aborts active work, or asks for unmodified Enter confirmation before clearing a draft. Ctrl+C aborts without quitting, asks for unmodified Enter confirmation before clearing an idle draft, or asks for one before quitting from an idle empty composer.\nEditing: Shift+Enter newline where supported, Up/Down history, Ctrl+A/E move, Ctrl+W/U/K delete.\nInline: @agent routes, @path attaches file context, !cmd runs shell when the active profile includes process/shell.\n\n{skill_hint}",
            commands.join("\n")
        )
    }

    async fn handle_graph_workflow_command(&mut self, tail: &str) {
        let operation = match parse_graph_slash_operation(tail) {
            Ok(operation) => operation,
            Err(error) => {
                self.push_system_message(&format!("{error}\n\n{GRAPH_COMMAND_HELP}"));
                return;
            }
        };
        let daemon = self.daemon.clone();
        let session_id = self.active_session.clone();
        let request = match operation {
            GraphSlashOperation::Help => {
                self.push_system_message(GRAPH_COMMAND_HELP);
                return;
            }
            GraphSlashOperation::List { limit } => DaemonUiRequest::Get {
                path: "/graph/runs".to_string(),
                query: vec![("limit".to_string(), limit.to_string())],
            },
            GraphSlashOperation::Inspect {
                run_id,
                event_limit,
            } => DaemonUiRequest::Get {
                path: format!("/graph/runs/{run_id}"),
                query: vec![("eventsLimit".to_string(), event_limit.to_string())],
            },
            GraphSlashOperation::Goal { goal, inputs } => DaemonUiRequest::Post {
                path: "/graph/runs/dynamic".to_string(),
                body: json!({ "threadId": session_id, "goal": goal, "inputs": inputs }),
            },
            GraphSlashOperation::Cancel { run_id } => DaemonUiRequest::Post {
                path: format!("/graph/runs/{run_id}/cancel"),
                body: json!({}),
            },
            GraphSlashOperation::Suspend { run_id, reason } => DaemonUiRequest::Post {
                path: format!("/graph/runs/{run_id}/suspend"),
                body: json!({ "reason": reason }),
            },
            GraphSlashOperation::Resume { run_id } => DaemonUiRequest::Post {
                path: format!("/graph/runs/{run_id}/resume"),
                body: json!({}),
            },
            GraphSlashOperation::Approve {
                run_id,
                approved,
                payload,
            } => DaemonUiRequest::Post {
                path: format!("/graph/runs/{run_id}/approval"),
                body: json!({ "approved": approved, "payload": payload }),
            },
            GraphSlashOperation::ResolveEffect { run_id, resolution } => {
                let body = match resolution {
                    EffectResolution::Committed {
                        output,
                        external_receipt_id,
                    } => json!({
                        "committed": true,
                        "output": output,
                        "externalReceiptId": external_receipt_id,
                    }),
                    EffectResolution::NotCommitted { retry } => json!({
                        "committed": false,
                        "retry": retry,
                    }),
                };
                DaemonUiRequest::Post {
                    path: format!("/graph/runs/{run_id}/effect"),
                    body,
                }
            }
        };
        self.start_daemon_operation(daemon, request, format!("/graph {tail}"));
    }

    async fn handle_graph_template_command(&mut self, tail: &str) {
        let operation = match parse_template_slash_operation(tail) {
            Ok(operation) => operation,
            Err(error) => {
                self.push_system_message(&format!("{error}\n\n{TEMPLATE_COMMAND_HELP}"));
                return;
            }
        };
        let request = match operation {
            TemplateSlashOperation::Help => {
                self.push_system_message(TEMPLATE_COMMAND_HELP);
                return;
            }
            TemplateSlashOperation::List { template_id } => DaemonUiRequest::Get {
                path: template_id
                    .map(|id| format!("/graph/templates/{id}/versions"))
                    .unwrap_or_else(|| "/graph/templates".to_string()),
                query: vec![("limit".to_string(), "100".to_string())],
            },
            TemplateSlashOperation::Run {
                template_id,
                selector,
                inputs,
            } => {
                let selector = match selector {
                    TemplateSelector::Active => json!({ "selector": "active" }),
                    TemplateSelector::Version(version) => {
                        json!({ "selector": "version", "version": version })
                    }
                };
                let mut body = selector;
                body["threadId"] = json!(self.active_session);
                body["inputs"] = inputs;
                DaemonUiRequest::Post {
                    path: format!("/graph/templates/{template_id}/runs"),
                    body,
                }
            }
        };
        self.start_daemon_operation(self.daemon.clone(), request, format!("/template {tail}"));
    }

    fn start_daemon_operation(
        &mut self,
        daemon: std::sync::Arc<crate::daemon::client::DaemonClient>,
        request: DaemonUiRequest,
        input: String,
    ) {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for it to finish.");
            return;
        }
        self.pending = true;
        self.pending_turn_id = None;
        self.next_daemon_operation_id = self.next_daemon_operation_id.wrapping_add(1);
        let operation_id = self.next_daemon_operation_id;
        self.pending_daemon_operation_id = Some(operation_id);
        let session_id = self.active_session.clone();
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let result: anyhow::Result<String> = async {
                match request {
                    DaemonUiRequest::Get { path, query } => {
                        let query = query
                            .iter()
                            .map(|(key, value)| (key.as_str(), value.clone()))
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
                            let turn = daemon
                                .run_session_command(
                                    &session_id,
                                    &crate::daemon::protocol::SessionCommandRequest {
                                        operation_id: uuid::Uuid::new_v4().to_string(),
                                        command:
                                            crate::daemon::protocol::SessionCommand::GraphSnapshot {
                                                run_id: run_id.to_string(),
                                                input,
                                            },
                                    },
                                )
                                .await?;
                            let _ = events_tx
                                .send(AppEvent::Conversation(ConversationEvent::TurnStarted {
                                    session_id: session_id.clone(),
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
            }
            .await;
            let result = result.map_err(|error| error.to_string());
            let _ = events_tx
                .send(AppEvent::DaemonResult {
                    operation_id,
                    result,
                })
                .await;
        });
    }

    pub(crate) async fn handle_abort_command(&mut self) {
        if !self.pending {
            self.push_system_message("No turn is currently running.");
            return;
        }
        if self.pending_turn_id.is_none() {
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

    fn handle_panel_command(&mut self) {
        self.toggle_panel();
        let state = if self.panel_visible {
            "shown"
        } else {
            "hidden"
        };
        self.push_system_message(&format!("Details panel {state}."));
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
        let provider_count = self.providers.len();
        let enabled_provider_count = self
            .providers
            .iter()
            .filter(|provider| provider.enabled)
            .count();
        let mcp_statuses = &bootstrap.mcp;
        let connected_mcp = mcp_statuses
            .iter()
            .filter(|status| status.connected)
            .count();
        let mcp_tools: usize = mcp_statuses.iter().map(|status| status.tool_count).sum();
        let metrics = &bootstrap.metrics;
        let named_sessions = bootstrap.sessions.len();
        let workflow_count = bootstrap.workflows.len();
        let rhai_count = bootstrap.rhai_workflows.len();
        let running_tasks = self
            .tasks
            .iter()
            .filter(|task| task.status == TaskStatus::Running)
            .count();
        let running_sub_agents = self
            .sub_agents
            .iter()
            .filter(|agent| {
                matches!(
                    agent.status,
                    crate::agent::subagent::SubAgentStatus::Spawning
                        | crate::agent::subagent::SubAgentStatus::Running
                )
            })
            .count();
        let feature_profile = &bootstrap.feature_snapshot;
        let feature_ids = feature_profile
            .grants
            .values()
            .map(|grant| grant.feature.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let body = format!(
            "Bundle: {}\nProfile: {} r{} ({})\nFeatures: {feature_ids}\nSession: {}\nModel: {model}\nAgent: {}\nSkill: {}\nProviders: {enabled_provider_count}/{provider_count} enabled\nMCP: {connected_mcp}/{} connected, {mcp_tools} tool(s)\nWorkflows: {workflow_count} definition(s), {rhai_count} Rhai script(s)\nTasks: {running_tasks} running, {} visible\nSub-agents: {running_sub_agents} running, {} visible\nSessions: {} named, {} total\nMetrics: {} turn(s), {} active, {} tool call(s), {} memory write(s), {}s uptime",
            bootstrap.bundle_name,
            feature_profile.profile_id,
            feature_profile.profile_revision,
            feature_profile.digest,
            self.active_session.as_str(),
            self.active_agent
                .as_deref()
                .map(|agent| format!("@{agent}"))
                .unwrap_or_else(|| "@main".to_string()),
            self.active_skill.as_deref().unwrap_or("none"),
            mcp_statuses.len(),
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
        if query.is_empty() {
            self.push_system_message("Usage: /memory <query> | /memory retract <typed-id>");
            return;
        }

        if query == "retract" {
            self.push_system_message("Usage: /memory retract <typed-id>");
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
                Err(error) => {
                    self.push_system_message(&format!("Memory retract failed: {error}"));
                }
            }
            return;
        }

        let response = self
            .daemon
            .execute_memory(&OperatorMemoryCommand::Recall {
                query: query.to_string(),
                limit: 10,
            })
            .await;
        match response {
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
        let logs = match self.daemon.recent_logs(limit).await {
            Ok(logs) => logs,
            Err(error) => {
                self.push_system_message(&format!("Log query failed: {error}"));
                return;
            }
        };
        match kind {
            "turns" => match logs.turns {
                turns if turns.is_empty() => {
                    self.push_system_message("No chat turns recorded yet.");
                }
                turns => {
                    let body = turns
                        .iter()
                        .map(|turn| {
                            let status = match &turn.error {
                                Some(error) => {
                                    format!("{} ({})", turn.status, truncate_str(error, 42))
                                }
                                None => turn.status.clone(),
                            };
                            format!(
                                "- {}  {:<12}  session={}  {}",
                                short_id(&turn.turn_id),
                                status,
                                short_id(&turn.session_id),
                                format_ts(turn.started_at_ts)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_system_message(&format!("Recent turns:\n{body}"));
                }
            },
            "tools" => match logs.tools {
                calls if calls.is_empty() => {
                    self.push_system_message("No tool calls recorded yet.");
                }
                calls => {
                    let body = calls
                        .iter()
                        .map(|call| {
                            let status = match &call.error {
                                Some(error) => {
                                    format!("{} ({})", call.status, truncate_str(error, 38))
                                }
                                None => call.status.clone(),
                            };
                            format!(
                                "- {:<28} {:<12} {}",
                                truncate_str(&call.tool_name, 28),
                                status,
                                format_ts(call.started_at_ts)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_system_message(&format!("Recent tool calls:\n{body}"));
                }
            },
            _ => self.push_system_message("Usage: /logs [turns|tools] [limit]"),
        }
    }

    async fn handle_reload_command(&mut self) {
        match self
            .daemon
            .post_json::<Value, _>("/reload", &json!({}))
            .await
        {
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
                    truncate_str(&task.label, 56)
                );
                if let Some(progress) = &task.progress {
                    line.push_str(&format!(" — {}", truncate_str(progress, 56)));
                }
                if let Some(error) = &task.error {
                    line.push_str(&format!(" ({})", truncate_str(error, 48)));
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.push_system_message(&format!("Background tasks:\n{body}"));
    }

    pub(crate) async fn handle_sessions_command(&mut self) {
        if self.pending {
            self.push_system_message("Wait for the current turn before switching conversations.");
            return;
        }
        self.save_current_session_conversation();
        let current = self.active_session.as_str().to_string();
        let persisted = match self.daemon.bootstrap().await {
            Ok(bootstrap) => bootstrap.sessions,
            Err(error) => {
                self.push_system_message(&format!("Could not load conversations: {error}"));
                return;
            }
        };
        let mut entries = Vec::with_capacity(persisted.len() + self.known_sessions.len());
        for summary in persisted {
            entries.push(SessionPickerEntry {
                id: summary.session_id,
                title: one_line(&summary.title),
                preview: one_line(&summary.preview),
                status: summary.status,
                turn_count: summary.turn_count,
                updated_at_ts: summary.updated_at_ts,
                live: true,
            });
        }
        for id in self.known_sessions.clone() {
            if entries.iter().any(|entry| entry.id == id) {
                continue;
            }
            let conversation = if id == current {
                &self.conversation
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
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| id.clone());
            let preview = conversation
                .iter()
                .rev()
                .find_map(turn_assistant_text)
                .map(one_line)
                .unwrap_or_default();
            entries.push(SessionPickerEntry {
                id: id.clone(),
                title,
                preview,
                status: "idle".to_string(),
                turn_count: conversation
                    .iter()
                    .filter(|turn| {
                        turn.disposition == ConversationDisposition::Visible
                            && turn_user_text(turn).is_some()
                    })
                    .count(),
                updated_at_ts: 0,
                live: true,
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
                self.active_session.as_str()
            ));
            return;
        }

        if tail == "list" {
            self.handle_sessions_command().await;
            return;
        }

        let mut parts = tail.split_whitespace();
        let Some(id) = parts.next() else {
            self.push_system_message("Usage: /session <id>");
            return;
        };
        if parts.next().is_some() {
            self.push_system_message("Usage: /session <id>");
            return;
        }

        self.switch_to_session(id, false).await;
    }

    pub(crate) async fn switch_to_session(&mut self, id: &str, fresh: bool) {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return;
        }

        let current = self.active_session.as_str();
        if !fresh && current == id {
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
        // Re-read current source availability even when this session was
        // previously displayed; a cached turn may have been withdrawn.
        self.session_conversations.remove(id);
        if fresh {
            self.conversation.clear();
        } else {
            self.conversation = snapshot.conversations;
        }

        let action = if fresh {
            "Started a new session"
        } else {
            "Switched session"
        };
        self.push_system_message(&format!("{action}: {id}"));
    }

    fn save_current_session_conversation(&mut self) {
        let id = self.active_session.as_str().to_string();
        self.session_conversations
            .insert(id, self.conversation.clone());
    }

    fn ensure_known_session(&mut self, id: &str) {
        if !self.known_sessions.iter().any(|known| known == id) {
            self.known_sessions.push(id.to_string());
        }
    }

    pub(crate) async fn restore_initial_session(&mut self) {
        let id = self.active_session.as_str().to_string();
        let Ok(snapshot) = self.daemon.session(&id).await else {
            return;
        };
        self.tools = snapshot.tools;
        self.conversation = snapshot.conversations;
        if self.conversation.is_empty() {
            return;
        }
        self.ensure_known_session(&id);
    }

    pub(crate) fn close_session_picker(&mut self) {
        self.session_picker_open = false;
        self.session_picker_query.clear();
        self.session_picker_matches.clear();
        self.session_picker_selected = 0;
        self.session_picker_scroll = 0;
    }

    pub(crate) fn refresh_session_picker_matches(&mut self) {
        let query = self.session_picker_query.trim().to_lowercase();
        self.session_picker_matches = self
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
        self.session_picker_selected = self
            .session_picker_selected
            .min(self.session_picker_matches.len().saturating_sub(1));
        self.session_picker_scroll = 0;
    }

    pub(crate) fn select_next_session(&mut self) {
        if self.session_picker_matches.is_empty() {
            return;
        }
        self.session_picker_selected =
            (self.session_picker_selected + 1) % self.session_picker_matches.len();
    }

    pub(crate) fn select_previous_session(&mut self) {
        if self.session_picker_matches.is_empty() {
            return;
        }
        self.session_picker_selected = match self.session_picker_selected {
            0 => self.session_picker_matches.len() - 1,
            index => index - 1,
        };
    }

    pub(crate) async fn activate_selected_session(&mut self) {
        let Some(entry) = self
            .session_picker_matches
            .get(self.session_picker_selected)
            .cloned()
        else {
            return;
        };
        self.close_session_picker();
        if entry.id != self.active_session.as_str() {
            self.switch_to_session(&entry.id, false).await;
        }
    }

    async fn handle_export_command(&mut self, path: &str) {
        let path = if path.is_empty() {
            default_export_path()
        } else {
            path.to_string()
        };
        let content =
            export_conversation_markdown(self.active_session.as_str(), &self.conversation);
        let operation_id = uuid::Uuid::new_v4().to_string();
        match self
            .daemon
            .execute_tool(
                &operation_id,
                &self.active_session,
                "write",
                serde_json::json!({ "path": path, "content": content }),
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
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return;
        }
        match self
            .daemon
            .update_session_history(
                &self.active_session,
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

    async fn handle_redo_command(&mut self) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return Ok(());
        }

        let Some(input) = self.redo_inputs.pop() else {
            self.push_system_message("Nothing to redo.");
            return Ok(());
        };

        if input.trim_start().starts_with('!') {
            self.start_shell_command_inner(input, false).await?;
        } else if let Some(name) = input.trim().strip_prefix("/workflow ") {
            self.start_workflow_run(name.trim().to_string()).await?;
        } else {
            self.replay_turn(input).await?;
        }
        Ok(())
    }

    async fn handle_compact_command(&mut self) {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return;
        }

        match self
            .daemon
            .update_session_history(
                &self.active_session,
                &crate::daemon::protocol::SessionHistoryRequest::Compact { keep_recent: 6 },
            )
            .await
        {
            Ok(response) if response.compaction_requested => {
                self.push_durable_notice(
                    "A checkpoint will be saved before the next model call. The visible timeline is unchanged.",
                    NoticeLevel::Info,
                ).await;
            }
            Ok(_) => self.push_system_message("Nothing to compact yet."),
            Err(error) => self.push_system_message(&format!("Compaction failed: {error}")),
        }
    }

    async fn push_durable_notice(&mut self, text: &str, level: NoticeLevel) {
        match self
            .daemon
            .add_session_notice(
                &self.active_session,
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

    fn remove_last_visible_user_turn(&mut self) -> Option<(String, String, RunKind)> {
        let turn = self.conversation.iter_mut().rev().find(|turn| {
            turn.disposition == ConversationDisposition::Visible && turn_user_text(turn).is_some()
        })?;
        let input = turn_user_text(turn)?.to_string();
        turn.disposition = ConversationDisposition::Undone;
        Some((input, turn.run_id.clone(), turn.run_kind))
    }

    pub(crate) async fn start_shell_command(&mut self, original_input: String) -> Result<()> {
        self.start_shell_command_inner(original_input, true).await
    }

    async fn start_shell_command_inner(
        &mut self,
        original_input: String,
        clear_redo: bool,
    ) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for it to finish.");
            return Ok(());
        }
        if clear_redo {
            self.redo_inputs.clear();
        }

        if original_input.trim_start_matches('!').trim().is_empty() {
            return Ok(());
        }
        self.start_session_command(crate::daemon::protocol::SessionCommand::Shell {
            input: original_input,
        });
        Ok(())
    }

    fn start_session_command(&mut self, command: crate::daemon::protocol::SessionCommand) {
        self.pending = true;
        self.pending_turn_id = None;
        self.next_daemon_operation_id = self.next_daemon_operation_id.wrapping_add(1);
        let operation_id = self.next_daemon_operation_id;
        self.pending_daemon_operation_id = Some(operation_id);
        let daemon = self.daemon.clone();
        let session_id = self.active_session.clone();
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let result = daemon
                .run_session_command(
                    &session_id,
                    &crate::daemon::protocol::SessionCommandRequest {
                        operation_id: uuid::Uuid::new_v4().to_string(),
                        command,
                    },
                )
                .await;
            let result = match result {
                Ok(turn) => {
                    let _ = events_tx
                        .send(AppEvent::Conversation(ConversationEvent::TurnStarted {
                            session_id,
                            run_id: turn.run_id.clone(),
                            turn,
                        }))
                        .await;
                    Ok(String::new())
                }
                Err(error) => Err(error.to_string()),
            };
            let _ = events_tx
                .send(AppEvent::DaemonResult {
                    operation_id,
                    result,
                })
                .await;
        });
    }

    fn apply_bootstrap(&mut self, bootstrap: crate::daemon::protocol::DaemonBootstrap) {
        self.bundle_name = bootstrap.bundle_name;
        self.feature_snapshot = bootstrap.feature_snapshot;
        self.workspace_root = std::path::PathBuf::from(bootstrap.workspace_root);
        self.tools = bootstrap.tools;
        self.models = bootstrap.models;
        self.chat_route = bootstrap.chat_route;
        self.tasks = bootstrap.tasks;
        self.sub_agents = bootstrap.sub_agents;
        self.workflows = bootstrap.workflows;
        self.rhai_workflows = bootstrap.rhai_workflows;
        self.skills = super::support::load_skill_entries(&bootstrap.skills);
        self.providers = bootstrap
            .providers
            .into_iter()
            .map(|provider| ProviderSummary {
                id: provider.id,
                key_source: provider.key_source,
                enabled: provider.enabled,
                model_count: provider.model_count,
            })
            .collect();
    }

    async fn start_workflow_run(&mut self, name: String) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for it to finish.");
            return Ok(());
        }
        self.redo_inputs.clear();
        self.start_session_command(crate::daemon::protocol::SessionCommand::Workflow { name });
        Ok(())
    }

    async fn start_slash_skill_turn(&mut self, skill_name: String, prompt: String) -> Result<()> {
        let previous = self.active_skill.replace(skill_name);
        let result = self.start_turn_inner(prompt, true).await;
        self.active_skill = previous;
        result
    }

    fn handle_providers_command(&mut self) {
        let lines: Vec<String> = self
            .providers
            .iter()
            .map(|p| {
                let key = match &p.key_source {
                    crate::llm::registry::KeySource::None => "no key".to_string(),
                    crate::llm::registry::KeySource::Env(name) => format!("env {name}"),
                    crate::llm::registry::KeySource::Config => "config".to_string(),
                    crate::llm::registry::KeySource::Subscription => {
                        "ChatGPT subscription".to_string()
                    }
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
        use crate::llm::types::ProviderId;
        let filter_id = if filter.is_empty() {
            None
        } else {
            ProviderId::from_route_name(filter)
        };
        let models = self
            .models
            .iter()
            .filter(|model| filter_id.is_none_or(|provider| model.info.provider == provider))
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
                let modalities: String = m
                    .info
                    .capabilities
                    .modalities
                    .input
                    .iter()
                    .map(|x| x.badge())
                    .collect();
                let cost = m
                    .info
                    .cost
                    .as_ref()
                    .map(|c| format!("${:.2}/${:.2}", c.input, c.output))
                    .unwrap_or_else(|| "—".to_string());
                format!(
                    "  {:14}/{:32}  ctx={:>7}  out={:>6}  [{}]  {}{}{}  {}",
                    m.info.provider.as_route_name(),
                    truncate_str(&m.info.id, 32),
                    m.info.limit.context,
                    m.info.limit.output,
                    modalities,
                    if m.info.capabilities.tools {
                        "tool "
                    } else {
                        ""
                    },
                    if m.info.capabilities.reasoning {
                        "R "
                    } else {
                        ""
                    },
                    if m.info.capabilities.attachment {
                        "attach "
                    } else {
                        ""
                    },
                    cost,
                )
            })
            .collect();
        self.push_system_message(&lines.join("\n"));
    }

    async fn handle_model_command(&mut self, tail: &str) {
        match tail {
            "" => {
                self.input = "/model ".to_string();
                self.cursor = self.input.chars().count();
                self.focus = FocusPane::Input;
                self.refresh_slash_matches();
                if self.slash_matches.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.push_system_message(
                        "No switchable configured models. Add models under llm.providers.<provider>.models.",
                    );
                }
            }
            requested => {
                let Some((provider, model)) = requested.split_once('/') else {
                    self.push_system_message(
                        "Usage: /model <provider>/<model-id>  (e.g. anthropic/claude-sonnet-4-6)",
                    );
                    return;
                };
                match self.daemon.set_chat_route(provider, model, None).await {
                    Ok(()) => {
                        self.chat_route = Some(crate::llm::types::RouteConfig {
                            provider: provider.to_string(),
                            model: model.to_string(),
                            fallback: None,
                            reasoning_effort: None,
                        });
                        self.push_system_message(&format!(
                            "Chat route switched to {provider}/{model}. Next turn uses it."
                        ));
                    }
                    Err(error) => {
                        self.push_system_message(&format!("Cannot switch model: {error}"))
                    }
                }
            }
        }
    }

    /// Active chat model label for the status bar, e.g. "anthropic/claude-…".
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
            self.slash_matches = self.configured_model_matches(&query);
            self.slash_scroll = 0;
            self.slash_selected = self
                .slash_selected
                .min(self.slash_matches.len().saturating_sub(1));
            return;
        }

        let Some(query) = self.current_slash_query() else {
            self.slash_matches.clear();
            self.slash_selected = 0;
            self.slash_scroll = 0;
            return;
        };

        self.slash_matches = self.slash_registry.suggestions(query);
        // Reset scroll and selection whenever the match list changes.
        self.slash_scroll = 0;
        if self.slash_matches.is_empty() {
            self.slash_selected = 0;
        } else {
            self.slash_selected = self.slash_selected.min(self.slash_matches.len() - 1);
        }
    }

    fn configured_model_matches(&self, query: &str) -> Vec<SlashEntry> {
        use crate::llm::registry::ModelSource;

        let current = self.active_chat_model();
        let normalized = query.trim().to_lowercase();
        let mut models = self
            .models
            .iter()
            .filter(|model| model.source != ModelSource::Catalog)
            .filter(|model| model.selectable)
            .map(|model| {
                (
                    format!("{}/{}", model.info.provider.as_route_name(), model.info.id),
                    model.info.name.clone(),
                )
            })
            .collect::<Vec<_>>();

        if let Some(route) = current.as_ref() {
            let known = models.iter().any(|(candidate, _)| candidate == route);
            if !known {
                let Some((provider, model)) = route.split_once('/') else {
                    return Vec::new();
                };
                let Some(provider_id) = crate::llm::types::ProviderId::from_route_name(provider)
                else {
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
            && !self.slash_matches.is_empty()
    }

    pub(crate) fn current_slash_query(&self) -> Option<&str> {
        let query = self.input.strip_prefix('/')?;
        if query.contains(char::is_whitespace) {
            return None;
        }
        Some(query)
    }

    pub(crate) fn slash_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input && !self.slash_matches.is_empty()
    }

    pub(crate) fn select_next_slash(&mut self) {
        if self.slash_matches.is_empty() {
            return;
        }
        self.slash_selected = (self.slash_selected + 1) % self.slash_matches.len();
    }

    pub(crate) fn select_previous_slash(&mut self) {
        if self.slash_matches.is_empty() {
            return;
        }
        self.slash_selected = match self.slash_selected {
            0 => self.slash_matches.len() - 1,
            _ => self.slash_selected - 1,
        };
    }

    pub(crate) fn should_complete_slash_on_enter(&self) -> bool {
        let Some(query) = self.current_slash_query() else {
            return false;
        };
        if self.slash_registry.find_exact(query).is_some() {
            return false;
        }
        if self.slash_matches.is_empty() {
            return false;
        }
        match self.slash_matches.get(self.slash_selected) {
            Some(selected) => selected.name != query || self.slash_matches.len() > 1,
            None => false,
        }
    }

    pub(crate) fn apply_selected_slash_completion(&mut self) -> bool {
        let Some(selected) = self.slash_matches.get(self.slash_selected).cloned() else {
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
        if index >= self.slash_matches.len() {
            return false;
        }
        self.slash_selected = index;
        self.apply_selected_slash_completion()
    }

    pub(crate) async fn refresh_file_matches(&mut self) {
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents)
        else {
            self.clear_file_matches();
            return;
        };

        if !self.file_candidates_loaded {
            self.file_candidates = self.daemon.workspace_files().await.unwrap_or_default();
            self.file_candidates_loaded = true;
        }

        self.file_matches =
            fuzzy_file_matches(&self.file_candidates, &query.query, MAX_FILE_COMPLETIONS);
        self.file_scroll = 0;
        if self.file_matches.is_empty() {
            self.file_selected = 0;
        } else {
            self.file_selected = self.file_selected.min(self.file_matches.len() - 1);
        }
    }

    pub(crate) fn clear_file_matches(&mut self) {
        self.file_matches.clear();
        self.file_selected = 0;
        self.file_scroll = 0;
    }

    pub(crate) fn file_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input
            && self.slash_matches.is_empty()
            && !self.file_matches.is_empty()
    }

    pub(crate) fn select_next_file(&mut self) {
        if self.file_matches.is_empty() {
            return;
        }
        self.file_selected = (self.file_selected + 1) % self.file_matches.len();
    }

    pub(crate) fn select_previous_file(&mut self) {
        if self.file_matches.is_empty() {
            return;
        }
        self.file_selected = match self.file_selected {
            0 => self.file_matches.len() - 1,
            _ => self.file_selected - 1,
        };
    }

    pub(crate) fn should_complete_file_on_enter(&self) -> bool {
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents)
        else {
            return false;
        };
        let Some(selected) = self.file_matches.get(self.file_selected) else {
            return false;
        };
        selected != &query.query || self.file_matches.len() > 1
    }

    pub(crate) fn apply_selected_file_completion(&mut self) -> bool {
        let Some(selected) = self.file_matches.get(self.file_selected).cloned() else {
            return false;
        };
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents)
        else {
            return false;
        };

        let replacement = format!("@{selected} ");
        let start_byte = char_to_byte_index(&self.input, query.start);
        let end_byte = char_to_byte_index(&self.input, query.end);
        self.input.replace_range(start_byte..end_byte, &replacement);
        self.cursor = query.start + replacement.chars().count();
        self.refresh_slash_matches();
        self.clear_file_matches();
        true
    }

    pub(crate) fn complete_file_at_index(&mut self, index: usize) -> bool {
        if index >= self.file_matches.len() {
            return false;
        }
        self.file_selected = index;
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
        truncate_str(&text, 150)
    )
}

fn truncate_str(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_string()
    } else {
        let kept: String = s.chars().take(width.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

#[cfg(test)]
fn normalize_file_candidates(files: Vec<String>, workspace_root: &Path) -> Vec<String> {
    let mut paths = files
        .into_iter()
        .filter_map(|file| normalize_file_candidate(&file, workspace_root))
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
fn normalize_file_candidate(file: &str, workspace_root: &Path) -> Option<String> {
    let path = Path::new(file);
    let path = if path.is_absolute() {
        path.strip_prefix(workspace_root).unwrap_or(path)
    } else {
        path
    };
    let display = path.to_string_lossy().replace('\\', "/");
    let display = display.trim_start_matches("./").to_string();
    if display.is_empty() {
        None
    } else {
        Some(display)
    }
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

    let chars = input.chars().collect::<Vec<_>>();
    let cursor = cursor.min(chars.len());
    let token_start = chars[..cursor]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map(|index| index + 1)
        .unwrap_or(0);
    if token_start >= cursor || chars.get(token_start) != Some(&'@') {
        return None;
    }

    let query = chars[token_start + 1..cursor].iter().collect::<String>();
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
    scored.sort_by(|(left_score, left_path), (right_score, right_path)| {
        left_score
            .cmp(right_score)
            .then_with(|| left_path.len().cmp(&right_path.len()))
            .then_with(|| left_path.cmp(right_path))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, path)| path.clone())
        .collect()
}

fn file_match_score(path: &str, query: &str) -> Option<u8> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Some(9);
    }

    let path_lower = path.to_lowercase();
    let name_lower = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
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
    let mut haystack = haystack.chars();
    needle
        .chars()
        .all(|wanted| haystack.any(|candidate| candidate == wanted))
}

fn char_to_byte_index(input: &str, char_index: usize) -> usize {
    input
        .char_indices()
        .nth(char_index)
        .map(|(index, _)| index)
        .unwrap_or(input.len())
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
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(10)
        .clamp(1, 50);
    (kind, limit)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
fn strip_dynamic_context(text: &str) -> &str {
    if text.starts_with("Context:\n") {
        text.split_once("\n\n")
            .map(|(_, content)| content.trim())
            .unwrap_or(text.trim())
    } else {
        text.trim()
    }
}

#[cfg(test)]
fn legacy_turns_from_messages(
    session_id: &str,
    messages: &[ChatMessage],
) -> Vec<ConversationTurnRecord> {
    let mut turns = Vec::new();
    let mut current: Option<ConversationTurnRecord> = None;
    let mut pending_tools = std::collections::VecDeque::new();

    for message in messages {
        match message {
            ChatMessage::System(_) => continue,
            ChatMessage::User(_) | ChatMessage::UserParts(_) => {
                if let Some(mut turn) = current.take() {
                    complete_legacy_turn(&mut turn);
                    turns.push(turn);
                }
                let index = turns.len();
                let run_id = format!("legacy-{index:020}");
                let mut turn = ConversationTurnRecord::new(
                    session_id,
                    &run_id,
                    RunKind::Chat,
                    strip_dynamic_context(&message.text_for_storage()),
                );
                turn.started_at_ts = index as u64;
                if let Some(user) = turn.items.first_mut() {
                    user.started_at_ts = index as u64;
                    user.completed_at_ts = Some(index as u64);
                }
                current = Some(turn);
                pending_tools.clear();
            }
            ChatMessage::Assistant(_) | ChatMessage::AssistantParts(_) => {
                let (body, tools) = persisted_assistant_parts(&message.text_for_storage());
                pending_tools.extend(tools);
                if body.trim().is_empty() {
                    continue;
                }
                if let Some(turn) = current.as_mut() {
                    let sequence = turn.items.len() as u64;
                    turn.items.push(legacy_item(
                        &turn.run_id,
                        sequence,
                        ConversationStatus::Completed,
                        ConversationItemContent::AssistantMessage { text: body },
                    ));
                }
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => {
                push_legacy_tool(&mut current, &mut pending_tools, tool_call_id, content);
            }
            ChatMessage::ToolParts { tool_call_id, .. } => {
                push_legacy_tool(
                    &mut current,
                    &mut pending_tools,
                    tool_call_id,
                    &message.text_for_storage(),
                );
            }
        }
    }
    if let Some(mut turn) = current {
        complete_legacy_turn(&mut turn);
        turns.push(turn);
    }
    turns
}

#[cfg(test)]
fn persisted_assistant_parts(text: &str) -> (String, Vec<String>) {
    let mut visible = Vec::new();
    let mut tools = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(call) = trimmed
            .strip_prefix("[tool call: ")
            .and_then(|call| call.strip_suffix(']'))
        {
            if let Some((name, _)) = call.split_once('(') {
                if !name.trim().is_empty() {
                    tools.push(name.trim().to_string());
                }
            }
        } else {
            visible.push(line);
        }
    }
    (visible.join("\n").trim().to_string(), tools)
}

#[cfg(test)]
fn push_legacy_tool(
    current: &mut Option<ConversationTurnRecord>,
    pending_tools: &mut std::collections::VecDeque<String>,
    tool_call_id: &str,
    content: &str,
) {
    let Some(turn) = current.as_mut() else {
        return;
    };
    let tool_name = pending_tools
        .pop_front()
        .unwrap_or_else(|| "result".to_string());
    let parsed = serde_json::from_str::<serde_json::Value>(content).ok();
    let failed = parsed
        .as_ref()
        .and_then(|value| value["error"].as_bool())
        .unwrap_or(false);
    let error = parsed.as_ref().and_then(|value| value["message"].as_str());
    let status = if failed {
        ConversationStatus::Failed
    } else {
        ConversationStatus::Completed
    };
    let sequence = turn.items.len() as u64;
    turn.items.push(legacy_item(
        &turn.run_id,
        sequence,
        status,
        ConversationItemContent::ToolCall {
            tool_call_id: tool_call_id.to_string(),
            category: legacy_tool_category(&tool_name),
            summary: super::app::tool_result_summary(&tool_name, content, !failed, error),
            tool_name,
        },
    ));
}

#[cfg(test)]
fn complete_legacy_turn(turn: &mut ConversationTurnRecord) {
    turn.status = if turn
        .items
        .iter()
        .any(|item| item.status == ConversationStatus::Failed)
    {
        ConversationStatus::Failed
    } else {
        ConversationStatus::Completed
    };
    turn.completed_at_ts = Some(turn.started_at_ts);
}

#[cfg(test)]
fn legacy_item(
    run_id: &str,
    sequence: u64,
    status: ConversationStatus,
    content: ConversationItemContent,
) -> ConversationItemRecord {
    ConversationItemRecord {
        source: None,
        item_id: format!("{run_id}:{sequence}"),
        sequence,
        revision: 1,
        status,
        started_at_ts: sequence,
        completed_at_ts: Some(sequence),
        content,
    }
}

fn split_command_head(input: &str) -> (&str, &str) {
    let trimmed = input.trim();
    match trimmed.find(char::is_whitespace) {
        Some(index) => (&trimmed[..index], trimmed[index..].trim_start()),
        None => (trimmed, ""),
    }
}

fn take_word(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find(char::is_whitespace) {
        Some(index) => Some((&trimmed[..index], trimmed[index..].trim_start())),
        None => Some((trimmed, "")),
    }
}

fn parse_graph_slash_operation(input: &str) -> Result<GraphSlashOperation> {
    let Some((verb, rest)) = take_word(input) else {
        return Ok(GraphSlashOperation::Help);
    };
    match verb {
        "help" => {
            require_no_trailing_arguments(rest)?;
            Ok(GraphSlashOperation::Help)
        }
        "list" => {
            let limit = parse_optional_limit(
                rest,
                DEFAULT_GRAPH_LIST_LIMIT,
                MAX_GRAPH_LIST_LIMIT,
                "graph run list limit",
            )?;
            Ok(GraphSlashOperation::List { limit })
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
            Ok(GraphSlashOperation::Inspect {
                run_id: run_id.to_string(),
                event_limit,
            })
        }
        "goal" => {
            let (goal, inputs) = parse_goal_and_inputs(rest)?;
            Ok(GraphSlashOperation::Goal { goal, inputs })
        }
        "cancel" => {
            let run_id = parse_single_identifier(rest, "run ID")?;
            Ok(GraphSlashOperation::Cancel { run_id })
        }
        "suspend" => {
            let (run_id, reason) = required_word(rest, "run ID")?;
            validate_graph_identifier("run ID", run_id)?;
            let reason = if reason.trim().is_empty() {
                json!({})
            } else {
                parse_bounded_json("suspension reason", reason)?
            };
            Ok(GraphSlashOperation::Suspend {
                run_id: run_id.to_string(),
                reason,
            })
        }
        "resume" => {
            let run_id = parse_single_identifier(rest, "run ID")?;
            Ok(GraphSlashOperation::Resume { run_id })
        }
        "approve" => parse_approval_operation(rest),
        "effect" => parse_effect_operation(rest),
        _ => anyhow::bail!("Unknown /graph operation '{verb}'."),
    }
}

fn parse_template_slash_operation(input: &str) -> Result<TemplateSlashOperation> {
    let Some((verb, rest)) = take_word(input) else {
        return Ok(TemplateSlashOperation::Help);
    };
    match verb {
        "help" => {
            require_no_trailing_arguments(rest)?;
            Ok(TemplateSlashOperation::Help)
        }
        "list" => {
            let template_id = if rest.trim().is_empty() {
                None
            } else {
                Some(parse_single_identifier(rest, "template ID")?)
            };
            Ok(TemplateSlashOperation::List { template_id })
        }
        "run" => {
            let (template_id, rest) = required_word(rest, "template ID")?;
            validate_graph_identifier("template ID", template_id)?;
            let (selector_word, rest) = required_word(rest, "template selector")?;
            let (selector, rest) = match selector_word {
                "active" => (TemplateSelector::Active, rest),
                "version" => {
                    let (version, rest) = required_word(rest, "template version")?;
                    (
                        TemplateSelector::Version(parse_template_version(version)?),
                        rest,
                    )
                }
                compact if compact.starts_with('v') => (
                    TemplateSelector::Version(parse_template_version(&compact[1..])?),
                    rest,
                ),
                _ => anyhow::bail!("template selector must be 'active' or 'version <number>'"),
            };
            let inputs = parse_inputs_flag(rest)?;
            Ok(TemplateSlashOperation::Run {
                template_id: template_id.to_string(),
                selector,
                inputs,
            })
        }
        _ => anyhow::bail!("Unknown /template operation '{verb}'."),
    }
}

fn parse_goal_and_inputs(input: &str) -> Result<(String, Value)> {
    let input = input.trim();
    if input.is_empty() {
        anyhow::bail!("graph goal must not be empty");
    }
    let (goal, inputs) = match input.rsplit_once(" --inputs ") {
        Some((goal, raw_inputs)) => {
            let goal = goal.trim();
            if goal.is_empty() {
                anyhow::bail!("graph goal must not be empty");
            }
            (
                goal,
                parse_bounded_json_object("graph inputs", raw_inputs.trim())?,
            )
        }
        None => {
            if input.ends_with(" --inputs") {
                anyhow::bail!("--inputs requires a JSON object");
            }
            (input, json!({}))
        }
    };
    if goal.len() > MAX_GRAPH_GOAL_BYTES {
        anyhow::bail!(
            "graph goal is {} bytes; maximum is {}",
            goal.len(),
            MAX_GRAPH_GOAL_BYTES
        );
    }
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
    if raw.trim().is_empty() {
        anyhow::bail!("--inputs requires a JSON object");
    }
    parse_bounded_json_object("template inputs", raw)
}

fn parse_approval_operation(input: &str) -> Result<GraphSlashOperation> {
    let (run_id, rest) = required_word(input, "run ID")?;
    validate_graph_identifier("run ID", run_id)?;
    let (approved, raw_payload) = match take_word(rest) {
        None => (true, ""),
        Some(("approve", payload)) => (true, payload),
        Some(("reject", payload)) => (false, payload),
        Some(_) => (true, rest),
    };
    let payload = if raw_payload.trim().is_empty() {
        json!({})
    } else {
        parse_bounded_json("approval payload", raw_payload)?
    };
    Ok(GraphSlashOperation::Approve {
        run_id: run_id.to_string(),
        approved,
        payload,
    })
}

fn parse_effect_operation(input: &str) -> Result<GraphSlashOperation> {
    let (run_id, rest) = required_word(input, "run ID")?;
    validate_graph_identifier("run ID", run_id)?;
    let (outcome, rest) = required_word(rest, "effect resolution")?;
    let resolution = match outcome {
        "committed" => {
            let rest = rest.trim();
            if rest.is_empty() {
                anyhow::bail!("committed effect resolution requires output JSON");
            }
            let (raw_output, external_receipt_id) = match rest.rsplit_once(" --receipt ") {
                Some((output, receipt)) => {
                    let receipt = receipt.trim();
                    validate_graph_identifier("external receipt ID", receipt)?;
                    (output.trim(), Some(receipt.to_string()))
                }
                None => {
                    if rest.ends_with(" --receipt") {
                        anyhow::bail!("--receipt requires an ID");
                    }
                    (rest, None)
                }
            };
            EffectResolution::Committed {
                output: parse_bounded_json("effect output", raw_output)?,
                external_receipt_id,
            }
        }
        "not-committed" => {
            let retry = match rest.trim() {
                "" | "fail" => false,
                "retry" => true,
                other => {
                    anyhow::bail!("unknown not-committed action '{other}'; expected retry or fail")
                }
            };
            EffectResolution::NotCommitted { retry }
        }
        _ => anyhow::bail!(
            "effect resolution must be 'committed <output-json>' or 'not-committed [retry|fail]'"
        ),
    };
    Ok(GraphSlashOperation::ResolveEffect {
        run_id: run_id.to_string(),
        resolution,
    })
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
    if !(1..=maximum).contains(&value) {
        anyhow::bail!("{label} must be between 1 and {maximum}");
    }
    Ok(value)
}

fn parse_template_version(raw: &str) -> Result<u64> {
    let version = raw
        .parse::<u64>()
        .context("template version must be a positive integer")?;
    if version == 0 {
        anyhow::bail!("template version must be at least 1");
    }
    Ok(version)
}

fn parse_single_identifier(input: &str, label: &str) -> Result<String> {
    let (identifier, trailing) = required_word(input, label)?;
    require_no_trailing_arguments(trailing)?;
    validate_graph_identifier(label, identifier)?;
    Ok(identifier.to_string())
}

fn validate_graph_identifier(label: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        anyhow::bail!("{label} must not be empty");
    }
    if value.len() > MAX_GRAPH_IDENTIFIER_BYTES {
        anyhow::bail!(
            "{label} is {} bytes; maximum is {}",
            value.len(),
            MAX_GRAPH_IDENTIFIER_BYTES
        );
    }
    if value.chars().any(char::is_control) {
        anyhow::bail!("{label} must not contain control characters");
    }
    Ok(())
}

fn required_word<'a>(input: &'a str, label: &str) -> Result<(&'a str, &'a str)> {
    take_word(input).ok_or_else(|| anyhow::anyhow!("{label} is required"))
}

fn require_no_trailing_arguments(input: &str) -> Result<()> {
    if !input.trim().is_empty() {
        anyhow::bail!("unexpected trailing arguments: {}", input.trim());
    }
    Ok(())
}

fn parse_bounded_json(label: &str, input: &str) -> Result<Value> {
    if input.len() > MAX_GRAPH_JSON_BYTES {
        anyhow::bail!(
            "{label} is {} bytes; maximum is {}",
            input.len(),
            MAX_GRAPH_JSON_BYTES
        );
    }
    serde_json::from_str(input).with_context(|| format!("{label} must be valid JSON"))
}

fn parse_bounded_json_object(label: &str, input: &str) -> Result<Value> {
    let value = parse_bounded_json(label, input)?;
    if !value.is_object() {
        anyhow::bail!("{label} must be a JSON object");
    }
    Ok(value)
}

#[cfg(test)]
fn conversation_status_for_graph(status: GraphRunStatus) -> ConversationStatus {
    match status {
        GraphRunStatus::Failed => ConversationStatus::Failed,
        GraphRunStatus::Cancelled => ConversationStatus::Cancelled,
        _ => ConversationStatus::Completed,
    }
}

#[cfg(test)]
fn legacy_tool_category(tool_name: &str) -> ToolCategory {
    match tool_name {
        "read" | "glob" | "grep" | "list" => ToolCategory::Explore,
        "write" | "edit" | "apply_patch" => ToolCategory::Change,
        "web_search" | "web_fetch" => ToolCategory::Web,
        "shell" | "exec" | "command" => ToolCategory::Command,
        "delegate" | "subagent" => ToolCategory::Delegate,
        _ => ToolCategory::Other,
    }
}

fn format_ts(ts: u64) -> String {
    let secs = ts as i64 / 1000;
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => format!("{}ms", ts),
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
                ConversationItemContent::ToolCall {
                    tool_name, summary, ..
                } => (tool_name.as_str(), summary.clone()),
                ConversationItemContent::Command {
                    command,
                    output,
                    exit_code,
                } => (
                    "Command",
                    format!(
                        "`{command}`\n\nExit code: `{}`\n\n```text\n{output}\n```",
                        exit_code
                            .map(|code| code.to_string())
                            .unwrap_or_else(|| "unknown".to_string())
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
            out.push_str(&format!("## {label}\n\n"));
            out.push_str(body.trim_end());
            out.push_str("\n\n");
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
    turn.items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            ConversationItemContent::AssistantMessage { text } if !text.trim().is_empty() => {
                Some(text.as_str())
            }
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::types::ChatContentPart;
    use crate::memory::paths::RuntimePaths;
    use crate::runtime::chat_runtime::Runtime;
    use crate::runtime::graph::model::EffectClass;
    use crate::runtime::graph::model::{
        GraphDefinition, GraphLimits, GraphNode, NodeKind, Predicate, RetryPolicy, ValueBinding,
        GRAPH_SCHEMA_VERSION,
    };
    use crate::runtime::run::RunContext;
    use mmdb::native_memory::{ClaimId, EvidenceId, RecordRef, Scope, TemporalFacts};

    #[test]
    fn cancelled_graph_projects_as_cancelled_conversation() {
        assert_eq!(
            conversation_status_for_graph(GraphRunStatus::Cancelled),
            ConversationStatus::Cancelled
        );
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
    fn graph_goal_parser_preserves_goal_and_json_string_whitespace() {
        let (_, tail) =
            split_command_head(r#"/graph goal compare  both --inputs {"query":"a  b"}"#);
        let operation = parse_graph_slash_operation(tail).unwrap();
        assert_eq!(
            operation,
            GraphSlashOperation::Goal {
                goal: "compare  both".to_string(),
                inputs: json!({"query": "a  b"}),
            }
        );
    }

    #[test]
    fn graph_parser_covers_approval_and_effect_resolutions() {
        assert_eq!(
            parse_graph_slash_operation(r#"approve run-1 reject {"reason":"unsafe"}"#).unwrap(),
            GraphSlashOperation::Approve {
                run_id: "run-1".to_string(),
                approved: false,
                payload: json!({"reason": "unsafe"}),
            }
        );
        assert_eq!(
            parse_graph_slash_operation(r#"effect run-1 committed {"id":7} --receipt external-42"#)
                .unwrap(),
            GraphSlashOperation::ResolveEffect {
                run_id: "run-1".to_string(),
                resolution: EffectResolution::Committed {
                    output: json!({"id": 7}),
                    external_receipt_id: Some("external-42".to_string()),
                },
            }
        );
        assert_eq!(
            parse_graph_slash_operation("effect run-1 not-committed retry").unwrap(),
            GraphSlashOperation::ResolveEffect {
                run_id: "run-1".to_string(),
                resolution: EffectResolution::NotCommitted { retry: true },
            }
        );
    }

    #[test]
    fn graph_parser_rejects_unbounded_or_non_object_inputs() {
        assert!(parse_graph_slash_operation("list 51").is_err());
        assert!(parse_graph_slash_operation("inspect run-1 0").is_err());
        assert!(parse_graph_slash_operation("goal do it --inputs [1,2]").is_err());
        assert!(parse_graph_slash_operation("effect run-1 not-committed maybe").is_err());
    }

    #[test]
    fn template_parser_requires_an_explicit_published_selector() {
        assert_eq!(
            parse_template_slash_operation(r#"run report active --inputs {"region":"cn"}"#)
                .unwrap(),
            TemplateSlashOperation::Run {
                template_id: "report".to_string(),
                selector: TemplateSelector::Active,
                inputs: json!({"region": "cn"}),
            }
        );
        assert_eq!(
            parse_template_slash_operation("run report version 3").unwrap(),
            TemplateSlashOperation::Run {
                template_id: "report".to_string(),
                selector: TemplateSelector::Version(3),
                inputs: json!({}),
            }
        );
        assert!(parse_template_slash_operation("run report").is_err());
        assert!(parse_template_slash_operation("run report draft").is_err());
        assert!(parse_template_slash_operation("run report version 0").is_err());
    }

    #[test]
    fn extracts_path_like_file_references() {
        let refs = extract_file_references(
            "explain @Cargo.toml, @src/main.rs:42 and @person plus @src/main.rs",
        );
        assert_eq!(refs, vec!["Cargo.toml", "src/main.rs"]);
    }

    #[test]
    fn caps_file_references() {
        let input = (0..10)
            .map(|idx| format!("@src/{idx}.rs"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(extract_file_references(&input).len(), MAX_FILE_REFERENCES);
    }

    #[test]
    fn truncates_file_context_on_utf8_boundary() {
        let (content, capped) = truncate_utf8_bytes("你好world", 5);
        assert_eq!(content, "你");
        assert!(capped);
    }

    #[test]
    fn export_conversation_writes_markdown_roles() {
        let mut turn = ConversationTurnRecord::new("session-1", "run-1", RunKind::Chat, "hello");
        turn.status = ConversationStatus::Completed;
        turn.items.push(legacy_item(
            "run-1",
            1,
            ConversationStatus::Completed,
            ConversationItemContent::AssistantMessage {
                text: "hi back".to_string(),
            },
        ));
        let markdown = export_conversation_markdown("session-1", &[turn]);

        assert!(markdown.contains("Session: `session-1`"));
        assert!(markdown.contains("## User"));
        assert!(markdown.contains("hello"));
        assert!(markdown.contains("## Assistant"));
        assert!(markdown.contains("hi back"));
    }

    #[test]
    fn persisted_messages_restore_as_typed_legacy_turn() {
        let turns = legacy_turns_from_messages(
            "session-1",
            &[
                ChatMessage::System("hidden prompt".to_string()),
                ChatMessage::User(
                    "Context:\n- Workspace: /tmp\n\nShow the current path".to_string(),
                ),
                ChatMessage::Assistant(
                    r#"
[tool call: shell({"command":"pwd"})]"#
                        .to_string(),
                ),
                ChatMessage::Tool {
                    tool_call_id: "call-1".to_string(),
                    content: r#"{"exit_code":0,"stdout":"/tmp\n","stderr":""}"#.to_string(),
                },
                ChatMessage::Assistant("/tmp".to_string()),
            ],
        );

        assert_eq!(turns.len(), 1);
        assert_eq!(turn_user_text(&turns[0]), Some("Show the current path"));
        assert!(matches!(
            &turns[0].items[1].content,
            ConversationItemContent::ToolCall {
                tool_name,
                tool_call_id,
                summary,
                ..
            } if tool_name == "shell"
                && tool_call_id == "call-1"
                && summary == "completed: exit 0 | /tmp"
        ));
        assert_eq!(turn_assistant_text(&turns[0]), Some("/tmp"));
    }

    #[test]
    fn legacy_projection_uses_stable_turn_and_item_ids() {
        let messages = [
            ChatMessage::User("first".to_string()),
            ChatMessage::Assistant("answer".to_string()),
            ChatMessage::User("second".to_string()),
        ];
        let first = legacy_turns_from_messages("session", &messages);
        let second = legacy_turns_from_messages("session", &messages);
        assert_eq!(first, second);
        assert_eq!(first[0].run_id, "legacy-00000000000000000000");
        assert_eq!(first[1].run_id, "legacy-00000000000000000001");
    }

    #[test]
    fn detects_file_reference_query_at_cursor() {
        let input = "explain @src/mai now";
        let cursor = "explain @src/mai".chars().count();
        let query = detect_file_reference_query(input, cursor, &[]).unwrap();

        assert_eq!(query.query, "src/mai");
        let start = char_to_byte_index(input, query.start);
        let end = char_to_byte_index(input, query.end);
        assert_eq!(&input[start..end], "@src/mai");
    }

    #[test]
    fn file_reference_query_skips_exact_first_agent_mention() {
        let agents = vec!["main".to_string()];
        assert!(detect_file_reference_query("@main summarize", 5, &agents).is_none());
        assert!(detect_file_reference_query("read @main.rs", 13, &agents).is_some());
    }

    #[test]
    fn fuzzy_file_matches_prioritize_filename_prefixes() {
        let candidates = vec![
            "src/transport/tui/app.rs".to_string(),
            "Cargo.toml".to_string(),
            "src/main.rs".to_string(),
        ];

        let matches = fuzzy_file_matches(&candidates, "cargo", 10);
        assert_eq!(matches.first().map(String::as_str), Some("Cargo.toml"));

        let matches = fuzzy_file_matches(&candidates, "tuiapp", 10);
        assert_eq!(
            matches.first().map(String::as_str),
            Some("src/transport/tui/app.rs")
        );
    }

    #[test]
    fn normalizes_file_candidates_to_workspace_relative_paths() {
        let files = vec![
            "/workspace/src/main.rs".to_string(),
            "/workspace/Cargo.toml".to_string(),
            "/workspace/src/main.rs".to_string(),
        ];
        let normalized = normalize_file_candidates(files, Path::new("/workspace"));
        assert_eq!(normalized, vec!["Cargo.toml", "src/main.rs"]);
    }

    #[tokio::test]
    async fn workspace_file_candidates_skip_bulky_build_dirs() {
        let (tmp, runtime, app, _server) = command_test_app().await;
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]").unwrap();
        std::fs::create_dir_all(tmp.path().join("target/debug")).unwrap();
        std::fs::write(tmp.path().join("target/debug/noise"), "compiled").unwrap();
        let files = app.daemon.workspace_files().await.unwrap();
        assert!(files.contains(&"Cargo.toml".to_string()));
        assert!(!files.iter().any(|path| path.starts_with("target/")));
        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn file_reference_prefix_reads_workspace_file() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(tmp.path().join("note.txt"), "hello from file").unwrap();
        std::fs::write(
            &paths.config,
            serde_json::to_string_pretty(&serde_json::json!({
                "workspaceRoot": tmp.path().to_string_lossy(),
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1"
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "stub-model" },
                        "memory_dream": { "provider": "openrouter", "model": "stub-model" },
                        "memory_lawyer": { "provider": "openrouter", "model": "stub-model" },
                        "general": { "provider": "openrouter", "model": "stub-model" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        ensure_test_profiles(&paths);
        let runtime = std::sync::Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let server = crate::daemon::testing::TestServer::start(runtime.clone()).await;
        let prefix =
            build_file_reference_prefix(&server.client, "default", "summarize @note.txt").await;
        assert!(prefix.contains(r#"<file path="note.txt">"#));
        assert!(prefix.contains("hello from file"));
        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn model_command_opens_picker_and_switches_configured_model() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let model = |name: &str| {
            serde_json::json!({
                "name": name,
                "limit": { "context": 4096, "output": 512 },
                "capabilities": {
                    "tools": true,
                    "reasoning": false,
                    "attachment": false,
                    "modalities": { "input": ["text"], "output": ["text"] }
                }
            })
        };
        std::fs::write(
            &paths.config,
            serde_json::to_string_pretty(&serde_json::json!({
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1",
                            "models": {
                                "vendor/model-one": model("Model One"),
                                "vendor/model-two": model("Model Two")
                            }
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "vendor/model-one" },
                        "memory_dream": { "provider": "openrouter", "model": "vendor/model-one" },
                        "memory_lawyer": { "provider": "openrouter", "model": "vendor/model-one" },
                        "general": { "provider": "openrouter", "model": "vendor/model-one" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        ensure_test_profiles(&paths);
        let runtime = std::sync::Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let (mut app, _server) = connected_test_app(runtime.clone(), paths).await;
        app.handle_command("/model").await.unwrap();

        assert_eq!(app.input, "/model ");
        assert!(app.model_popup_visible());
        assert_eq!(app.slash_matches.len(), 2);
        assert_eq!(app.slash_matches[0].source, "Current");

        app.input = "/model two".to_string();
        app.cursor = app.input.chars().count();
        app.refresh_slash_matches();
        assert_eq!(app.slash_matches.len(), 1);
        assert!(app.slash_matches[0].name.ends_with("vendor/model-two"));

        assert!(app.apply_selected_slash_completion());
        let selected = app.input.clone();
        assert_eq!(selected, "/model openrouter/vendor/model-two");

        app.handle_command(&selected).await.unwrap();
        assert_eq!(
            app.active_chat_model().as_deref(),
            Some("openrouter/vendor/model-two")
        );

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[cfg(all(feature = "feature-shell", feature = "feature-workflow"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn direct_commands_are_durable_and_undo_redo_keeps_model_history() {
        let (_tmp, runtime, mut app, _server) = command_test_app().await;
        app.conversation.clear();
        let run = crate::runtime::run::RunContext::chat(
            "default",
            runtime.default_session().feature_snapshot(),
        );
        let record =
            ConversationTurnRecord::new("default", &run.run_id, RunKind::Chat, "model turn");
        let context = runtime
            .context
            .begin_turn(
                run,
                vec![crate::llm::types::ChatContentPart::text("model turn")],
                record,
                None,
            )
            .await
            .unwrap();
        context
            .emit(crate::agent::types::AgentEvent::TextDelta {
                delta: "model answer".into(),
            })
            .await
            .unwrap();
        context
            .finish_model(&rig_core::message::Message::assistant("model answer"))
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
        runtime
            .store
            .upsert_conversation_turn(&record)
            .await
            .unwrap();
        runtime
            .default_session()
            .restore_messages(&[])
            .await
            .unwrap();
        let model_history = message_snapshot(&runtime.default_session().agent.messages().await);
        assert!(model_history.iter().any(|(_, text)| text == "model turn"));
        assert!(model_history.iter().any(|(_, text)| text == "model answer"));

        app.start_shell_command("!printf typed-shell".to_string())
            .await
            .unwrap();
        finish_pending_turn(&mut app).await;
        assert!(app.conversation.iter().any(|turn| {
            turn.items.iter().any(|item| {
                matches!(
                    &item.content,
                    ConversationItemContent::Command {
                        output,
                        exit_code: Some(0),
                        ..
                    } if output.contains("typed-shell")
                )
            })
        }));

        app.start_workflow_run("typed".to_string()).await.unwrap();
        finish_pending_turn(&mut app).await;
        assert!(app.conversation.iter().any(|turn| {
            turn.run_kind == RunKind::Workflow
                && turn.items.iter().any(|item| {
                    matches!(
                        &item.content,
                        ConversationItemContent::Workflow { name, output }
                            if name == "typed" && output["answer"] == 42
                    )
                })
        }));

        app.start_shell_command("!false".to_string()).await.unwrap();
        finish_pending_turn(&mut app).await;
        let failed_run_id = app
            .conversation
            .iter()
            .rev()
            .find(|turn| turn_user_text(turn) == Some("!false"))
            .map(|turn| turn.run_id.clone())
            .unwrap();
        assert_eq!(
            app.conversation
                .iter()
                .find(|turn| turn.run_id == failed_run_id)
                .unwrap()
                .status,
            ConversationStatus::Failed
        );

        app.handle_undo_command().await;
        assert_eq!(
            message_snapshot(&runtime.default_session().agent.messages().await),
            model_history
        );
        assert_eq!(
            runtime
                .store
                .get_conversation_turn("default", &failed_run_id)
                .await
                .unwrap()
                .unwrap()
                .disposition,
            ConversationDisposition::Undone
        );

        app.handle_redo_command().await.unwrap();
        finish_pending_turn(&mut app).await;
        assert!(app.conversation.iter().any(|turn| {
            turn.run_id != failed_run_id
                && turn.disposition == ConversationDisposition::Visible
                && turn_user_text(turn) == Some("!false")
        }));

        app.handle_command("/clear").await.unwrap();
        assert!(runtime
            .store
            .load_chat_messages("default")
            .await
            .unwrap()
            .is_empty());
        let restored = runtime
            .store
            .load_conversation_turns("default")
            .await
            .unwrap();
        assert!(restored.iter().all(|turn| turn_user_text(turn).is_none()));

        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compact_queues_a_checkpoint_without_removing_original_history() {
        use crate::agent::types::AgentEvent;
        let (_tmp, runtime, mut app, _server) = command_test_app().await;
        let run = crate::runtime::run::RunContext::external(
            "default",
            "visible-run",
            runtime.default_session().feature_snapshot(),
        );
        let record =
            ConversationTurnRecord::new("default", "visible-run", RunKind::Chat, "keep me");
        let context = runtime
            .context
            .begin_turn(run, vec![ChatContentPart::text("keep me")], record, None)
            .await
            .unwrap();
        context
            .emit(AgentEvent::TextDelta {
                delta: "retained answer".into(),
            })
            .await
            .unwrap();
        context
            .finish_model(&rig_core::completion::Message::assistant("retained answer"))
            .await
            .unwrap();
        context
            .emit(AgentEvent::Done {
                stop_reason: crate::llm::types::StopReason::Stop,
                usage: Some(crate::agent::types::TokenUsage::default()),
            })
            .await
            .unwrap();
        let (record, _) = context.projected_turn().await;
        runtime
            .store
            .upsert_conversation_turn(&record)
            .await
            .unwrap();
        app.conversation = runtime
            .store
            .load_conversation_turns("default")
            .await
            .unwrap();
        let original = app.conversation[0].clone();
        let before = runtime.context.history("default", 0, 100).await.unwrap();
        app.handle_compact_command().await;
        assert_eq!(app.conversation[0], original);
        assert!(app.conversation.iter().any(|turn| turn.items.iter().any(|item|
            matches!(&item.content, ConversationItemContent::Notice { text, .. } if text.contains("checkpoint will be saved")))));
        let after = runtime.context.history("default", 0, 100).await.unwrap();
        assert_eq!(&after.entries[..before.entries.len()], before.entries);
        let loaded = runtime
            .store
            .load_conversation_turns("default")
            .await
            .unwrap();
        assert_eq!(loaded[0].run_id, "visible-run");
        assert!(serde_json::to_string(&loaded)
            .unwrap()
            .contains("retained answer"));
        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn original_history_commands_render_populated_pages_without_copying_history() {
        let (_tmp, runtime, mut app, _server) = command_test_app().await;
        let run = RunContext::chat("default", runtime.default_session().feature_snapshot());
        let original = runtime.context.append(&run, "tui-original".into(), mmdb::context::HistoryKind::Notice,
            serde_json::json!({"a_text":"可展开的原文 Original source","detail":"page two".repeat(1300)})).await.unwrap();
        let sequence = original.history_sequence.unwrap();
        let initial_count = runtime
            .context
            .history("default", 0, 100)
            .await
            .unwrap()
            .entries
            .len();
        app.handle_command("/history").await.unwrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let rendered = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if std::env::var_os("MIUMIU_TUI_DUMP").is_some() {
            eprintln!("HISTORY VIEW\n{rendered}");
        }
        assert!(rendered.contains("Read: /source"), "{rendered}");
        assert!(rendered.contains("Notice"));
        app.handle_command(&format!("/source {sequence}"))
            .await
            .unwrap();
        assert!(serde_json::to_string(&app.conversation)
            .unwrap()
            .contains("Original source"));
        app.handle_command(&format!("/source {sequence} 8192"))
            .await
            .unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let rendered = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("page two"));
        assert!(rendered.contains("Next offset"));
        if std::env::var_os("MIUMIU_TUI_DUMP").is_some() {
            eprintln!("SOURCE VIEW\n{rendered}");
        }
        assert_eq!(
            runtime
                .context
                .history("default", 0, 100)
                .await
                .unwrap()
                .entries
                .len(),
            initial_count
        );
        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[cfg(feature = "feature-workflow")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_inspect_command_projects_durable_state_as_typed_notice() {
        let (_tmp, runtime, mut app, _server) = command_test_app().await;
        app.conversation.clear();
        let run = runtime
            .graph_engine()
            .unwrap()
            .create_run(crate::runtime::graph::GraphRunRequest::new(
                "tui-test",
                test_guard_graph("tui-inspect"),
                json!({}),
            ))
            .await
            .unwrap();
        app.handle_command(&format!("/graph inspect {} 5", run.run_id))
            .await
            .unwrap();
        finish_pending_turn(&mut app).await;
        let notice = app
            .conversation
            .iter()
            .flat_map(|turn| &turn.items)
            .find_map(|item| match &item.content {
                ConversationItemContent::Notice { text, .. }
                    if text.contains("Graph run snapshot") =>
                {
                    Some(text)
                }
                _ => None,
            })
            .expect("graph snapshot notice");
        assert!(notice.contains(r#""status": "planned""#));
        assert!(notice.contains(r#""activePlanRevision": 1"#));
        assert!(notice.contains("ready-node"));
        assert!(notice.contains("events"));
        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    #[cfg(feature = "feature-workflow")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn graph_operation_projects_completion_as_typed_workflow() {
        let (_tmp, runtime, mut app, _server) = command_test_app().await;
        app.conversation.clear();
        let run = runtime
            .graph_engine()
            .unwrap()
            .create_run(crate::runtime::graph::GraphRunRequest::new(
                "tui-test",
                test_guard_graph("tui-complete"),
                json!({}),
            ))
            .await
            .unwrap();
        runtime
            .suspend_graph_operator_run(run.run_id.clone(), json!({"reason":"test"}))
            .await
            .unwrap();
        app.handle_command(&format!("/graph resume {}", run.run_id))
            .await
            .unwrap();
        assert!(app.pending);
        finish_pending_turn(&mut app).await;
        assert!(!app.pending);
        let output = app
            .conversation
            .iter()
            .flat_map(|turn| &turn.items)
            .find_map(|item| match &item.content {
                ConversationItemContent::Workflow { name, output } if name == "Graph workflow" => {
                    Some(output)
                }
                _ => None,
            })
            .expect("typed graph workflow output");
        assert_eq!(output["run"]["value"]["status"], "completed");
        assert_eq!(output["run"]["value"]["activePlanRevision"], 1);
        assert_eq!(output["run"]["value"]["readyNodeIds"], json!([]));
        assert_eq!(output["run"]["value"]["runningNodeId"], Value::Null);
        assert_eq!(output["nodeExecutions"][0]["value"]["nodeId"], "ready-node");
        assert_eq!(output["nodeExecutions"][0]["value"]["status"], "succeeded");
        assert!(output["events"]
            .as_array()
            .is_some_and(|events| !events.is_empty()));
        let restored = runtime
            .store
            .load_conversation_turns("default")
            .await
            .unwrap();
        assert!(restored.iter().flat_map(|turn| &turn.items).any(|item| matches!(&item.content, ConversationItemContent::Workflow { name, .. } if name == "Graph workflow")));
        runtime
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .unwrap();
    }

    fn ensure_test_profiles(paths: &RuntimePaths) {
        let mut config: Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.config).unwrap()).unwrap();
        config["agents"] =
            serde_json::to_value(crate::runtime::config::AgentProfilesConfig::default()).unwrap();
        std::fs::write(&paths.config, config.to_string()).unwrap();
    }

    async fn connected_test_app(
        runtime: std::sync::Arc<Runtime>,
        paths: RuntimePaths,
    ) -> (ChatTuiApp, crate::daemon::testing::TestServer) {
        let server = crate::daemon::testing::TestServer::start(runtime).await;
        let bootstrap = server.client.bootstrap().await.unwrap();
        let app = ChatTuiApp::new(server.client.clone(), bootstrap, paths);
        (app, server)
    }

    async fn command_test_app() -> (
        tempfile::TempDir,
        std::sync::Arc<Runtime>,
        ChatTuiApp,
        crate::daemon::testing::TestServer,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        std::fs::write(
            std::path::Path::new(&paths.workflows_dir).join("typed.rhai"),
            "#{ answer: 42 }",
        )
        .unwrap();
        std::fs::write(
            &paths.config,
            serde_json::to_string_pretty(&serde_json::json!({
                "workspaceRoot": tmp.path().to_string_lossy(),
                "llm": {
                    "providers": {
                        "openrouter": {
                            "apiKey": "stub",
                            "baseUrl": "http://127.0.0.1:1",
                            "models": {
                                "vendor/model": {
                                    "name": "Model",
                                    "limit": { "context": 4096, "output": 512 },
                                    "capabilities": {
                                        "tools": true,
                                        "reasoning": true,
                                        "attachment": false,
                                        "modalities": { "input": ["text"], "output": ["text"] }
                                    }
                                }
                            }
                        }
                    },
                    "routing": {
                        "chat": { "provider": "openrouter", "model": "vendor/model" },
                        "memory_dream": { "provider": "openrouter", "model": "vendor/model" },
                        "memory_lawyer": { "provider": "openrouter", "model": "vendor/model" },
                        "general": { "provider": "openrouter", "model": "vendor/model" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        ensure_test_profiles(&paths);
        let runtime = std::sync::Arc::new(
            Runtime::start::<crate::composition::DefaultBundle>(&paths)
                .await
                .unwrap(),
        );
        let (app, server) = connected_test_app(runtime.clone(), paths).await;
        (tmp, runtime, app, server)
    }

    fn test_guard_graph(graph_id: &str) -> GraphDefinition {
        GraphDefinition {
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
                postcondition: None,
            }],
            edges: Vec::new(),
            limits: GraphLimits::default(),
        }
    }

    async fn finish_pending_turn(app: &mut ChatTuiApp) {
        loop {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(5), app.events_rx.recv())
                    .await
                    .expect("turn timed out")
                    .expect("event channel closed");
            let finished = matches!(
                &event,
                AppEvent::TurnFinished { .. } | AppEvent::DaemonResult { .. }
            );
            app.handle_app_event(event).await.unwrap();
            if finished {
                break;
            }
        }
    }

    fn message_snapshot(messages: &[ChatMessage]) -> Vec<(String, String)> {
        messages
            .iter()
            .map(|message| (message.role().to_string(), message.text_for_storage()))
            .collect()
    }
}
