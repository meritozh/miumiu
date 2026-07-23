use anyhow::Result;

use crate::runtime::chat_runtime::ChatRuntime;
use crate::runtime::memory_context;
use crate::runtime::memory_writeback;

use super::slash::{SlashCommand, SlashEntryKind};
use super::state::{AppEvent, ChatTuiApp, FocusPane};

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
                self.push_system_message(
                    "Commands: /help, /model, /clear, /new, /session, /tools, /tool <name>, /skills, /skill <name|off>, /agents, /agent <name|off>, /workflows, /workflow <name>, /exit",
                );
            }
            SlashEntryKind::Command(SlashCommand::Model) => self.handle_model_command(tail.trim()),
            SlashEntryKind::Command(SlashCommand::Providers) => self.handle_providers_command(),
            SlashEntryKind::Command(SlashCommand::Models) => self.handle_models_command(tail.trim()),
            SlashEntryKind::Command(SlashCommand::Exit) => {
                self.should_quit = true;
            }
            SlashEntryKind::Command(SlashCommand::Clear) => {
                self.transcript.clear();
                self.activity.clear();
                self.active_session.agent.reset_history().await;
                self.push_system_message("Transcript cleared and agent history reset.");
            }
            SlashEntryKind::Command(SlashCommand::New) => {
                let new_id = uuid::Uuid::new_v4().to_string();
                let new_session = self.runtime.create_session(&new_id).await;
                self.active_session = new_session;
                self.transcript.clear();
                self.activity.clear();
                self.push_system_message(&format!("Started a new session: {new_id}"));
            }
            SlashEntryKind::Command(SlashCommand::Session) => {
                self.push_system_message(&format!(
                    "Current session: {}",
                    self.active_session.session_id()
                ));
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
                    self.push_system_message("Usage: /workflow <name>  — run a Rhai workflow script");
                } else {
                    self.start_workflow_run(name.to_string()).await?;
                }
            },
        }

        Ok(())
    }

    async fn start_workflow_run(&mut self, name: String) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return Ok(());
        }

        self.pending = true;
        self.push_user_message(&format!("/workflow {name}"));
        self.push_assistant_placeholder();

        let runtime = self.runtime.clone();
        let events_tx = self.events_tx.clone();

        let rt = runtime.clone();
        runtime.spawn_tracked(async move {
            let result = async {
                let output = rt.workflow_runner.run_rhai(&name).await?;
                let text = if output.is_null() {
                    format!("Workflow '{name}' completed.")
                } else {
                    format!("Workflow '{name}' output:\n{}", serde_json::to_string_pretty(&output).unwrap_or_default())
                };
                // Send the result as if the agent produced it
                let _ = events_tx.send(AppEvent::Agent(
                    crate::agent::types::AgentEvent::TextDelta { delta: text },
                )).await;
                let _ = events_tx.send(AppEvent::Agent(
                    crate::agent::types::AgentEvent::Done {
                        stop_reason: crate::llm::types::StopReason::Stop,
                        usage: Default::default(),
                    },
                )).await;
                Ok(())
            }
            .await;

            let _ = events_tx.send(AppEvent::TurnFinished(result)).await;
        }).await;

        Ok(())
    }

    async fn start_slash_skill_turn(&mut self, skill_name: String, prompt: String) -> Result<()> {
        if self.pending {
            self.push_system_message("A turn is already running. Wait for the stream to finish.");
            return Ok(());
        }

        self.pending = true;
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
        runtime.spawn_tracked(async move {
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

            let prompt_text = build_prompt(&rt, &prompt, active_skill, routed_agent).await;
            let turn_result = async {
                active_session.run_turn(&prompt_text).await?;
                let _ = memory_writeback::run_writeback(&rt.store, &prompt, &session_id, Some(&rt.embedding_service), Some(&rt.router)).await;
                Ok(())
            }
            .await;

            let _ = subscriber_task.await;
            let _ = events_tx.send(AppEvent::TurnFinished(turn_result)).await;
        }).await;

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
                    if m.info.capabilities.tools { "tool " } else { "" },
                    if m.info.capabilities.reasoning { "R " } else { "" },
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
        use crate::llm::types::TaskType;

        match tail {
            "" => {
                // Print the current chat route.
                match self.runtime.llm_registry.route_for(TaskType::Chat) {
                    Some(route) => self.push_system_message(&format!(
                        "Chat route: {}/{}",
                        route.provider, route.model
                    )),
                    None => self.push_system_message("No chat route configured."),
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
                    Err(error) => self.push_system_message(&format!("Cannot switch model: {error}")),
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
        self.cursor = self.input.len();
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
}

fn truncate_str(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_string()
    } else {
        let kept: String = s.chars().take(width.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

pub(super) async fn build_prompt(
    runtime: &ChatRuntime,
    user_input: &str,
    active_skill: Option<(String, String)>,
    active_agent: Option<String>,
) -> String {
    let mut parts = Vec::new();

    let memory_prefix = memory_context::build_memory_prefix(&runtime.store, user_input, Some(&runtime.embedding_service)).await;
    if !memory_prefix.is_empty() {
        parts.push(memory_prefix);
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
