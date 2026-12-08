use super::*;
use crate::harness::native::NativeAttempt;
use serde_json::{json, Value};

/// A configured provider handle, paired with a witness for the route that
/// produced it. Authentication values are never serialized into a request fact.
#[derive(Clone)]
pub(crate) struct ModelBinding {
    pub snapshot: Value,
    pub changed: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// A model change occurs only between steps, after all tool results have been
/// committed. Hand the window back to the router with its cumulative control.
#[derive(Clone, Debug, thiserror::Error)]
#[error("model configuration changed at step boundary")]
pub(crate) struct RouteChanged {
    pub history: Vec<RigMessage>,
    pub epoch: u64,
    pub epoch_iterations: usize,
    pub compacted_messages: u64,
    pub compaction_summary: Option<String>,
    pub last_output_tokens: u64,
    pub recent_calls: Vec<(String, String)>,
}

pub(crate) struct ModelRequest {
    native: NativeAttempt,
    id: String,
    recorded: bool,
}

fn hash_json(value: &impl Serialize) -> Result<String> {
    // Avoid a second full window allocation just to calculate the digest.
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, value)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// The exact rig request is built once by the caller. Its digest, route and
/// source set remain the same through each request attempt for this step.
pub(crate) struct FrozenStep {
    native: NativeAttempt,
    step: usize,
    binding: Value,
    sources: Vec<mmdb::context::RecordPin>,
    epoch: u64,
}

impl FrozenStep {
    pub(crate) async fn capture(
        context: &ContextTurn,
        route: Option<&ModelBinding>,
        kind: crate::runtime::execution::ModelCallKind,
        step: usize,
        request: &rig_core::completion::CompletionRequest,
        estimated_input: u64,
        tools: Option<&crate::tools::registry::ToolSetSnapshot>,
    ) -> Result<Option<Self>> {
        let Some(native) = context.native_attempt() else {
            return Ok(None);
        };
        let mut sources = context.context_sources().await;
        if !sources.contains(&context.user.pin) {
            sources.push(context.user.pin.clone());
        }
        let epoch = context.window_epoch.load(Ordering::SeqCst);
        let system: Vec<_> = request
            .chat_history
            .iter()
            .filter(|m| matches!(m, RigMessage::System { .. }))
            .collect();
        let execution_tools = tools.map(|set| {
            set.list_tools()
                .into_iter()
                .map(|t| {
                    (
                        t.name,
                        t.feature,
                        t.output_schema,
                        t.effect,
                        t.memory_exposure,
                    )
                })
                .collect::<Vec<_>>()
        });
        let binding = json!({
            "schema_version":1, "step":step, "request_kind":kind, "model":route.map(|r| &r.snapshot),
            "step_inputs":context.step_input_bindings(false),
            "request_digest":hash_json(request)?, "prompt_revision":hash_json(&system)?,
            "tool_schema_revision":hash_json(&request.tools)?, "sources":sources, "accepted_inputs":context.step_input_bindings(true),
            "availability_epoch":epoch, "feature_revision":context.run.profile_revision, "tool_generation":tools.map(|s|s.generation()),
            "tool_contract_digest": hash_json(&execution_tools)?, "feature_digest":context.run.feature_digest,
            "estimated_input_tokens":estimated_input, "max_output_tokens":request.max_tokens,
        });
        Ok(Some(Self {
            native,
            step,
            binding,
            sources,
            epoch,
        }))
    }

    pub fn id(&self, ordinal: u32) -> String {
        format!(
            "{}:step:{}:request:{ordinal}",
            self.native.key.attempt_id, self.step
        )
    }

    pub fn begin(
        &self,
        context: &ContextTurn,
        ordinal: u32,
        claims: Vec<mmdb::NamespacedStateMutation>,
    ) -> Result<ModelRequest> {
        let owner = &context.coordinator;
        let store = owner
            .database
            .context(owner.access(Some(&context.run), mmdb::native_memory::Actor::System))?;
        let _sources = store.validate_current_guard(&self.sources, None, Some(self.epoch))?;
        let id = self.id(ordinal);
        let mut binding = self.binding.clone();
        binding["request_attempt"] = json!(ordinal);
        self.native.model_intent(&id, binding, claims)?;
        Ok(ModelRequest {
            native: self.native.clone(),
            id,
            recorded: false,
        })
    }
}

impl ModelRequest {
    pub fn failed(mut self, stage: &str, error: &anyhow::Error) -> Result<()> {
        let sum = blake3::hash(error.to_string().as_bytes())
            .to_hex()
            .to_string();
        self.native.ledger.record_event(&self.native.key,&format!("{}:uncertain",self.id),"model_response_unconfirmed",
            json!({"request_id":self.id,"stage":stage,"provider_error_digest":sum,"actual_usage":null}))?;
        self.recorded = true;
        Ok(())
    }

    pub fn finish(
        mut self,
        message: &impl Serialize,
        usage: Option<&TokenUsage>,
        pin: Option<mmdb::context::RecordPin>,
    ) -> Result<()> {
        self.native.ledger.record_model_response(
            &self.native.key,
            &format!("{}:result", self.id),
            &self.id,
            &hash_json(message)?,
            pin.as_ref(),
            usage,
        )?;
        self.recorded = true;
        Ok(())
    }
}

pub(super) enum StreamFailure {
    Provider(&'static str, rig_core::completion::CompletionError),
    Stopped(ControlledStop),
    Persistence(anyhow::Error),
}

pub(super) async fn stream_response<M: CompletionModel>(
    model: &M,
    params: &AgentRunParams,
    request: rig_core::completion::CompletionRequest,
    mut observation: Option<&mut crate::runtime::context::working::DispatchObservation>,
    draft: bool,
) -> std::result::Result<
    (
        rig_core::streaming::StreamingCompletionResponse<M::StreamingResponse>,
        bool,
    ),
    StreamFailure,
> {
    let mut stream = await_before_deadline(&params.control, &params.aborted, model.stream(request))
        .await
        .map_err(StreamFailure::Stopped)?
        .map_err(|e| StreamFailure::Provider("open", e))?;
    let mut meaningful = false;
    loop {
        if let Some(stop) = params
            .control
            .external_stop(params.aborted.load(Ordering::SeqCst))
        {
            return Err(StreamFailure::Stopped(stop));
        }
        let Some(item) = await_before_deadline(&params.control, &params.aborted, stream.next())
            .await
            .map_err(StreamFailure::Stopped)?
        else {
            break;
        };
        let item = item.map_err(|e| StreamFailure::Provider("stream", e))?;
        if matches!(&item,StreamedAssistantContent::Text(t) if !t.text.is_empty())
            || matches!(&item,StreamedAssistantContent::ReasoningDelta{reasoning,..} if !reasoning.is_empty())
            || matches!(
                &item,
                StreamedAssistantContent::ToolCall { .. }
                    | StreamedAssistantContent::ToolCallDelta { .. }
            )
        {
            if let Some(o) = observation.as_deref_mut() {
                o.mark_first_token();
            }
        }
        let event = match item {
            StreamedAssistantContent::Text(t) => {
                meaningful |= !t.text.is_empty();
                Some(AgentEvent::TextDelta { delta: t.text })
            }
            StreamedAssistantContent::ReasoningDelta { reasoning, .. } => {
                Some(AgentEvent::Reasoning { delta: reasoning })
            }
            StreamedAssistantContent::ToolCall { .. } => {
                meaningful = true;
                None
            }
            _ => None,
        };
        if let Some(event) = event {
            params.replay_guard.store(true, Ordering::SeqCst);
            if let Some(ctx) = params.context.as_ref().filter(|_| draft) {
                ctx.stream_draft(event.clone())
                    .await
                    .map_err(StreamFailure::Persistence)?;
                let _ = params.events.send(event);
            } else {
                emit(params, event)
                    .await
                    .map_err(StreamFailure::Persistence)?;
            }
        }
    }
    Ok((stream, meaningful))
}

impl Drop for ModelRequest {
    fn drop(&mut self) {
        if !self.recorded {
            // Never dispatch as part of error cleanup. A missing definitive
            // response (or failed receipt write) remains separately visible.
            if let Err(error) = self.native.ledger.record_event(
                &self.native.key,
                &format!("{}:uncertain", self.id),
                "model_response_unconfirmed",
                json!({"request_id":self.id}),
            ) {
                tracing::warn!(request=%self.id,%error,"could not record model observation");
            }
        }
    }
}
