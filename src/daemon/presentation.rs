//! Bounded wire projections. Originals and execution outcomes are never edited.
use super::*;
use crate::daemon::protocol::{
    MAX_RUNTIME_EVENT_BYTES, MAX_SESSION_PAGE_BYTES, MAX_TRANSPORT_FIELD_BYTES,
};
use crate::runtime::conversation::{
    ConversationEvent, ConversationItemContent, ConversationItemRecord, ConversationTurnRecord,
};
use std::io::Write;

const MAX_PAGE_ITEMS: usize = 64;

struct LimitedJson {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}
impl Write for LimitedJson {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(std::io::Error::other("transport JSON limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn limited_json(value: &impl Serialize, limit: usize) -> anyhow::Result<Option<Vec<u8>>> {
    let mut writer = LimitedJson {
        bytes: Vec::new(),
        limit,
        exceeded: false,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if writer.exceeded {
        return Ok(None);
    }
    result?;
    Ok(Some(writer.bytes))
}

pub(super) fn prefix(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub(super) fn text_chunks(mut text: &str) -> impl Iterator<Item = &str> {
    // Empty deltas are real data events, too.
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
    if matches!(limited_json(value, MAX_TRANSPORT_FIELD_BYTES), Ok(Some(_))) {
        return value.clone();
    }
    json!({"preview": true, "original": source,
        "message": "Preview. Read original with /source using the listed sequence, or the source pin."})
}

fn item_preview(item: &ConversationItemRecord, session: &str, run: &str) -> ConversationItemRecord {
    let source = history_source(session, run, item.source.as_ref());
    let content = match &item.content {
        ConversationItemContent::UserMessage { text } => ConversationItemContent::UserMessage {
            text: preview_text(text, &source),
        },
        ConversationItemContent::AssistantMessage { text } => {
            ConversationItemContent::AssistantMessage {
                text: preview_text(text, &source),
            }
        }
        ConversationItemContent::Reasoning { text } => ConversationItemContent::Reasoning {
            text: preview_text(text, &source),
        },
        ConversationItemContent::ToolCall {
            tool_call_id,
            tool_name,
            category,
            summary,
        } => ConversationItemContent::ToolCall {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            category: *category,
            summary: preview_text(summary, &source),
        },
        ConversationItemContent::Command {
            command,
            output,
            exit_code,
        } => ConversationItemContent::Command {
            command: preview_text(command, &source),
            output: preview_text(output, &source),
            exit_code: *exit_code,
        },
        ConversationItemContent::Workflow { name, output } => ConversationItemContent::Workflow {
            name: preview_text(name, &source),
            output: preview_value(output, &source),
        },
        ConversationItemContent::Notice { level, text } => ConversationItemContent::Notice {
            level: *level,
            text: preview_text(text, &source),
        },
    };
    ConversationItemRecord {
        source: item.source.clone(),
        item_id: item.item_id.clone(),
        sequence: item.sequence,
        revision: item.revision,
        status: item.status,
        started_at_ts: item.started_at_ts,
        completed_at_ts: item.completed_at_ts,
        content,
    }
}

fn turn_header(turn: &ConversationTurnRecord) -> ConversationTurnRecord {
    ConversationTurnRecord {
        schema_version: turn.schema_version,
        session_id: turn.session_id.clone(),
        run_id: turn.run_id.clone(),
        run_kind: turn.run_kind,
        status: turn.status,
        disposition: turn.disposition,
        started_at_ts: turn.started_at_ts,
        completed_at_ts: turn.completed_at_ts,
        error: turn
            .error
            .as_ref()
            .map(|text| preview_text(text, &history_source(&turn.session_id, &turn.run_id, None))),
        items: Vec::new(),
    }
}

#[derive(Debug)]
pub(super) struct StaleSessionCursor;
impl std::fmt::Display for StaleSessionCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session cursor is stale")
    }
}
impl std::error::Error for StaleSessionCursor {}

struct SnapshotHash(blake3::Hasher);
impl Write for SnapshotHash {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn session_page(
    session_id: String,
    turns: &[ConversationTurnRecord],
    tools: Vec<crate::agent::types::AgentTool>,
    cursor: Option<&str>,
) -> anyhow::Result<SessionSnapshot> {
    // Hash through a writer: checking consistency must not serialize the entire
    // history into another potentially huge allocation.
    let mut hash = SnapshotHash(blake3::Hasher::new());
    serde_json::to_writer(&mut hash, &tools)?;
    for turn in turns {
        serde_json::to_writer(
            &mut hash,
            &(
                &turn.session_id,
                &turn.run_id,
                turn.schema_version,
                turn.run_kind,
                turn.status,
                turn.disposition,
                &turn.error,
                turn.items.len(),
            ),
        )?;
        for item in &turn.items {
            // Replay currently regenerates item wall-clock timestamps. Identity,
            // revision, source and content are the stable view contract.
            serde_json::to_writer(
                &mut hash,
                &(
                    &item.item_id,
                    item.sequence,
                    item.revision,
                    item.status,
                    &item.source,
                    &item.content,
                ),
            )?;
        }
    }
    let digest = hash.0.finalize().to_hex().to_string();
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
    anyhow::ensure!(turn_index <= turns.len(), "invalid session cursor position");
    anyhow::ensure!(
        turns
            .get(turn_index)
            .map_or(item_index == 0, |turn| item_index < turn.items.len().max(1)),
        "invalid item cursor position"
    );
    let mut page = SessionSnapshot {
        session_id,
        conversations: Vec::new(),
        tools: if cursor.is_none() { tools } else { Vec::new() },
        next_cursor: None,
    };
    // Leave space for the cursor even when the page ends exactly at the budget.
    let budget = MAX_SESSION_PAGE_BYTES - 512;
    anyhow::ensure!(
        limited_json(&page, budget)?.is_some(),
        "tool catalog exceeds session page budget"
    );
    let mut count = 0;
    while let Some(turn) = turns.get(turn_index) {
        let mut fragment = turn_header(turn);
        while item_index < turn.items.len() && count < MAX_PAGE_ITEMS {
            let item = item_preview(&turn.items[item_index], &turn.session_id, &turn.run_id);
            fragment.items.push(item);
            page.conversations.push(fragment);
            let fits = limited_json(&page, budget)?.is_some();
            fragment = page.conversations.pop().expect("candidate fragment");
            if !fits {
                fragment.items.pop();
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
            count += 1;
            item_index += 1;
        }
        let completed = item_index == turn.items.len();
        if !fragment.items.is_empty() || turn.items.is_empty() {
            page.conversations.push(fragment);
            // Empty turns count as rows and also consume the page budget.
            if turn.items.is_empty() {
                count += 1;
                anyhow::ensure!(
                    limited_json(&page, budget)?.is_some(),
                    "empty turn metadata exceeds session page budget"
                );
            }
        }
        if completed {
            turn_index += 1;
            item_index = 0;
        }
        if count >= MAX_PAGE_ITEMS {
            if turn_index < turns.len() {
                page.next_cursor = Some(format!("{digest}:{turn_index}:{item_index}"));
            }
            return Ok(page);
        }
    }
    Ok(page)
}

pub(super) fn runtime_event(sequence: u64, mut payload: DaemonEventPayload) -> DaemonEvent {
    if let DaemonEventPayload::Conversation(event) = &mut payload {
        match event {
            ConversationEvent::TurnStarted { turn, .. } => {
                let mut bounded = turn_header(turn);
                for item in &turn.items {
                    bounded
                        .items
                        .push(item_preview(item, &turn.session_id, &turn.run_id));
                    if limited_json(&bounded, MAX_RUNTIME_EVENT_BYTES)
                        .ok()
                        .flatten()
                        .is_none()
                    {
                        return DaemonEvent {
                            sequence,
                            payload: DaemonEventPayload::ResyncRequired,
                        };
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
                // Splitting this delta would repeat its revision and the UI
                // would discard later pieces. Reopen the paged durable view.
                return DaemonEvent {
                    sequence,
                    payload: DaemonEventPayload::ResyncRequired,
                };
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
    if limited_json(&event, MAX_RUNTIME_EVENT_BYTES)
        .ok()
        .flatten()
        .is_some()
    {
        event
    } else {
        DaemonEvent {
            sequence,
            payload: DaemonEventPayload::ResyncRequired,
        }
    }
}

async fn tool_source(
    context: Option<&crate::runtime::context::ContextCoordinator>,
    session: &str,
    call_id: &str,
    result: bool,
) -> Value {
    let Some(context) = context else {
        return history_source(session, "", None);
    };
    let session_owned = session.to_owned();
    let id = call_id.to_owned();
    let headers = context
        .call(
            context.access(None, mmdb::native_memory::Actor::System),
            move |store| store.tool_history(&session_owned, &id),
        )
        .await;
    if let Ok((call, output)) = headers {
        if let Some(header) = if result { output } else { call } {
            if context.read_payload(header.pin.clone(), 0, 1).await.is_ok() {
                return json!({"session":session, "sequence":header.history.map(|h|h.sequence), "pin":header.pin,
                    "originalBytes":header.payload.bytes, "read":"/source <sequence> [offset] [limit]"});
            }
        }
    }
    json!({"session":session,"toolCallId":call_id,"read":"/history", "availability":"original address unavailable"})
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
            let arguments = if matches!(
                limited_json(arguments, MAX_TRANSPORT_FIELD_BYTES),
                Ok(Some(_))
            ) {
                arguments.clone()
            } else {
                preview_value(
                    arguments,
                    &tool_source(context, session, tool_call_id, false).await,
                )
            };
            Some(json_event(
                "tool_start",
                json!({"tool_name":tool_name,"tool_call_id":tool_call_id,"arguments":arguments,"effect_contract":effect_contract}),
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
                    .is_some_and(|text| text.len() > MAX_TRANSPORT_FIELD_BYTES)
            {
                tool_source(context, session, tool_call_id, true).await
            } else {
                Value::Null
            };
            let result = if result.len() > MAX_TRANSPORT_FIELD_BYTES {
                json!({"preview":prefix(result, MAX_TRANSPORT_FIELD_BYTES),"original":source,"readOriginal":"/source <sequence> [offset] [limit]"}).to_string()
            } else {
                result.clone()
            };
            let error = error
                .as_deref()
                .map(sanitize_error_str)
                .map(|text| preview_text(&text, &source));
            Some(json_event(
                "tool_end",
                json!({"tool_name":tool_name,"tool_call_id":tool_call_id,"result":result,"success":success,"outcome":outcome,"error":error}),
            ))
        }
        _ => None,
    }
}
