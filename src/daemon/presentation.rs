//! Bounded wire projections. Originals and execution outcomes are never edited.
use super::*;
use crate::daemon::protocol::{
    MAX_RUNTIME_EVENT_BYTES, MAX_SESSION_PAGE_BYTES, MAX_TRANSPORT_FIELD_BYTES,
};
use crate::runtime::conversation::{
    ConversationEvent, ConversationItemContent, ConversationItemRecord, ConversationTurnRecord,
};

const MAX_PAGE_ITEMS: usize = 64;

fn fits_json(value: &impl Serialize, limit: usize) -> anyhow::Result<bool> {
    Ok(serde_json::to_vec(value)?.len() <= limit)
}

pub(super) fn prefix(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn text_chunks(mut text: &str) -> impl Iterator<Item = &str> {
    let mut first = true;
    std::iter::from_fn(move || {
        if text.is_empty() && !first {
            return None;
        }
        first = false;
        let part = prefix(text, MAX_TRANSPORT_FIELD_BYTES);
        text = &text[part.len()..];
        Some(part)
    })
}

fn history_source(session: &str, run: &str, source: Option<&mmdb::context::RecordPin>) -> Value {
    json!({
        "session": session, "run": run, "pin": source,
        "read": source.map(|pin| crate::runtime::context::ContextReadRequest::Read {
            pin: pin.clone(), offset: 0, limit: 65536,
        }),
        "history": crate::runtime::context::ContextReadRequest::History {
            session: session.into(), after: 0, limit: 100,
        },
    })
}

fn preview_text(text: &str, source: &Value) -> String {
    if text.len() <= MAX_TRANSPORT_FIELD_BYTES {
        return text.to_owned();
    }
    let read = source["sequence"]
        .as_u64()
        .map(|sequence| format!("/source {sequence}"))
        .unwrap_or_else(|| {
            format!(
                "/source; find the source in /history for run {}",
                source["run"].as_str().unwrap_or("this run")
            )
        });
    format!(
        "{}\n[Preview of {} bytes. Read original with {}.]",
        prefix(text, MAX_TRANSPORT_FIELD_BYTES),
        text.len(),
        read
    )
}

fn preview_value(value: &Value, source: &Value) -> Value {
    if fits_json(value, MAX_TRANSPORT_FIELD_BYTES).unwrap_or(false) {
        return value.clone();
    }
    json!({
        "preview": true,
        "original": source,
        "message": "Preview. Read original with /source using the listed sequence, or the source pin."
    })
}

fn item_preview(item: &ConversationItemRecord, session: &str, run: &str) -> ConversationItemRecord {
    let source = history_source(session, run, item.source.as_ref());
    let mut cloned = item.clone();
    match &mut cloned.content {
        ConversationItemContent::UserMessage { text, .. }
        | ConversationItemContent::AssistantMessage { text }
        | ConversationItemContent::Reasoning { text }
        | ConversationItemContent::Notice { text, .. } => *text = preview_text(text, &source),
        ConversationItemContent::ToolCall { summary, .. } => *summary = preview_text(summary, &source),
        ConversationItemContent::Command { command, output, .. } => {
            *command = preview_text(command, &source);
            *output = preview_text(output, &source);
        }
        ConversationItemContent::Workflow { name, output } => {
            *name = preview_text(name, &source);
            *output = preview_value(output, &source);
        }
    }
    cloned
}

fn turn_header(turn: &ConversationTurnRecord) -> ConversationTurnRecord {
    let mut header = turn.clone();
    header.error = header
        .error
        .as_ref()
        .map(|text| preview_text(text, &history_source(&turn.session_id, &turn.run_id, None)));
    header.items = Vec::new();
    header
}

#[derive(Debug)]
pub(super) struct StaleSessionCursor;
impl std::fmt::Display for StaleSessionCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session cursor is stale")
    }
}
impl std::error::Error for StaleSessionCursor {}

pub(super) async fn session_page(
    session_id: String,
    context: &crate::runtime::context::ContextCoordinator,
    tools: Vec<crate::agent::types::AgentTool>,
    cursor: Option<&str>,
) -> anyhow::Result<SessionSnapshot> {
    let reader = context.session_reader(&session_id).await?;
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(&mut hasher, &(reader.token()?, &tools))?;
    let page = async {
        let digest = hasher.finalize().to_hex().to_string();
        let (mut turn_index, mut item_index) = if let Some(cursor) = cursor {
            anyhow::ensure!(cursor.len() <= 128, "invalid session cursor");
            let parts: Vec<_> = cursor.split(':').collect();
            anyhow::ensure!(parts.len() == 3, "invalid session cursor");
            if parts[0] != digest {
                return Err(StaleSessionCursor.into());
            }
            (parts[1].parse::<usize>()?, parts[2].parse::<usize>()?)
        } else {
            (0, 0)
        };
        anyhow::ensure!(
            turn_index <= reader.len() && (turn_index < reader.len() || item_index == 0),
            "invalid session cursor position"
        );
        let mut page = SessionSnapshot {
            session_id,
            conversations: Vec::new(),
            tools: if cursor.is_none() { tools } else { Vec::new() },
            next_cursor: None,
        };
        let budget = MAX_SESSION_PAGE_BYTES - 512;
        let mut used_bytes = serde_json::to_vec(&page)?.len();
        anyhow::ensure!(used_bytes <= budget, "tool catalog exceeds session page budget");
        let mut count = 0;
        while turn_index < reader.len() {
            let turn = reader.turn(turn_index).await?;
            anyhow::ensure!(
                item_index < turn.items.len().max(1),
                "invalid item cursor position"
            );
            let mut fragment = turn_header(&turn);
            let header_bytes = serde_json::to_vec(&fragment)?.len() + 1;
            let mut fragment_bytes = 0usize;
            while item_index < turn.items.len() && count < MAX_PAGE_ITEMS {
                let item = item_preview(&turn.items[item_index], &turn.session_id, &turn.run_id);
                let item_bytes = serde_json::to_vec(&item)?.len() + 1;
                let extra = if fragment.items.is_empty() {
                    header_bytes + item_bytes
                } else {
                    item_bytes
                };
                if used_bytes + fragment_bytes + extra > budget {
                    anyhow::ensure!(
                        count > 0 || !page.tools.is_empty(),
                        "one conversation item exceeds session page budget"
                    );
                    if !fragment.items.is_empty() {
                        page.conversations.push(fragment);
                    }
                    page.next_cursor = Some(format!("{digest}:{turn_index}:{item_index}"));
                    return Ok(page);
                }
                fragment.items.push(item);
                fragment_bytes += extra;
                count += 1;
                item_index += 1;
            }
            if !fragment.items.is_empty() || turn.items.is_empty() {
                if turn.items.is_empty() {
                    anyhow::ensure!(
                        used_bytes + header_bytes <= budget,
                        "empty turn metadata exceeds session page budget"
                    );
                    fragment_bytes = header_bytes;
                    count += 1;
                }
                used_bytes += fragment_bytes;
                page.conversations.push(fragment);
            }
            if item_index == turn.items.len() {
                turn_index += 1;
                item_index = 0;
            }
            if count >= MAX_PAGE_ITEMS {
                if turn_index < reader.len() {
                    page.next_cursor = Some(format!("{digest}:{turn_index}:{item_index}"));
                }
                return Ok(page);
            }
        }
        Ok(page)
    }
    .await;
    if !reader.current().await? {
        return Err(StaleSessionCursor.into());
    }
    page
}

pub(super) fn runtime_event(sequence: u64, mut payload: DaemonEventPayload) -> DaemonEvent {
    let resync = || DaemonEvent {
        sequence,
        payload: DaemonEventPayload::ResyncRequired,
    };
    if let DaemonEventPayload::Conversation(event) = &mut payload {
        match event {
            ConversationEvent::TurnStarted { turn, .. } => {
                let mut bounded = turn_header(turn);
                for item in &turn.items {
                    bounded
                        .items
                        .push(item_preview(item, &turn.session_id, &turn.run_id));
                    if !fits_json(&bounded, MAX_RUNTIME_EVENT_BYTES).unwrap_or(false) {
                        return resync();
                    }
                }
                *turn = bounded;
            }
            ConversationEvent::ItemStarted {
                session_id,
                run_id,
                item,
            }
            | ConversationEvent::ItemCompleted {
                session_id,
                run_id,
                item,
            } => *item = item_preview(item, session_id, run_id),
            ConversationEvent::ItemDelta { delta, .. }
                if delta.len() > MAX_TRANSPORT_FIELD_BYTES =>
            {
                return resync();
            }
            ConversationEvent::TurnCompleted {
                session_id,
                run_id,
                error: Some(error),
                ..
            } => {
                *error = preview_text(error, &history_source(session_id, run_id, None));
            }
            _ => {}
        }
    }
    let event = DaemonEvent { sequence, payload };
    if fits_json(&event, MAX_RUNTIME_EVENT_BYTES).unwrap_or(false) {
        event
    } else {
        resync()
    }
}

async fn tool_source(
    context: Option<&crate::runtime::context::ContextCoordinator>,
    session: &str,
    call_id: &str,
    result: bool,
) -> Value {
    if let Some(context) = context {
        let session_owned = session.to_owned();
        let id = call_id.to_owned();
        if let Ok((call, output)) = context
            .call(
                context.access(None, mmdb::native_memory::Actor::System),
                move |store| store.tool_history(&session_owned, &id),
            )
            .await
        {
            if let Some(header) = if result { output } else { call } {
                if context.read_payload(header.pin.clone(), 0, 1).await.is_ok() {
                    return json!({
                        "session": session, "sequence": header.history.map(|h| h.sequence),
                        "pin": header.pin, "originalBytes": header.payload.bytes,
                        "read": "/source <sequence> [offset] [limit]"
                    });
                }
            }
        }
    }
    json!({
        "session": session, "toolCallId": call_id, "read": "/history",
        "availability": "original address unavailable"
    })
}

pub(super) async fn tool_event(
    event: &AgentEvent,
    context: Option<&crate::runtime::context::ContextCoordinator>,
    session: &str,
) -> Option<Event> {
    match event {
        AgentEvent::ToolStart {
            tool_name,
            tool_call_id,
            arguments,
            effect_contract,
            ..
        } => {
            let arguments = if fits_json(arguments, MAX_TRANSPORT_FIELD_BYTES).unwrap_or(false) {
                arguments.clone()
            } else {
                preview_value(
                    arguments,
                    &tool_source(context, session, tool_call_id, false).await,
                )
            };
            Some(json_event(
                "tool_start",
                json!({
                    "tool_name": tool_name, "tool_call_id": tool_call_id,
                    "arguments": arguments, "effect_contract": effect_contract
                }),
            ))
        }
        AgentEvent::ToolEnd {
            tool_name,
            tool_call_id,
            result,
            success,
            outcome,
            error,
        } => {
            let source = if result.len() > MAX_TRANSPORT_FIELD_BYTES
                || error
                    .as_ref()
                    .is_some_and(|t| t.len() > MAX_TRANSPORT_FIELD_BYTES)
            {
                tool_source(context, session, tool_call_id, true).await
            } else {
                Value::Null
            };
            let result = if result.len() > MAX_TRANSPORT_FIELD_BYTES {
                json!({
                    "preview": prefix(result, MAX_TRANSPORT_FIELD_BYTES),
                    "original": source,
                    "readOriginal": "/source <sequence> [offset] [limit]"
                })
                .to_string()
            } else {
                result.clone()
            };
            let error = error
                .as_deref()
                .map(sanitize_error_str)
                .map(|text| preview_text(&text, &source));
            Some(json_event(
                "tool_end",
                json!({
                    "tool_name": tool_name, "tool_call_id": tool_call_id,
                    "result": result, "success": success, "outcome": outcome, "error": error
                }),
            ))
        }
        _ => None,
    }
}
