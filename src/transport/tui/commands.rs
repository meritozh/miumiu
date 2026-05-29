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
                    "Commands: /help, /model, /clear, /new, /session, /tools, /tool <name>, /skills, /skill <name|off>, /agents, /agent <name|off>, /exit",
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
                self.runtime.agent.reset_history().await;
                self.push_system_message("Transcript cleared and agent history reset.");
            }
            SlashEntryKind::Command(SlashCommand::New) => {
                let session_id = self.session.create_session().to_string();
                self.transcript.clear();
                self.activity.clear();
                self.runtime.agent.reset_history().await;
                self.push_system_message(&format!("Started a new session: {session_id}"));
            }
            SlashEntryKind::Command(SlashCommand::Session) => {
                self.push_system_message(&format!(
                    "Current session: {}",
                    self.session.session_id()
                ));
            }
            SlashEntryKind::Command(SlashCommand::Tools) => {
                let body = self
                    .runtime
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
                    .runtime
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
        }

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
        let session_id = self.session.session_id().to_string();
        let active_skill = self
            .skills
            .iter()
            .find(|skill| skill.name == skill_name)
            .map(|skill| (skill.name.clone(), skill.content.clone()));
        let routed_agent = self.active_agent.clone();
        let events_tx = self.events_tx.clone();

        tokio::spawn(async move {
            let mut subscriber = runtime.agent.subscribe();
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

            let prompt_text = build_prompt(&runtime, &prompt, active_skill, routed_agent).await;
            let turn_result = async {
                runtime.run_turn(&prompt_text).await?;
                let _ = memory_writeback::run_writeback(&runtime.store, &prompt, &session_id).await;
                Ok(())
            }
            .await;

            let _ = subscriber_task.await;
            let _ = events_tx.send(AppEvent::TurnFinished(turn_result)).await;
        });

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
        use crate::llm::types::{ProviderId, RouteConfig, TaskType};

        match tail {
            "" => {
                // Print the current chat route.
                if let Some(route) = self.runtime.llm_registry.routing().get(&TaskType::Chat) {
                    self.push_system_message(&format!(
                        "Chat route: {}/{}",
                        route.provider, route.model
                    ));
                } else {
                    self.push_system_message("No chat route configured.");
                }
            }
            requested => {
                let Some((provider, model)) = requested.split_once('/') else {
                    self.push_system_message(
                        "Usage: /model <provider>/<model-id>  (e.g. anthropic/claude-sonnet-4-6)",
                    );
                    return;
                };
                let Some(pid) = ProviderId::from_route_name(provider) else {
                    self.push_system_message(&format!("Unknown provider '{provider}'."));
                    return;
                };
                if self.runtime.llm_registry.get_model(pid, model).is_none()
                    && pid != ProviderId::OpenRouter
                {
                    self.push_system_message(&format!(
                        "Model {provider}/{model} not in registry. Use `/models {provider}` to list.",
                    ));
                    return;
                }
                let entry = self.runtime.llm_registry.provider(pid);
                if entry.is_some_and(|p| p.api_key.is_none()) {
                    self.push_system_message(&format!(
                        "Provider {provider} has no API key configured — set providers.{provider}.apiKey or export {}.",
                        pid.env_var_name(),
                    ));
                    return;
                }
                // Live route switching is not yet plumbed — the registry is
                // built once at startup. For now, document the swap and let
                // the user restart with updated config.
                let _placeholder = RouteConfig {
                    provider: provider.to_string(),
                    model: model.to_string(),
                };
                self.push_system_message(&format!(
                    "Route preview: chat → {provider}/{model}. Live switching arrives with the registry hot-reload follow-up; for now, update routing.chat in config.json and restart.",
                ));
            }
        }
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
            return;
        };

        self.slash_matches = self.slash_registry.suggestions(query);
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

    let memory_prefix = memory_context::build_memory_prefix(&runtime.store, user_input).await;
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
