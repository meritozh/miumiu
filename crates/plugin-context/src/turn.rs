use super::*;
use miumiu_contracts::llm::AgentEvent;
use miumiu_storage_contracts::conversation::{ConversationProjector, ConversationStatus};
// RunEngine wrapper replaced by RuntimeStore::record_agent_progress directly (Phase 7c).
use plugin_tools::types::merge_context_sources;
use rig_core::completion::Message;

pub struct ContextTurn {
    pub coordinator: Arc<ContextCoordinator>,
    pub run: RunContext,
    pub user: WriteReceipt,
    pub user_parts: Vec<ChatContentPart>,
    pub window_epoch: std::sync::atomic::AtomicU64,
    state: Mutex<TurnState>,
    events: Option<broadcast::Sender<ConversationEvent>>,
}

struct TurnState {
    projector: ConversationProjector,
    terminal: Option<ConversationEvent>,
    active_message: Option<String>,
    last_message: Option<String>,
    tool_dispatched: bool,
    last_source: Option<RecordPin>,
    last_sequence: u64,
    context_sources: Vec<RecordPin>,
}

impl ContextTurn {
    pub fn new(
        coordinator: Arc<ContextCoordinator>,
        run: RunContext,
        turn: ConversationTurnRecord,
        user: WriteReceipt,
        events: Option<broadcast::Sender<ConversationEvent>>,
        user_parts: Vec<ChatContentPart>,
        epoch: u64,
    ) -> Arc<Self> {
        let last_sequence = user.history_sequence.unwrap_or(0);
        let last_source = Some(user.pin.clone());
        Arc::new(Self {
            coordinator,
            run,
            user,
            user_parts,
            window_epoch: std::sync::atomic::AtomicU64::new(epoch),
            events,
            state: Mutex::new(TurnState {
                projector: ConversationProjector::new(turn),
                terminal: None,
                active_message: None,
                last_message: None,
                tool_dispatched: false,
                last_source,
                last_sequence,
                context_sources: Vec::new(),
            }),
        })
    }

    /// Returns only after the original event and its runtime projection are
    /// durable. Broadcast subscribers are presentation consumers.
    pub async fn emit(&self, event: AgentEvent) -> anyhow::Result<()> {
        self.emit_with_sources(event, Vec::new()).await
    }

    pub async fn emit_with_sources(
        &self,
        event: AgentEvent,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        let mut known_sources = state.context_sources.clone();
        merge_context_sources(&mut known_sources, sources.iter().cloned())?;
        let (event_id, kind) = match &event {
            AgentEvent::TurnStart { .. } => {
                self.close_message(&mut state, MessageStatus::Interrupted, Value::Null)
                    .await?;
                let id = format!("{}:assistant:{}", self.run.run_id, ulid::Ulid::new());
                state.active_message = Some(id.clone());
                (
                    format!("{id}:start"),
                    HistoryKind::AssistantStarted { message_id: id },
                )
            }
            AgentEvent::TextDelta { .. } | AgentEvent::Reasoning { .. } => {
                let id = if let Some(id) = &state.active_message {
                    id.clone()
                } else {
                    let id = format!("{}:assistant:{}", self.run.run_id, ulid::Ulid::new());
                    self.coordinator
                        .append(
                            &self.run,
                            format!("{id}:start"),
                            HistoryKind::AssistantStarted {
                                message_id: id.clone(),
                            },
                            Value::Null,
                        )
                        .await?;
                    state.active_message = Some(id.clone());
                    id
                };
                let session = self.run.thread_id.clone();
                let message = id.clone();
                let progress = self
                    .coordinator
                    .call(
                        self.coordinator.access(Some(&self.run), Actor::System),
                        move |store| store.message_state(&session, &message),
                    )
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("assistant stream is missing"))?;
                (
                    format!("{id}:fragment:{}", progress.next_fragment),
                    HistoryKind::AssistantFragment {
                        message_id: id,
                        ordinal: progress.next_fragment,
                    },
                )
            }
            AgentEvent::ToolStart {
                tool_call_id,
                tool_name,
                ..
            } => {
                state.tool_dispatched = true;
                (
                    format!("{}:tool:{tool_call_id}:call", self.run.run_id),
                    HistoryKind::ToolCall {
                        message_id: state.last_message.clone(),
                        call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                    },
                )
            }
            AgentEvent::ToolEnd {
                tool_call_id,
                outcome,
                ..
            } => (
                format!("{}:tool:{tool_call_id}:result", self.run.run_id),
                HistoryKind::ToolResult {
                    call_id: tool_call_id.clone(),
                    outcome: match outcome {
                        miumiu_contracts::tools::ToolOutcome::Succeeded => ToolOutcome::Succeeded,
                        miumiu_contracts::tools::ToolOutcome::RejectedBeforeDispatch => {
                            ToolOutcome::RejectedBeforeDispatch
                        }
                        miumiu_contracts::tools::ToolOutcome::FailedNoEffect => {
                            ToolOutcome::FailedNoEffect
                        }
                        miumiu_contracts::tools::ToolOutcome::EffectUnknown => {
                            ToolOutcome::EffectUnknown
                        }
                    },
                },
            ),
            AgentEvent::Done { .. } | AgentEvent::Error { .. } => {
                let status = if matches!(event, AgentEvent::Done { .. }) {
                    MessageStatus::Completed
                } else {
                    MessageStatus::Failed
                };
                self.close_message(&mut state, status, Value::Null).await?;
                (format!("{}:terminal", self.run.run_id), HistoryKind::Notice)
            }
            AgentEvent::Progress { .. } => (
                format!(
                    "{}:progress:{}",
                    self.run.run_id,
                    blake3::hash(&serde_json::to_vec(&event)?).to_hex()
                ),
                HistoryKind::Notice,
            ),
        };
        let dependencies = if matches!(
            event,
            AgentEvent::TextDelta { .. }
                | AgentEvent::Reasoning { .. }
                | AgentEvent::TurnStart { .. }
                | AgentEvent::ToolStart { .. }
        ) {
            known_sources.clone()
        } else {
            sources
        };
        let receipt = self
            .coordinator
            .append_with_sources(
                &self.run,
                event_id,
                kind,
                serde_json::to_value(&event)?,
                dependencies,
            )
            .await?;
        state.context_sources = known_sources;
        state.last_sequence = receipt.history_sequence.expect("history receipt sequence");
        let source = receipt.pin;
        state.last_source = Some(source.clone());
        match &event {
            AgentEvent::ToolStart {
                tool_name,
                tool_call_id,
                arguments,
                effect_contract,
                memory_exposure,
            } => {
                self.coordinator
                    .runtime
                    .record_tool_call_start_with_memory_exposure(
                        &self.run.thread_id,
                        &self.run.run_id,
                        tool_call_id,
                        tool_name,
                        arguments,
                        *effect_contract,
                        memory_exposure.clone(),
                    )
                    .await?;
            }
            AgentEvent::ToolEnd {
                tool_call_id,
                result,
                outcome,
                error,
                ..
            } => {
                self.coordinator
                    .runtime
                    .record_tool_call_end(tool_call_id, result, *outcome, error.as_deref())
                    .await?;
            }
            AgentEvent::Progress {
                epoch,
                model_iterations,
                compacted_messages,
                usage,
            } => {
                self.coordinator.runtime.record_agent_progress(
                    &self.run.run_id,
                    *epoch,
                    *model_iterations,
                    *compacted_messages,
                    usage,
                )?;
            }
            _ => {}
        }
        let message_id = state.active_message.clone();
        // Snapshot terminal intent before `event` is consumed by the projector.
        let (is_terminal, terminal_error): (bool, Option<String>) = match &event {
            AgentEvent::Error { message } => (true, Some(message.clone())),
            AgentEvent::Done { .. } => (true, None),
            _ => (false, None),
        };
        let updates = state.projector.apply_saved_event(event, source, message_id);
        let mut running = state.projector.turn().clone();
        if running.status != ConversationStatus::Running {
            running.status = ConversationStatus::Running;
            running.completed_at_ts = None;
            running.error = None;
        }
        self.coordinator.runtime.cache_conversation_turn(&running)?;
        for event in updates {
            if matches!(event, ConversationEvent::TurnCompleted { .. }) {
                state.terminal = Some(event);
            } else if let Some(tx) = &self.events {
                let _ = tx.send(event);
            }
        }
        // Terminal boundary: on a real Done/Error, append the durable mmdb
        // terminal turn ref to the run's working-context history ring (and, on
        // Error, record a blocker carrying the real message). Best-effort; a WC
        // fault must never fail the chat turn.
        if is_terminal {
            if let Some(pin) = state.last_source.clone() {
                let sequence = state.last_sequence;
                self.coordinator
                    .wc_terminal(&self.run.run_id, &pin, sequence, terminal_error.as_deref())
                    .await;
            }
        }
        Ok(())
    }

    async fn close_message(
        &self,
        state: &mut TurnState,
        status: MessageStatus,
        payload: Value,
    ) -> anyhow::Result<()> {
        if let Some(id) = state.active_message.clone() {
            // Completion may have committed even when its acknowledgement was
            // lost. Adopt that exact record before handling a later error event.
            self.coordinator.recover_pending().await?;
            let event_id = format!("{id}:terminal");
            let operation = operation_id(&event_id);
            let receipt = self
                .coordinator
                .call(
                    self.coordinator.access(Some(&self.run), Actor::System),
                    move |store| store.operation_receipt(operation),
                )
                .await?;
            let receipt = match receipt {
                Some(receipt) => receipt,
                None => {
                    self.coordinator
                        .append_with_sources(
                            &self.run,
                            event_id,
                            HistoryKind::AssistantTerminal {
                                message_id: id.clone(),
                                status,
                            },
                            payload,
                            state.context_sources.clone(),
                        )
                        .await?
                }
            };
            state.last_source = Some(receipt.pin);
            state.last_sequence = receipt.history_sequence.expect("history receipt sequence");
            state.last_message = Some(id);
            state.active_message = None;
        }
        Ok(())
    }

    pub async fn finish_model(&self, message: &Message) -> anyhow::Result<()> {
        let mut state = self.state.lock().await;
        self.close_message(
            &mut state,
            MessageStatus::Completed,
            serde_json::json!({ "message": message }),
        )
        .await
    }

    pub async fn add_context_sources(&self, sources: Vec<RecordPin>) -> anyhow::Result<()> {
        merge_context_sources(&mut self.state.lock().await.context_sources, sources)
    }

    pub async fn context_sources(&self) -> Vec<RecordPin> {
        self.state.lock().await.context_sources.clone()
    }

    pub async fn retain_available_sources(&self) -> anyhow::Result<()> {
        let pins = self.context_sources().await;
        let available = self
            .coordinator
            .call(
                self.coordinator.access(Some(&self.run), Actor::System),
                move |store| {
                    pins.into_iter()
                        .filter_map(|pin| match store.read_payload(&pin, 0, 1) {
                            Ok(_) => Some(Ok(pin)),
                            Err(ContextError::Unavailable(_)) => None,
                            Err(error) => Some(Err(error)),
                        })
                        .collect::<ContextResult<Vec<_>>>()
                },
            )
            .await?;
        self.state.lock().await.context_sources = available;
        Ok(())
    }

    pub async fn projected_turn(&self) -> (ConversationTurnRecord, Option<ConversationEvent>) {
        let state = self.state.lock().await;
        (state.projector.turn().clone(), state.terminal.clone())
    }

    pub async fn has_dispatched_tools(&self) -> bool {
        self.state.lock().await.tool_dispatched
    }
    pub async fn last_source(&self) -> Option<RecordPin> {
        self.state.lock().await.last_source.clone()
    }
    pub async fn recovery_boundary(&self, epoch: u64) -> anyhow::Result<WriteReceipt> {
        let mut state = self.state.lock().await;
        let receipt = self
            .coordinator
            .append(
                &self.run,
                format!(
                    "{}:recovery:{epoch}:{}",
                    self.run.run_id, state.last_sequence
                ),
                HistoryKind::Notice,
                serde_json::json!({"recovery_boundary":true,"availability_epoch":epoch}),
            )
            .await?;
        state.last_source = Some(receipt.pin.clone());
        state.last_sequence = receipt.history_sequence.expect("history receipt sequence");
        Ok(receipt)
    }

    pub async fn history_position(&self) -> u64 {
        self.state.lock().await.last_sequence
    }
}

// Bridge: the tool execution bridge (plugin-tools) reaches the current turn
// through this lease trait to avoid a compile cycle. Moves to plugin-context
// in a later phase.
#[async_trait::async_trait]
impl miumiu_storage_contracts::ToolTurnSink for ContextTurn {
    async fn emit_with_sources(
        &self,
        event: AgentEvent,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<()> {
        self.emit_with_sources(event, sources).await
    }

    async fn last_source(&self) -> Option<RecordPin> {
        self.last_source().await
    }
}
