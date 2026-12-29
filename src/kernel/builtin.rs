//! A supervised turn worker. All mutations (including model reservations)
//! go back through the tree. Only completed model items enter the prompt.
use super::{
    compaction::{Generation, Job},
    ports::{Invocation, ToolOffer},
    store::Reader,
    tree::{Mailbox, Next},
    Drivers, Error, Result,
};
use futures::{FutureExt, StreamExt};
use miumiu_core::{
    llm::{self, StopReason},
    model::{
        AssistantContent, ModelMessage, ModelRequest, ModelResponse, ModelStreamEvent,
        ModelToolCall, ModelToolDefinition, ReasoningProviderKind, UserContent,
    },
    decide::{args_digest, Completion, Event, PendingCall, Rejection, SessionView, TurnState},
    entry::{
        Ask, Execution, Intent, ModelItem, Outcome, Part, ReasoningKind, ResourceClaim, ToolPolicy,
        Usage,
    },
    permission::exposes,
    render::{Message, RequestPlan},
    session::{CallId, EffectKey, Model, SessionHead, SessionSpec, Turn},
    tool::ApprovalClass,
    EffectClass,
};
use serde_json::Value;
use std::{collections::BTreeMap, ops::ControlFlow, panic::AssertUnwindSafe, sync::Arc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) struct Worker {
    pub turn: Turn,
    pub head: Arc<SessionHead>,
    pub visibility: tokio::sync::watch::Receiver<mmdb::CommitCursor>,
    pub session: SessionSpec,
    pub mailbox: Mailbox,
    pub drivers: Drivers,
    pub reader: Reader,
    pub stop: CancellationToken,
}

impl Worker {
    pub async fn run(self) {
        let mut usage = None;
        let outcome = match self.run_steps(&mut usage).await {
            Ok(outcome) => outcome,
            Err(Error::Stopped) if self.reader.supervisor.root.is_cancelled() => return,
            Err(Error::Stopped) => Outcome::Cancelled,
            Err(error) => Outcome::Failed(error.to_string()),
        };
        if let Err(error) = self
            .mailbox
            .report(self.turn, Event::Finish(outcome, usage.unwrap_or_default()))
            .await
        {
            if !self.reader.supervisor.root.is_cancelled() {
                tracing::error!(%error, "turn could not settle");
                self.reader.supervisor.root.cancel();
            }
        }
    }

    async fn run_steps(&self, usage: &mut Option<Usage>) -> Result<Outcome> {
        if self.session.disclose_memory {
            self.mailbox.memory_delta(self.turn).await?;
        }
        loop {
            let visibility = *self.visibility.borrow();
            let plan = match self.mailbox.generate(self.turn, true).await? {
                Generation::Reply(plan) => plan,
                Generation::Summarize(job) => {
                    self.maintain(job, usage).await?;
                    let Generation::Reply(plan) = self.mailbox.generate(self.turn, false).await?
                    else {
                        return Err(Rejection::InvalidCompaction.into());
                    };
                    plan
                }
            };
            let mut request = model_request(plan, &self.head.spec().model, &self.reader).await?;
            // Media loading can yield after rendering. Recheck a racing purge
            // before handing a prepared request to the provider.
            if self.head.record().owner_card.is_some() && visibility != *self.visibility.borrow() {
                let id = self.session.id;
                let head = self.reader.read(move |db| db.head(id)?.ok_or(Error::NotFound)).await?;
                request.system = Some(head.system());
            }
            let response = tokio::select! {
                biased;
                _ = self.stop.cancelled() => return Err(Error::Stopped),
                response = AssertUnwindSafe(self.stream(request)).catch_unwind() =>
                    response.map_err(|_| anyhow::anyhow!("model panicked"))??,
            };
            let reason = response.stop_reason.clone();
            let answered = response.content.iter().any(
                |item| matches!(item, AssistantContent::Text { text } if !text.trim().is_empty()),
            );
            let (event, calls, spent) = model_event(response);
            self.mailbox.report(self.turn, event).await?;
            *usage = Some(usage.map_or(spent, |prior| add(prior, spent)));
            match reason {
                StopReason::Stop if calls.is_empty() && answered => return Ok(Outcome::Completed),
                StopReason::Stop if calls.is_empty() => {
                    return Ok(Outcome::Failed(
                        "model returned no answer or tool calls".into(),
                    ));
                }
                StopReason::ToolCalls if !calls.is_empty() => {}
                _ => return Err(anyhow::anyhow!("model stopped: {reason}").into()),
            }
            // Serial dispatch is also the publication order. No generation
            // can overtake a missing outcome, even on a preflight refusal.
            for call in calls {
                if let ControlFlow::Break(outcome) = self.tool(call, usage).await? {
                    return Ok(outcome);
                }
            }
        }
    }

    async fn maintain(&self, job: Job, usage: &mut Option<Usage>) -> Result<()> {
        let mut request = model_request(job.request, &self.head.spec().model, &self.reader).await?;
        request.max_tokens = Some(job.max_tokens as u64);
        request.cache_scope = None;
        let response = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err(Error::Stopped),
            response = AssertUnwindSafe(self.drivers.model.complete(request)).catch_unwind() => response,
        };
        let (proposal, spent) = match response {
            Ok(Ok(response)) => {
                let summary = job.anchor.propose(&response);
                (summary, model_usage(&response))
            }
            _ => (None, Usage::default()),
        };
        self.mailbox
            .report(self.turn, Event::Maintenance(spent))
            .await?;
        *usage = Some(usage.map_or(spent, |prior| add(prior, spent)));
        if let Some(proposal) = proposal {
            match self
                .mailbox
                .report(self.turn, Event::Compact(proposal))
                .await
            {
                Ok(()) | Err(Error::Rejected(Rejection::InvalidCompaction)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    async fn stream(&self, request: ModelRequest) -> anyhow::Result<ModelResponse> {
        let mut stream = self.drivers.model.stream(request).await?;
        let mut draft = String::new();
        let mut last = None;
        while let Some(event) = stream.next().await {
            match event? {
                ModelStreamEvent::Completed(response) => return Ok(response),
                ModelStreamEvent::TextDelta(text) => {
                    draft.push_str(&text);
                    let now = self.drivers.clock.now_ms();
                    if last.is_none_or(|prev| now.saturating_sub(prev) >= 1000) {
                        self.mailbox
                            .report(self.turn, Event::Draft(draft.clone()))
                            .await?;
                        last = Some(now);
                    }
                }
                ModelStreamEvent::ToolCall(_)
                | ModelStreamEvent::ToolCallDelta
                | ModelStreamEvent::ReasoningDelta(_) => {}
            }
        }
        anyhow::bail!("model stream ended without a completed response")
    }

    async fn tool(&self, call: CallId, usage: &mut Option<Usage>) -> Result<ControlFlow<Outcome>> {
        let (attempt, completion) = loop {
            match self.mailbox.dispatch(self.turn, call).await {
                Ok(Next::Declined(reason)) => {
                    let message = match reason {
                        None => "the owner declined this tool call".into(),
                        Some(reason) => format!("the owner declined this tool call: {reason}"),
                    };
                    break (0, Completion::Err(message));
                }
                Ok(Next::Refused(reason)) => break (0, Completion::Err(reason.into())),
                Ok(Next::Recorded) => return Ok(ControlFlow::Continue(())),
                Ok(Next::Invoke(dispatch)) => {
                    break (dispatch.intent.attempt, self.invoke(dispatch).await)
                }
                Ok(Next::Child(result)) => {
                    // Stay joined through cancellation. ChildEnd is already
                    // durable in the same transaction as its TurnEnd.
                    let spent = result.await.map_err(|_| Error::Stopped)?;
                    *usage = Some(usage.map_or(spent, |prior| add(prior, spent)));
                    if self.stop.is_cancelled() {
                        return Err(Error::Stopped);
                    }
                    return Ok(ControlFlow::Continue(()));
                }
                Ok(Next::Waiting(verdict)) => {
                    tokio::select! {
                        biased;
                        _ = self.stop.cancelled() => return Err(Error::Stopped),
                        verdict = verdict => verdict.map_err(|_| Error::Stopped)?,
                    }
                }
                Err(Error::Rejected(Rejection::Denied)) => {
                    break (0, Completion::Err("tool dispatch not authorized".into()))
                }
                Err(error) => return Err(error),
            }
        };
        let next = match &completion {
            Completion::EffectUnknown => ControlFlow::Break(Outcome::Interrupted),
            _ => ControlFlow::Continue(()),
        };
        self.mailbox
            .report(
                self.turn,
                Event::Tool {
                    call,
                    attempt,
                    completion,
                },
            )
            .await?;
        Ok(next)
    }

    async fn invoke(&self, dispatch: Dispatch) -> Completion {
        let spec = &self.session;
        let intent = &dispatch.intent;
        if self.stop.is_cancelled()
            || dispatch
                .deadline
                .is_some_and(|end| self.drivers.clock.now_ms() >= end)
        {
            return Completion::Interrupted;
        }
        // A host may rotate or revoke its live binding while the writer
        // syncs. A stale permit can settle, but it must never run.
        match offer(&self.head, spec, &self.drivers, &intent.policy.tool) {
            Ok(tool)
                if tool.revision == intent.policy.revision
                    && tool.execution == intent.policy.execution
                    && tool.effect == dispatch.effect => {}
            Ok(_) | Err(_) => {
                return Completion::Err("tool binding changed before dispatch".into())
            }
        }
        let call = Invocation {
            session: spec,
            intent,
            arguments: &dispatch.arguments,
        };
        let invoke = self.drivers.tools.invoke(call, self.stop.clone());
        match AssertUnwindSafe(invoke).catch_unwind().await {
            Ok(completion) => completion,
            Err(_) if intent.claim.is_some() => Completion::EffectUnknown,
            Err(_) => Completion::Err("tool panicked".into()),
        }
    }
}

pub(super) struct Dispatch {
    pub intent: Intent,
    pub arguments: Value,
    pub effect: miumiu_core::tool::ToolEffectContract,
    pub deadline: Option<u64>,
}

impl Dispatch {
    pub fn check(&self, view: &SessionView, drivers: &Drivers) -> Result<()> {
        let active = view.active().ok_or(Rejection::NotRunning)?;
        let held = self
            .intent
            .claim
            .as_ref()
            .is_none_or(|claim| active.claims.contains(claim));
        let gated = view
            .gates
            .values()
            .any(|gate| gate.answer.is_none() && !matches!(gate.ask, Ask::ConfirmEffect { .. }));
        if !held
            || gated
            || active.state != TurnState::Running
            || !matches!(active.pending.front(), Some(PendingCall::InFlight(i)) if i == &self.intent)
            || active
                .budget
                .deadline_ms
                .is_some_and(|d| drivers.clock.now_ms() >= d)
        {
            return Err(Rejection::NotRunning.into());
        }
        Ok(())
    }
}

pub(super) fn offer(
    head: &SessionHead,
    spec: &SessionSpec,
    drivers: &Drivers,
    name: &str,
) -> Result<ToolOffer> {
    let offered = drivers
        .tools
        .snapshot(spec)?
        .into_iter()
        .find(|tool| tool.definition.name == name && head.tools().contains(&tool.definition))
        .ok_or(Rejection::Denied)?;
    if !exposes(&offered.effect, &spec.mode_ceiling) {
        return Err(Rejection::Denied.into());
    }
    Ok(offered)
}

pub(super) fn authorize(
    spec: &SessionSpec,
    root_profile: &str,
    tool: ToolOffer,
    call: CallId,
    name: &str,
    arguments: &Value,
) -> Result<Intent> {
    let effect = tool.effect.effect_class;
    let claim = match (tool.execution, effect) {
        _ if tool.effect.approval == ApprovalClass::Child => None,
        (Execution::Builtin | Execution::Memory, EffectClass::Pure | EffectClass::ReadOnly) => None,
        (Execution::Builtin, _) if tool.effect.approval == ApprovalClass::WorkspaceEdit => {
            Some(ResourceClaim::Workspace(spec.cwd.clone()))
        }
        _ => Some(ResourceClaim::Unknown),
    };
    // Consent belongs to the root. Removing delegation from the child's
    // capabilities does not change the subject of an otherwise identical call.
    let authority = serde_json::to_vec(&(
        spec.mode_ceiling,
        root_profile,
        spec.epoch,
        &spec.agent,
        tool.effect,
    ))
    .map_err(anyhow::Error::from)?;
    Ok(Intent {
        call,
        attempt: 1,
        effect,
        key: Some(EffectKey(Uuid::now_v7())),
        claim,
        policy: ToolPolicy {
            execution: tool.execution,
            tool: name.into(),
            args_digest: args_digest(arguments),
            target: spec.cwd.to_string_lossy().into_owned(),
            revision: tool.revision,
            boundary: *blake3::hash(&authority).as_bytes(),
            permitted: true,
            receiver_guarantee: None,
        },
    })
}

fn add(a: Usage, b: Usage) -> Usage {
    let sum = |a: Option<u64>, b: Option<u64>| a?.checked_add(b?);
    Usage {
        input_tokens: sum(a.input_tokens, b.input_tokens),
        output_tokens: sum(a.output_tokens, b.output_tokens),
        total_tokens: sum(a.total_tokens, b.total_tokens),
        cached_input_tokens: sum(a.cached_input_tokens, b.cached_input_tokens),
        cache_write_tokens: sum(a.cache_write_tokens, b.cache_write_tokens),
        reasoning_tokens: sum(a.reasoning_tokens, b.reasoning_tokens),
    }
}

fn model_usage(response: &ModelResponse) -> Usage {
    response
        .usage
        .as_ref()
        .map(|u| Usage {
            input_tokens: Some(u.input_tokens),
            output_tokens: Some(u.output_tokens),
            total_tokens: Some(u.total_tokens),
            cached_input_tokens: u.cached_input_tokens,
            cache_write_tokens: u.cache_write_tokens,
            reasoning_tokens: u.reasoning_tokens,
        })
        .unwrap_or_default()
}

fn model_event(response: ModelResponse) -> (Event, Vec<CallId>, Usage) {
    let usage = model_usage(&response);
    let mut calls = Vec::new();
    let items = response
        .content
        .into_iter()
        .map(|item| match item {
            AssistantContent::Text { text } => ModelItem::Text(text),
            AssistantContent::Reasoning {
                id,
                summary,
                text,
                signature,
                encrypted,
                provider_kind,
            } => ModelItem::Reasoning {
                id,
                summary,
                text,
                signature,
                encrypted,
                kind: provider_kind.map(|kind| match kind {
                    ReasoningProviderKind::AnthropicThinking => ReasoningKind::AnthropicThinking,
                    ReasoningProviderKind::AnthropicRedacted => ReasoningKind::AnthropicRedacted,
                    ReasoningProviderKind::OpenAiResponses => ReasoningKind::OpenAiResponses,
                }),
            },
            AssistantContent::ToolCall(tool) => {
                let call = CallId(Uuid::now_v7());
                calls.push(call);
                ModelItem::ToolCall {
                    call,
                    id: tool.id,
                    call_id: tool.call_id,
                    name: tool.name,
                    arguments: tool.arguments,
                }
            }
        })
        .collect();
    (
        Event::Model {
            id: response.message_id,
            items,
            usage,
        },
        calls,
        usage,
    )
}

/// The sole RequestPlan -> ModelRequest boundary. Preserve provider IDs,
/// signed reasoning and message order verbatim. Never rewrite the system.
async fn model_request(plan: RequestPlan, model: &Model, reader: &Reader) -> Result<ModelRequest> {
    let mut ids = BTreeMap::new();
    let mut messages = Vec::with_capacity(plan.messages.len());
    for message in plan.messages {
        messages.push(match message {
            Message::Input { parts, .. } => {
                let mut content = Vec::with_capacity(parts.len());
                for part in parts {
                    content.push(user_part(part, reader).await?);
                }
                ModelMessage::User { content }
            }
            Message::Context { text, .. }
            | Message::Answer(text)
            | Message::Summary {
                text,
                provider_item: None,
            } => ModelMessage::user(text),
            Message::Summary {
                provider_item: Some(_),
                ..
            } => return Err(anyhow::anyhow!("unsupported opaque provider item").into()),
            Message::Assistant { id, items } => {
                let content = items
                    .into_iter()
                    .map(|item| assistant(item, &mut ids))
                    .collect();
                ModelMessage::Assistant { id, content }
            }
            Message::Tool {
                call,
                text,
                is_error,
            } => {
                let (id, call_id) = ids.remove(&call).ok_or(Rejection::CallMismatch)?;
                ModelMessage::User {
                    content: vec![UserContent::tool_result(id, call_id, text, is_error)],
                }
            }
        });
    }
    let tools = plan
        .tools
        .into_iter()
        .map(|t| ModelToolDefinition {
            name: t.name,
            description: t.description,
            parameters: t.parameters,
        })
        .collect();
    Ok(ModelRequest {
        cache_scope: Some(plan.cache_scope),
        history_len: plan.history_len,
        system: Some(plan.system),
        model: model.id.clone(),
        messages,
        tools,
        max_tokens: None,
        temperature: None,
        model_output_limit: None,
        supports_reasoning: model.reasoning_effort.is_some(),
        reasoning_effort: model.reasoning_effort,
    })
}

async fn user_part(part: Part, reader: &Reader) -> Result<UserContent> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    match part {
        Part::Text(text) => Ok(UserContent::Text { text }),
        Part::Media { mime, blob } => {
            let bytes = reader
                .read(move |db| Ok(db.blob(blob)?.ok_or(mmdb::StoreError::MissingBlob)?))
                .await?;
            Ok(UserContent::Image {
                source: llm::ImageSource::Base64 {
                    mime_type: mime,
                    data: STANDARD.encode(bytes),
                },
            })
        }
    }
}

fn assistant(
    item: ModelItem,
    ids: &mut BTreeMap<CallId, (String, Option<String>)>,
) -> AssistantContent {
    match item {
        ModelItem::Text(text) => AssistantContent::Text { text },
        ModelItem::ToolCall {
            call,
            id,
            call_id,
            name,
            arguments,
        } => {
            ids.insert(call, (id.clone(), call_id.clone()));
            AssistantContent::ToolCall(ModelToolCall {
                id,
                call_id,
                name,
                arguments,
            })
        }
        ModelItem::Reasoning {
            kind,
            id,
            summary,
            text,
            signature,
            encrypted,
        } => AssistantContent::Reasoning {
            id,
            summary,
            text,
            signature,
            encrypted,
            provider_kind: kind.map(|kind| match kind {
                ReasoningKind::AnthropicThinking => ReasoningProviderKind::AnthropicThinking,
                ReasoningKind::AnthropicRedacted => ReasoningProviderKind::AnthropicRedacted,
                ReasoningKind::OpenAiResponses => ReasoningProviderKind::OpenAiResponses,
            }),
        },
    }
}
