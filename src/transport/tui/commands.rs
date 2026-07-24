use std::path::Path;

use anyhow::Result;

use crate::llm::types::ChatMessage;
use crate::memory::retriever::retrieve_memories;
use crate::runtime::chat_runtime::ChatRuntime;
use crate::runtime::memory_context;
use crate::runtime::memory_writeback;
use crate::runtime::task_broker::{TaskKind, TaskStatus};
use crate::tools::types::{AgentKind, ToolInvocationContext};

use super::slash::{SlashCommand, SlashEntry, SlashEntryKind};
use super::state::{
    AppEvent, ChatTuiApp, EntryRole, FocusPane, ProviderSummary, SessionPickerEntry,
    TranscriptEntry,
};

const MAX_FILE_REFERENCES: usize = 6;
const MAX_FILE_CONTEXT_BYTES: usize = 128 * 1024;
const MAX_FILE_COMPLETIONS: usize = 50;
const MAX_FILE_CANDIDATES: usize = 5_000;
const MAX_FILE_CANDIDATE_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileReferenceQuery {
    query: String,
    start: usize,
    end: usize,
}

impl ChatTuiApp {
    pub(super) async fn handle_command(&mut self, input: &str) -> Result<()> {
        let mut parts = input.split_whitespace();
        let token = parts.next().unwrap_or_default();
        let command = token.trim_start_matches('/');
        let tail = parts.collect::<Vec<_>>().join(" ");

        let Some(entry) = self.slash_registry.find_exact(command).cloned() else {
            self.push_system_message(&format!("Unknown command: /{command}. Try /help"));
            return Ok(());
        };

        match entry.kind {
            SlashEntryKind::Command(SlashCommand::Help) => {
                let help = self.help_text();
                self.push_system_message(&help);
            }
            SlashEntryKind::Command(SlashCommand::Model) => self.handle_model_command(tail.trim()),
            SlashEntryKind::Command(SlashCommand::Abort) => self.handle_abort_command(),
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
                self.transcript.clear();
                self.activity.clear();
                self.redo_inputs.clear();
                self.active_session.agent.reset_history().await;
                self.push_system_message("Transcript cleared and agent history reset.");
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
                    .active_session
                    .agent
                    .tool_definitions()
                    .iter()
                    .map(|tool| format!("- {}: {}", tool.name, tool.description))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&body);
            }
            SlashEntryKind::Command(SlashCommand::Tool) => {
                let name = tail.trim();
                match self
                    .active_session
                    .agent
                    .tool_definitions()
                    .iter()
                    .find(|tool| tool.name == name)
                {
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
                let scripts = self.runtime.workflow_runner.rhai_scripts();
                if scripts.is_empty() {
                    self.push_system_message("No Rhai workflow scripts found. Place .rhai files in your workflows directory.");
                } else {
                    let body = scripts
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
            "Commands:\n{}\n\nKeyboard: Ctrl+P commands, Ctrl+B details, Esc abort, Ctrl+C quit.\nEditing: Shift+Enter newline, Up/Down history, Ctrl+A/E move, Ctrl+W/U/K delete.\nInline: @agent routes, @path attaches file context, !cmd runs shell when House grants shell.\n\n{skill_hint}",
            commands.join("\n")
        )
    }

    pub(super) fn handle_abort_command(&mut self) {
        if !self.pending && self.runtime.metrics.active_turns() == 0 {
            self.push_system_message("No turn is currently running.");
            return;
        }

        self.active_session.agent.abort();
        self.runtime.sub_agents.abort_all();
        self.pending = false;
        self.finish_streaming_assistant();
        self.push_system_message("Abort requested for the current turn and any child agents.");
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
        let model = self
            .active_chat_model()
            .unwrap_or_else(|| "not configured".to_string());
        let provider_count = self.providers.len();
        let enabled_provider_count = self
            .providers
            .iter()
            .filter(|provider| provider.enabled)
            .count();
        let mcp_statuses = self.runtime.mcp_manager.get_statuses().await;
        let connected_mcp = mcp_statuses
            .iter()
            .filter(|status| status.connected)
            .count();
        let mcp_tools: usize = mcp_statuses.iter().map(|status| status.tool_count).sum();
        let metrics = self.runtime.metrics.snapshot();
        let named_sessions = self.runtime.session_count().await;
        let workflow_count = self.runtime.workflow_runner.definitions().len();
        let rhai_count = self.runtime.workflow_runner.rhai_scripts().len();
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

        let body = format!(
            "Session: {}\nModel: {model}\nAgent: {}\nSkill: {}\nProviders: {enabled_provider_count}/{provider_count} enabled\nMCP: {connected_mcp}/{} connected, {mcp_tools} tool(s)\nWorkflows: {workflow_count} definition(s), {rhai_count} Rhai script(s)\nTasks: {running_tasks} running, {} visible\nSub-agents: {running_sub_agents} running, {} visible\nSessions: {} named, {} total\nMetrics: {} turn(s), {} active, {} tool call(s), {} memory write(s), {}s uptime",
            self.active_session.session_id(),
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
            self.push_system_message("Usage: /memory <query>");
            return;
        }

        match retrieve_memories(&self.runtime.store, query, Some(8), None).await {
            Ok(memories) if memories.is_empty() => {
                self.push_system_message("No matching memories found.");
            }
            Ok(memories) => {
                let body = memories
                    .iter()
                    .map(|memory| {
                        let text = memory
                            .summary
                            .as_deref()
                            .filter(|summary| !summary.trim().is_empty())
                            .unwrap_or(&memory.content)
                            .replace('\n', " ");
                        format!(
                            "- {} [{}] {}",
                            short_id(&memory.memory_id),
                            memory.tier,
                            truncate_str(&text, 150)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system_message(&format!("Memory results for '{query}':\n{body}"));
            }
            Err(error) => {
                self.push_system_message(&format!("Memory search failed: {error}"));
            }
        }
    }

    async fn handle_logs_command(&mut self, tail: &str) {
        let (kind, limit) = parse_log_args(tail);
        match kind {
            "turns" => match self.runtime.store.list_recent_turns(limit).await {
                Ok(turns) if turns.is_empty() => {
                    self.push_system_message("No chat turns recorded yet.");
                }
                Ok(turns) => {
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
                Err(error) => self.push_system_message(&format!("Log query failed: {error}")),
            },
            "tools" => match self.runtime.store.list_recent_tool_calls(limit).await {
                Ok(calls) if calls.is_empty() => {
                    self.push_system_message("No tool calls recorded yet.");
                }
                Ok(calls) => {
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
                Err(error) => self.push_system_message(&format!("Log query failed: {error}")),
            },
            _ => self.push_system_message("Usage: /logs [turns|tools] [limit]"),
        }
    }

    async fn handle_reload_command(&mut self) {
        match self.runtime.reload_config().await {
            Ok(summary) => {
                self.refresh_provider_snapshot();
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

    async fn handle_sessions_command(&mut self) {
        if self.pending {
            self.push_system_message("Wait for the current turn before switching conversations.");
            return;
        }
        self.save_current_session_transcript();
        let current = self.active_session.session_id().to_string();
        let persisted = match self.runtime.store.list_chat_sessions(100).await {
            Ok(entries) => entries,
            Err(error) => {
                self.push_system_message(&format!("Could not load conversations: {error}"));
                return;
            }
        };
        let mut entries = Vec::with_capacity(persisted.len() + self.known_sessions.len());
        for summary in persisted {
            let live = summary.session_id == "default"
                || self
                    .runtime
                    .get_session(&summary.session_id)
                    .await
                    .is_some();
            entries.push(SessionPickerEntry {
                id: summary.session_id,
                title: one_line(&summary.title),
                preview: one_line(&summary.preview),
                status: summary.status,
                turn_count: summary.turn_count,
                updated_at_ts: summary.updated_at_ts,
                live,
            });
        }
        for id in self.known_sessions.clone() {
            if entries.iter().any(|entry| entry.id == id) {
                continue;
            }
            let transcript = if id == current {
                &self.transcript
            } else {
                self.session_transcripts
                    .get(&id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            };
            let title = transcript
                .iter()
                .find(|entry| entry.role == EntryRole::User)
                .map(|entry| one_line(&entry.body))
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| id.clone());
            let preview = transcript
                .iter()
                .rev()
                .find(|entry| entry.role == EntryRole::Assistant)
                .map(|entry| one_line(&entry.body))
                .unwrap_or_default();
            entries.push(SessionPickerEntry {
                id: id.clone(),
                title,
                preview,
                status: "idle".to_string(),
                turn_count: transcript
                    .iter()
                    .filter(|entry| entry.role == EntryRole::User)
                    .count(),
                updated_at_ts: 0,
                live: id == "default" || self.runtime.get_session(&id).await.is_some(),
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
                self.active_session.session_id()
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

    async fn switch_to_session(&mut self, id: &str, fresh: bool) {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return;
        }

        let current = self.active_session.session_id();
        if !fresh && current == id {
            self.push_system_message(&format!("Already on session: {id}"));
            return;
        }

        self.save_current_session_transcript();
        let session = if id == "default" {
            self.runtime.default_session().clone()
        } else if fresh {
            self.runtime.create_session(id).await
        } else if let Some(existing) = self.runtime.get_session(id).await {
            existing
        } else {
            self.runtime.create_session(id).await
        };

        self.active_session = session;
        self.ensure_known_session(id);
        self.redo_inputs.clear();
        self.activity.clear();
        if let Some(transcript) = self.session_transcripts.get(id).cloned() {
            self.transcript = transcript;
        } else if fresh {
            self.transcript.clear();
        } else {
            match self.runtime.store.load_chat_messages(id).await {
                Ok(messages) => {
                    if let Err(error) = self.active_session.restore_messages(&messages).await {
                        self.push_system_message(&format!(
                            "Could not restore model history for {id}: {error}"
                        ));
                    }
                    self.transcript = transcript_from_messages(&messages);
                }
                Err(error) => {
                    self.transcript.clear();
                    self.push_system_message(&format!(
                        "Could not restore conversation {id}: {error}"
                    ));
                }
            }
        }

        let action = if fresh {
            "Started a new session"
        } else {
            "Switched session"
        };
        self.push_system_message(&format!("{action}: {id}"));
    }

    fn save_current_session_transcript(&mut self) {
        let id = self.active_session.session_id().to_string();
        self.session_transcripts.insert(id, self.transcript.clone());
    }

    fn ensure_known_session(&mut self, id: &str) {
        if !self.known_sessions.iter().any(|known| known == id) {
            self.known_sessions.push(id.to_string());
        }
    }

    pub(super) async fn restore_initial_session(&mut self) {
        let id = self.active_session.session_id().to_string();
        let Ok(messages) = self.runtime.store.load_chat_messages(&id).await else {
            return;
        };
        if messages.is_empty() {
            return;
        }
        if let Err(error) = self.active_session.restore_messages(&messages).await {
            tracing::warn!("failed to restore session history for {id}: {error}");
        }
        self.transcript = transcript_from_messages(&messages);
        self.ensure_known_session(&id);
    }

    pub(super) fn close_session_picker(&mut self) {
        self.session_picker_open = false;
        self.session_picker_query.clear();
        self.session_picker_matches.clear();
        self.session_picker_selected = 0;
        self.session_picker_scroll = 0;
    }

    pub(super) fn refresh_session_picker_matches(&mut self) {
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

    pub(super) fn select_next_session(&mut self) {
        if self.session_picker_matches.is_empty() {
            return;
        }
        self.session_picker_selected =
            (self.session_picker_selected + 1) % self.session_picker_matches.len();
    }

    pub(super) fn select_previous_session(&mut self) {
        if self.session_picker_matches.is_empty() {
            return;
        }
        self.session_picker_selected = match self.session_picker_selected {
            0 => self.session_picker_matches.len() - 1,
            index => index - 1,
        };
    }

    pub(super) async fn activate_selected_session(&mut self) {
        let Some(entry) = self
            .session_picker_matches
            .get(self.session_picker_selected)
            .cloned()
        else {
            return;
        };
        self.close_session_picker();
        if entry.id != self.active_session.session_id() {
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
            export_transcript_markdown(self.active_session.session_id(), &self.transcript);
        let context = ToolInvocationContext {
            agent_type: AgentKind::Main,
            turn_id: None,
        };

        match self
            .runtime
            .tool_registry
            .execute(
                "write",
                &serde_json::json!({ "path": path, "content": content }),
                &context,
            )
            .await
        {
            Ok(result) if result.success => {
                self.push_system_message(&format!("Exported transcript to {path}"));
            }
            Ok(result) => {
                let error = result.error.unwrap_or_else(|| "write failed".to_string());
                self.push_system_message(&format!("Export failed: {error}"));
            }
            Err(error) => self.push_system_message(&format!("Export failed: {error}")),
        }
    }

    async fn handle_undo_command(&mut self) {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return;
        }

        let Some(input) = self.remove_last_visible_user_turn() else {
            self.push_system_message("Nothing to undo.");
            return;
        };

        let removed_model_history = self.active_session.agent.remove_last_user_turn().await;
        self.redo_inputs.push(input);
        if removed_model_history {
            self.push_system_message("Undid the last user turn.");
        } else {
            self.push_system_message("Undid the last visible user entry.");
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

        let history_removed = self.active_session.agent.compact_history(6).await;
        let transcript_removed = self.compact_transcript(12);
        if history_removed == 0 && transcript_removed == 0 {
            self.push_system_message("Nothing to compact yet.");
            return;
        }

        self.push_system_message(&format!(
            "Compacted {} model-history message(s) and {} transcript entr{}.",
            history_removed,
            transcript_removed,
            if transcript_removed == 1 { "y" } else { "ies" }
        ));
    }

    fn remove_last_visible_user_turn(&mut self) -> Option<String> {
        remove_last_user_turn_from_transcript(&mut self.transcript)
    }

    fn compact_transcript(&mut self, keep_recent: usize) -> usize {
        compact_transcript_entries(&mut self.transcript, keep_recent)
    }

    pub(super) async fn start_shell_command(&mut self, original_input: String) -> Result<()> {
        self.start_shell_command_inner(original_input, true).await
    }

    async fn start_shell_command_inner(
        &mut self,
        original_input: String,
        clear_redo: bool,
    ) -> Result<()> {
        let command = original_input
            .trim_start()
            .strip_prefix('!')
            .unwrap_or_default()
            .trim();
        if command.is_empty() {
            self.push_system_message("Usage: !<shell command>");
            return Ok(());
        }

        if clear_redo {
            self.redo_inputs.clear();
        }
        self.pending = true;
        self.push_user_message(&original_input);
        self.push_assistant_placeholder();

        let runtime = self.runtime.clone();
        let events_tx = self.events_tx.clone();
        let command = command.to_string();
        let rt = runtime.clone();
        runtime
            .spawn_tracked(async move {
                let task = rt.task_broker.submit(TaskKind::Shell, command.clone());
                task.progress("running");

                let context = ToolInvocationContext {
                    agent_type: AgentKind::Main,
                    turn_id: None,
                };
                let result = rt
                    .tool_registry
                    .execute(
                        "shell",
                        &serde_json::json!({ "command": command }),
                        &context,
                    )
                    .await;

                let message = match result {
                    Ok(result) if result.success => {
                        let shell_ok = result.output["success"].as_bool().unwrap_or(false);
                        if shell_ok {
                            task.finish_ok();
                        } else {
                            task.finish_err(shell_exit_label(&result.output));
                        }
                        format_shell_output(&result.output)
                    }
                    Ok(result) => {
                        let error = result.error.unwrap_or_else(|| "shell failed".to_string());
                        task.finish_err(error.clone());
                        format!("Shell command failed: {error}")
                    }
                    Err(error) => {
                        task.finish_err(error.to_string());
                        format!("Shell command failed: {error}")
                    }
                };

                let _ = events_tx
                    .send(AppEvent::Agent(
                        crate::agent::types::AgentEvent::TextDelta { delta: message },
                    ))
                    .await;
                let _ = events_tx
                    .send(AppEvent::Agent(crate::agent::types::AgentEvent::Done {
                        stop_reason: crate::llm::types::StopReason::Stop,
                        usage: Default::default(),
                    }))
                    .await;
                let _ = events_tx.send(AppEvent::TurnFinished(Ok(()))).await;
            })
            .await;

        Ok(())
    }

    fn refresh_provider_snapshot(&mut self) {
        self.providers = self
            .runtime
            .llm_registry
            .list_providers()
            .into_iter()
            .map(|provider| ProviderSummary {
                id: provider.id,
                key_source: provider.key_source.clone(),
                enabled: provider.enabled,
                model_count: provider.model_count,
            })
            .collect();
    }

    async fn start_workflow_run(&mut self, name: String) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return Ok(());
        }

        self.pending = true;
        self.redo_inputs.clear();
        self.push_user_message(&format!("/workflow {name}"));
        self.push_assistant_placeholder();

        let runtime = self.runtime.clone();
        let events_tx = self.events_tx.clone();

        let rt = runtime.clone();
        runtime
            .spawn_tracked(async move {
                let result = async {
                    let output = rt.workflow_runner.run_rhai(&name).await?;
                    let text = if output.is_null() {
                        format!("Workflow '{name}' completed.")
                    } else {
                        format!(
                            "Workflow '{name}' output:\n{}",
                            serde_json::to_string_pretty(&output).unwrap_or_default()
                        )
                    };
                    // Send the result as if the agent produced it
                    let _ = events_tx
                        .send(AppEvent::Agent(
                            crate::agent::types::AgentEvent::TextDelta { delta: text },
                        ))
                        .await;
                    let _ = events_tx
                        .send(AppEvent::Agent(crate::agent::types::AgentEvent::Done {
                            stop_reason: crate::llm::types::StopReason::Stop,
                            usage: Default::default(),
                        }))
                        .await;
                    Ok(())
                }
                .await;

                let _ = events_tx.send(AppEvent::TurnFinished(result)).await;
            })
            .await;

        Ok(())
    }

    async fn start_slash_skill_turn(&mut self, skill_name: String, prompt: String) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return Ok(());
        }

        self.pending = true;
        self.redo_inputs.clear();
        self.push_user_message(&format!("/{skill_name} {prompt}"));
        self.push_assistant_placeholder();

        let runtime = self.runtime.clone();
        let active_session = self.active_session.clone();
        let session_id = active_session.session_id().to_string();
        let active_skill = self
            .skills
            .iter()
            .find(|skill| skill.name == skill_name)
            .map(|skill| (skill.name.clone(), skill.content.clone()));
        let routed_agent = self.active_agent.clone();
        let events_tx = self.events_tx.clone();

        let rt = runtime.clone();
        runtime
            .spawn_tracked(async move {
                let mut subscriber = active_session.agent.subscribe();
                let subscriber_tx = events_tx.clone();
                let subscriber_task = tokio::spawn(async move {
                    while let Ok(event) = subscriber.recv().await {
                        let terminal = matches!(
                            event,
                            crate::agent::types::AgentEvent::Done { .. }
                                | crate::agent::types::AgentEvent::Error { .. }
                        );
                        if subscriber_tx.send(AppEvent::Agent(event)).await.is_err() {
                            break;
                        }
                        if terminal {
                            break;
                        }
                    }
                });

                let _ = rt
                    .store
                    .set_chat_session_title_if_empty(&session_id, &prompt)
                    .await;
                let prompt_text = build_prompt(&rt, &prompt, active_skill, routed_agent).await;
                let turn_result = async {
                    active_session.run_turn(&prompt_text).await?;
                    let _ = memory_writeback::run_writeback(
                        &rt.store,
                        &prompt,
                        &session_id,
                        Some(&rt.embedding_service),
                        Some(&rt.router),
                    )
                    .await;
                    Ok(())
                }
                .await;

                if turn_result.is_err() {
                    subscriber_task.abort();
                }
                let _ = subscriber_task.await;
                let _ = events_tx.send(AppEvent::TurnFinished(turn_result)).await;
            })
            .await;

        Ok(())
    }

    fn handle_providers_command(&mut self) {
        let lines: Vec<String> = self
            .runtime
            .llm_registry
            .list_providers()
            .into_iter()
            .map(|p| {
                let key = match &p.key_source {
                    crate::llm::registry::KeySource::None => "no key".to_string(),
                    crate::llm::registry::KeySource::Env(name) => format!("env {name}"),
                    crate::llm::registry::KeySource::Config => "config".to_string(),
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
        let models = self.runtime.llm_registry.list_models(filter_id);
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

    fn handle_model_command(&mut self, tail: &str) {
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
                // The registry validates provider/model/key and swaps the
                // chat route atomically; the next turn uses it. No restart.
                match self.runtime.llm_registry.set_chat_route(provider, model) {
                    Ok(()) => self.push_system_message(&format!(
                        "Chat route switched to {provider}/{model}. Next turn uses it."
                    )),
                    Err(error) => {
                        self.push_system_message(&format!("Cannot switch model: {error}"))
                    }
                }
            }
        }
    }

    /// Active chat model label for the status bar, e.g. "anthropic/claude-…".
    pub(super) fn active_chat_model(&self) -> Option<String> {
        self.runtime
            .llm_registry
            .route_for(crate::llm::types::TaskType::Chat)
            .map(|r| format!("{}/{}", r.provider, r.model))
    }

    pub(super) fn apply_agent_target(&mut self, target: Option<String>) {
        self.active_agent = target;
        match self.active_agent.as_deref() {
            Some(agent) => self.push_system_message(&format!("Active agent set to @{agent}")),
            None => self.push_system_message("Cleared active agent. Routing back to @main."),
        }
    }

    pub(super) fn refresh_slash_matches(&mut self) {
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
            .runtime
            .llm_registry
            .list_models(None)
            .into_iter()
            .filter(|model| model.source != ModelSource::Catalog)
            .filter(|model| {
                self.runtime
                    .llm_registry
                    .provider(model.info.provider)
                    .is_some_and(|provider| provider.enabled && provider.api_key.is_some())
            })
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
                if let Some(info) = self.runtime.llm_registry.get_model(provider_id, model) {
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

    pub(super) fn current_model_query(&self) -> Option<&str> {
        self.input.strip_prefix("/model ").map(str::trim_start)
    }

    pub(super) fn model_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input
            && self.current_model_query().is_some()
            && !self.slash_matches.is_empty()
    }

    pub(super) fn current_slash_query(&self) -> Option<&str> {
        let query = self.input.strip_prefix('/')?;
        if query.contains(char::is_whitespace) {
            return None;
        }
        Some(query)
    }

    pub(super) fn slash_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input && !self.slash_matches.is_empty()
    }

    pub(super) fn select_next_slash(&mut self) {
        if self.slash_matches.is_empty() {
            return;
        }
        self.slash_selected = (self.slash_selected + 1) % self.slash_matches.len();
    }

    pub(super) fn select_previous_slash(&mut self) {
        if self.slash_matches.is_empty() {
            return;
        }
        self.slash_selected = match self.slash_selected {
            0 => self.slash_matches.len() - 1,
            _ => self.slash_selected - 1,
        };
    }

    pub(super) fn should_complete_slash_on_enter(&self) -> bool {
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

    pub(super) fn apply_selected_slash_completion(&mut self) -> bool {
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

    pub(super) fn complete_slash_at_index(&mut self, index: usize) -> bool {
        if index >= self.slash_matches.len() {
            return false;
        }
        self.slash_selected = index;
        self.apply_selected_slash_completion()
    }

    pub(super) async fn refresh_file_matches(&mut self) {
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents)
        else {
            self.clear_file_matches();
            return;
        };

        if !self.file_candidates_loaded {
            self.file_candidates = load_workspace_file_candidates(&self.runtime).await;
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

    pub(super) fn clear_file_matches(&mut self) {
        self.file_matches.clear();
        self.file_selected = 0;
        self.file_scroll = 0;
    }

    pub(super) fn file_popup_visible(&self) -> bool {
        self.focus == FocusPane::Input
            && self.slash_matches.is_empty()
            && !self.file_matches.is_empty()
    }

    pub(super) fn select_next_file(&mut self) {
        if self.file_matches.is_empty() {
            return;
        }
        self.file_selected = (self.file_selected + 1) % self.file_matches.len();
    }

    pub(super) fn select_previous_file(&mut self) {
        if self.file_matches.is_empty() {
            return;
        }
        self.file_selected = match self.file_selected {
            0 => self.file_matches.len() - 1,
            _ => self.file_selected - 1,
        };
    }

    pub(super) fn should_complete_file_on_enter(&self) -> bool {
        let Some(query) = detect_file_reference_query(&self.input, self.cursor, &self.agents)
        else {
            return false;
        };
        let Some(selected) = self.file_matches.get(self.file_selected) else {
            return false;
        };
        selected != &query.query || self.file_matches.len() > 1
    }

    pub(super) fn apply_selected_file_completion(&mut self) -> bool {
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

    pub(super) fn complete_file_at_index(&mut self, index: usize) -> bool {
        if index >= self.file_matches.len() {
            return false;
        }
        self.file_selected = index;
        self.apply_selected_file_completion()
    }
}

fn truncate_str(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_string()
    } else {
        let kept: String = s.chars().take(width.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

async fn load_workspace_file_candidates(runtime: &ChatRuntime) -> Vec<String> {
    let mut files = Vec::new();
    collect_workspace_file_candidates(
        runtime.workspace_root(),
        runtime.workspace_root(),
        0,
        &mut files,
    );
    normalize_file_candidates(files, runtime.workspace_root())
}

fn normalize_file_candidates(files: Vec<String>, workspace_root: &Path) -> Vec<String> {
    let mut paths = files
        .into_iter()
        .filter_map(|file| normalize_file_candidate(&file, workspace_root))
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
}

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

fn collect_workspace_file_candidates(
    root: &Path,
    dir: &Path,
    depth: usize,
    files: &mut Vec<String>,
) {
    if depth > MAX_FILE_CANDIDATE_DEPTH || files.len() >= MAX_FILE_CANDIDATES {
        return;
    }

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_file_picker_name(&name) || file_type.is_symlink() {
            continue;
        }

        let path = entry.path();
        if file_type.is_file() {
            if let Some(path) = normalize_file_candidate(&path.to_string_lossy(), root) {
                files.push(path);
            }
            if files.len() >= MAX_FILE_CANDIDATES {
                return;
            }
        } else if file_type.is_dir() && !should_skip_file_picker_dir(&name) {
            dirs.push(path);
        }
    }

    dirs.sort();
    for dir in dirs {
        collect_workspace_file_candidates(root, &dir, depth + 1, files);
        if files.len() >= MAX_FILE_CANDIDATES {
            return;
        }
    }
}

fn should_skip_file_picker_name(name: &str) -> bool {
    name.starts_with('.')
}

fn should_skip_file_picker_dir(name: &str) -> bool {
    matches!(
        name,
        "target" | "node_modules" | "dist" | "build" | "coverage" | ".git"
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

async fn build_file_reference_prefix(runtime: &ChatRuntime, user_input: &str) -> String {
    let references = extract_file_references(user_input);
    if references.is_empty() {
        return String::new();
    }

    let context = ToolInvocationContext {
        agent_type: AgentKind::Main,
        turn_id: None,
    };
    let mut blocks = Vec::new();
    for path in references {
        let input = serde_json::json!({ "path": path });
        match runtime
            .tool_registry
            .execute("read", &input, &context)
            .await
        {
            Ok(result) if result.success => {
                let content = result.output["content"].as_str().unwrap_or_default();
                let (content, capped) = truncate_utf8_bytes(content, MAX_FILE_CONTEXT_BYTES);
                let truncated = capped || result.output["truncated"].as_bool().unwrap_or(false);
                let truncated_attr = if truncated {
                    r#" truncated="true""#
                } else {
                    ""
                };
                blocks.push(format!(
                    r#"<file path="{}"{truncated_attr}>
{content}
</file>"#,
                    escape_xml_attr(&path),
                ));
            }
            Ok(result) => {
                let error = result.error.unwrap_or_else(|| "read failed".to_string());
                blocks.push(format!(
                    r#"<file path="{}" error="{}" />"#,
                    escape_xml_attr(&path),
                    escape_xml_attr(&error)
                ));
            }
            Err(error) => blocks.push(format!(
                r#"<file path="{}" error="{}" />"#,
                escape_xml_attr(&path),
                escape_xml_attr(&error.to_string())
            )),
        }
    }

    format!("Referenced files:\n{}", blocks.join("\n\n"))
}

fn extract_file_references(input: &str) -> Vec<String> {
    let mut references = Vec::new();
    for token in input.split_whitespace() {
        let Some(raw) = token.strip_prefix('@') else {
            continue;
        };
        let path = normalize_file_reference(raw);
        if path.is_empty()
            || !looks_like_file_reference(&path)
            || references.iter().any(|existing| existing == &path)
        {
            continue;
        }
        references.push(path);
        if references.len() >= MAX_FILE_REFERENCES {
            break;
        }
    }
    references
}

fn normalize_file_reference(raw: &str) -> String {
    let trimmed = raw
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
        .trim_end_matches(|c| matches!(c, ',' | '.' | ';' | ':' | ')' | ']' | '}'));
    strip_line_suffix(trimmed).to_string()
}

fn strip_line_suffix(path: &str) -> &str {
    match path.rsplit_once(':') {
        Some((base, line)) if !base.is_empty() && line.chars().all(|c| c.is_ascii_digit()) => base,
        _ => path,
    }
}

fn looks_like_file_reference(path: &str) -> bool {
    path.contains('/') || path.contains('.')
}

fn truncate_utf8_bytes(content: &str, max_bytes: usize) -> (&str, bool) {
    if content.len() <= max_bytes {
        return (content, false);
    }

    // ponytail: fixed prompt cap; replace with token budgeting if this gets too blunt.
    let mut end = max_bytes;
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    (&content[..end], true)
}

fn escape_xml_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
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

fn strip_dynamic_context(text: &str) -> &str {
    if text.starts_with("Context:\n") {
        text.split_once("\n\n")
            .map(|(_, content)| content.trim())
            .unwrap_or(text.trim())
    } else {
        text.trim()
    }
}

fn transcript_from_messages(messages: &[ChatMessage]) -> Vec<TranscriptEntry> {
    let mut transcript = Vec::new();
    let mut pending_tools = std::collections::VecDeque::new();

    for message in messages {
        let (role, title, body, tool_call_id) = match message {
            ChatMessage::System(_) => continue,
            ChatMessage::User(_) | ChatMessage::UserParts(_) => (
                EntryRole::User,
                "You".to_string(),
                strip_dynamic_context(&message.text_for_storage()).to_string(),
                None,
            ),
            ChatMessage::Assistant(_) | ChatMessage::AssistantParts(_) => {
                let (body, tools) = persisted_assistant_parts(&message.text_for_storage());
                pending_tools.extend(tools);
                (EntryRole::Assistant, "Assistant".to_string(), body, None)
            }
            ChatMessage::Tool {
                tool_call_id,
                content,
            } => restored_tool_entry(&mut pending_tools, tool_call_id, content),
            ChatMessage::ToolParts { tool_call_id, .. } => restored_tool_entry(
                &mut pending_tools,
                tool_call_id,
                &message.text_for_storage(),
            ),
        };
        if body.trim().is_empty() {
            continue;
        }
        transcript.push(TranscriptEntry {
            role,
            title,
            body,
            reasoning: String::new(),
            tool_call_id,
            streaming: false,
        });
    }
    transcript
}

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

fn restored_tool_entry(
    pending_tools: &mut std::collections::VecDeque<String>,
    tool_call_id: &str,
    content: &str,
) -> (EntryRole, String, String, Option<String>) {
    let tool_name = pending_tools
        .pop_front()
        .unwrap_or_else(|| "result".to_string());
    let parsed = serde_json::from_str::<serde_json::Value>(content).ok();
    let failed = parsed
        .as_ref()
        .and_then(|value| value["error"].as_bool())
        .unwrap_or(false);
    let error = parsed.as_ref().and_then(|value| value["message"].as_str());
    (
        EntryRole::Tool,
        format!("Tool {tool_name}"),
        super::app::tool_result_summary(&tool_name, content, !failed, error),
        Some(tool_call_id.to_string()),
    )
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

fn export_transcript_markdown(session_id: &str, transcript: &[TranscriptEntry]) -> String {
    let mut out = format!("# miumiu chat export\n\nSession: `{session_id}`\n\n");
    for entry in transcript {
        out.push_str(&format!("## {}\n\n", transcript_role_label(entry.role)));
        if !entry.title.is_empty() && entry.title != transcript_role_label(entry.role) {
            out.push_str(&format!("_{}_\n\n", entry.title));
        }
        out.push_str(entry.body.trim_end());
        out.push_str("\n\n");
    }
    out
}

fn remove_last_user_turn_from_transcript(transcript: &mut Vec<TranscriptEntry>) -> Option<String> {
    let index = transcript
        .iter()
        .rposition(|entry| entry.role == EntryRole::User)?;
    let input = transcript[index].body.clone();
    transcript.truncate(index);
    Some(input)
}

fn compact_transcript_entries(transcript: &mut Vec<TranscriptEntry>, keep_recent: usize) -> usize {
    let keep_recent = keep_recent.max(1);
    if transcript.len() <= keep_recent + 1 {
        return 0;
    }

    let preserve = usize::from(
        transcript
            .first()
            .is_some_and(|entry| entry.role == EntryRole::System),
    );
    let keep_start = transcript.len().saturating_sub(keep_recent);
    if keep_start <= preserve {
        return 0;
    }

    let removed = keep_start - preserve;
    transcript.drain(preserve..keep_start);
    transcript.insert(
        preserve,
        TranscriptEntry {
            role: EntryRole::System,
            title: "System".to_string(),
            body: format!(
                "Compacted {removed} older transcript entr{}.",
                if removed == 1 { "y" } else { "ies" }
            ),
            reasoning: String::new(),
            tool_call_id: None,
            streaming: false,
        },
    );
    removed
}

fn transcript_role_label(role: EntryRole) -> &'static str {
    match role {
        EntryRole::User => "User",
        EntryRole::Assistant => "Assistant",
        EntryRole::Tool => "Tool",
        EntryRole::System => "System",
    }
}

fn format_shell_output(output: &serde_json::Value) -> String {
    let mut sections = vec![format!("Shell command {}", shell_exit_label(output))];
    let stdout = output["stdout"].as_str().unwrap_or_default().trim_end();
    if !stdout.is_empty() {
        sections.push(format!("stdout:\n{stdout}"));
    }
    let stderr = output["stderr"].as_str().unwrap_or_default().trim_end();
    if !stderr.is_empty() {
        sections.push(format!("stderr:\n{stderr}"));
    }
    sections.join("\n\n")
}

fn shell_exit_label(output: &serde_json::Value) -> String {
    match output["exit_code"].as_i64() {
        Some(code) => format!("exited with code {code}"),
        None => "ended without an exit code".to_string(),
    }
}

pub(super) async fn build_prompt(
    runtime: &ChatRuntime,
    user_input: &str,
    active_skill: Option<(String, String)>,
    active_agent: Option<String>,
) -> String {
    let mut parts = Vec::new();

    let memory_prefix = memory_context::build_memory_prefix(
        &runtime.store,
        user_input,
        Some(&runtime.embedding_service),
    )
    .await;
    if !memory_prefix.is_empty() {
        parts.push(memory_prefix);
    }

    let file_prefix = build_file_reference_prefix(runtime, user_input).await;
    if !file_prefix.is_empty() {
        parts.push(file_prefix);
    }

    if let Some((skill_name, skill_prompt)) = active_skill {
        parts.push(format!("Active skill '{}':\n{}", skill_name, skill_prompt));
    }

    if let Some(agent) = active_agent {
        parts.push(format!(
            "The user routed this turn to agent '{}'. Treat that as the requested persona or task focus.",
            agent
        ));
    }

    parts.push(user_input.to_string());
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::paths::RuntimePaths;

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
    fn export_transcript_writes_markdown_roles() {
        let markdown = export_transcript_markdown(
            "session-1",
            &[
                TranscriptEntry {
                    role: EntryRole::User,
                    title: "You".to_string(),
                    body: "hello".to_string(),
                    reasoning: String::new(),
                    tool_call_id: None,
                    streaming: false,
                },
                TranscriptEntry {
                    role: EntryRole::Assistant,
                    title: "Assistant".to_string(),
                    body: "hi back".to_string(),
                    reasoning: String::new(),
                    tool_call_id: None,
                    streaming: false,
                },
            ],
        );

        assert!(markdown.contains("Session: `session-1`"));
        assert!(markdown.contains("## User"));
        assert!(markdown.contains("hello"));
        assert!(markdown.contains("## Assistant"));
        assert!(markdown.contains("hi back"));
    }

    #[test]
    fn persisted_messages_restore_as_visible_transcript() {
        let transcript = transcript_from_messages(&[
            ChatMessage::System("hidden prompt".to_string()),
            ChatMessage::User("Context:\n- Workspace: /tmp\n\nShow the current path".to_string()),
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
        ]);

        assert_eq!(transcript.len(), 3);
        assert_eq!(transcript[0].body, "Show the current path");
        assert_eq!(transcript[1].role, EntryRole::Tool);
        assert_eq!(transcript[1].title, "Tool shell");
        assert_eq!(transcript[1].body, "completed: exit 0 | /tmp");
        assert_eq!(transcript[1].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(transcript[2].body, "/tmp");
    }

    #[test]
    fn remove_last_user_turn_from_transcript_truncates_tail() {
        let mut transcript = vec![
            transcript_entry(EntryRole::System, "welcome"),
            transcript_entry(EntryRole::User, "first"),
            transcript_entry(EntryRole::Assistant, "first answer"),
            transcript_entry(EntryRole::User, "second"),
            transcript_entry(EntryRole::Assistant, "second answer"),
        ];

        let undone = remove_last_user_turn_from_transcript(&mut transcript);
        assert_eq!(undone.as_deref(), Some("second"));
        assert_eq!(transcript.len(), 3);
        assert_eq!(
            transcript.last().map(|entry| entry.body.as_str()),
            Some("first answer")
        );
    }

    #[test]
    fn compact_transcript_entries_preserves_welcome_and_recent_tail() {
        let mut transcript = vec![transcript_entry(EntryRole::System, "welcome")];
        for index in 0..8 {
            transcript.push(transcript_entry(EntryRole::User, &format!("u{index}")));
            transcript.push(transcript_entry(EntryRole::Assistant, &format!("a{index}")));
        }

        let removed = compact_transcript_entries(&mut transcript, 4);
        assert_eq!(removed, 12);
        assert_eq!(
            transcript.first().map(|entry| entry.body.as_str()),
            Some("welcome")
        );
        assert!(transcript[1].body.contains("Compacted 12"));
        assert_eq!(transcript.len(), 6);
        assert_eq!(
            transcript.last().map(|entry| entry.body.as_str()),
            Some("a7")
        );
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

    #[test]
    fn workspace_file_candidates_skip_bulky_build_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Cargo.toml"), "[package]").unwrap();
        std::fs::create_dir_all(tmp.path().join("target/debug")).unwrap();
        std::fs::write(tmp.path().join("target/debug/noise"), "compiled").unwrap();

        let mut files = Vec::new();
        collect_workspace_file_candidates(tmp.path(), tmp.path(), 0, &mut files);
        files.sort();

        assert_eq!(files, vec!["Cargo.toml"]);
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
                        "memory_judge": { "provider": "openrouter", "model": "stub-model" },
                        "memory_extract": { "provider": "openrouter", "model": "stub-model" },
                        "general": { "provider": "openrouter", "model": "stub-model" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let runtime = ChatRuntime::start(&paths).await.unwrap();
        let prefix = build_file_reference_prefix(&runtime, "summarize @note.txt").await;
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
                        "memory_judge": { "provider": "openrouter", "model": "vendor/model-one" },
                        "memory_extract": { "provider": "openrouter", "model": "vendor/model-one" },
                        "general": { "provider": "openrouter", "model": "vendor/model-one" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let runtime = std::sync::Arc::new(ChatRuntime::start(&paths).await.unwrap());
        let mut app = ChatTuiApp::new(runtime.clone(), paths);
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

    fn transcript_entry(role: EntryRole, body: &str) -> TranscriptEntry {
        TranscriptEntry {
            role,
            title: transcript_role_label(role).to_string(),
            body: body.to_string(),
            reasoning: String::new(),
            tool_call_id: None,
            streaming: false,
        }
    }
}
