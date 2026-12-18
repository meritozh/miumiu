//! What the memory distiller reads from a chat session's history, and the
//! memories it writes. The history formats stay here: the distiller sees
//! typed records, and writes typed changes as the harness (`Actor::System`).
use super::*;
use crate::runtime::conversation::ConversationDisposition;
use miumiu_contracts::model::{AssistantContent, ModelMessage};
use mmdb::context::{MemoryBody, MemoryClass, MemoryInput, MemoryOrigin, MemoryRecord};
use std::collections::{HashMap, HashSet};

/// The longest text one record gives the distiller; a longer one is cut.
pub(crate) const RECORD_TEXT_BYTES: usize = 8 * 1024;

/// Where a session's history stands past a watermark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DistillActivity {
    /// The session's position: its last record.
    pub position: u64,
    /// The last record that, with every record before it, belongs to a turn
    /// that has closed: how far a window may reach.
    pub settled: u64,
    /// Chat turns that closed after the watermark, up to `settled`.
    pub closed_chat_turns: usize,
    /// When the session's last record was written; `None` without records.
    pub last_record_ms: Option<i64>,
}

/// Who a record the distiller reads speaks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DistillSource {
    /// The owner's own message.
    User,
    /// An answer the assistant gave: context, never a source.
    Assistant,
    /// The result of a tool registered as distillable.
    Tool { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DistillRecord {
    pub pin: RecordPin,
    pub source: DistillSource,
    pub text: String,
}

/// The records past a watermark the distiller reads in one round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DistillWindow {
    /// Every record up to here has been considered, those taken and those
    /// skipped: the watermark once this window's changes are written.
    pub through: u64,
    pub records: Vec<DistillRecord>,
}

/// One change the distiller writes, resolved to records and revisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum DistilledChange {
    Add { class: MemoryClass, text: String, sources: Vec<RecordPin> },
    Update { memory: ContextRef, expected_revision: u64, text: String, sources: Vec<RecordPin> },
    Forget { memory: ContextRef, expected_revision: u64 },
}

/// What became of a distilled change.
#[derive(Debug)]
pub(crate) enum DistilledWrite {
    Written,
    /// mmdb refused it as things stand now (the memory changed, was forgotten
    /// or erased, or a source went away); the change is dropped.
    Refused(ContextError),
}

impl ContextCoordinator {
    /// Where `session` stands past `after`, from record headers only.
    pub(crate) async fn distill_activity(&self, session: &str, after: u64) -> anyhow::Result<DistillActivity> {
        let session = session.to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            let position = store.history_position(&session)?;
            let mut activity = DistillActivity { position, settled: after, closed_chat_turns: 0, last_record_ms: None };
            if position <= after {
                let last = store.history(&session, position.saturating_sub(1), 1)?.entries.into_iter().next();
                activity.last_record_ms = last.map(|header| header.recorded_at_ms);
                return Ok(activity);
            }
            let mut turns = HashMap::new();
            let mut settling = true;
            let mut cursor = after;
            loop {
                let page = store.history(&session, cursor, 100)?;
                for header in &page.entries {
                    let Some(history) = &header.history else { continue };
                    activity.last_record_ms = Some(header.recorded_at_ms);
                    if !settling {
                        continue;
                    }
                    match record_turn(store, &session, history, &mut turns)? {
                        RecordTurn::Closed { kind } => {
                            activity.settled = history.sequence;
                            if kind == TurnKind::Chat && matches!(history.turn, TurnMark::Close { .. }) {
                                activity.closed_chat_turns += 1;
                            }
                        }
                        RecordTurn::Open => settling = false,
                    }
                }
                match page.next_sequence {
                    Some(next) => cursor = next,
                    None => return Ok(activity),
                }
            }
        })
        .await
    }

    /// The records in `(after, settled]` the distiller reads, in order: the
    /// owner's messages and the assistant's completed answers of root chat
    /// turns, and the succeeded results of the tools `distillable` admits,
    /// each cut to [`RECORD_TEXT_BYTES`]. Undone turns are skipped. Whole
    /// records are taken until their texts would pass `max_text_bytes`; the
    /// window then ends after the last record taken. Records that are not
    /// read (notices, other turns, unreadable or oversized originals) are
    /// covered all the same, so the watermark always reaches `settled`.
    pub(crate) async fn distill_window(
        &self,
        session: &str,
        after: u64,
        settled: u64,
        max_text_bytes: usize,
        distillable: &(dyn Fn(&str) -> bool + Send + Sync),
    ) -> anyhow::Result<DistillWindow> {
        let undone = self.undone_runs(session, after).await?;
        let mut window = DistillWindow { through: after, records: Vec::new() };
        let mut chat_runs: HashMap<String, bool> = HashMap::new();
        let mut used = 0;
        let mut cursor = after;
        loop {
            let page = self.history(session, cursor, 100).await?;
            for header in page.entries {
                let Some(history) = &header.history else { continue };
                if history.sequence > settled {
                    return Ok(window);
                }
                if let Some(record) = self.distill_record(session, &header, &undone, &mut chat_runs, distillable).await? {
                    if used + record.text.len() > max_text_bytes && !window.records.is_empty() {
                        return Ok(window);
                    }
                    used += record.text.len();
                    window.records.push(record);
                }
                window.through = history.sequence;
            }
            match page.next_sequence {
                Some(next) => cursor = next,
                None => return Ok(window),
            }
        }
    }

    /// The memories a round shows the distiller: the newest personal ones
    /// whose texts fit in `personal_bytes`, and the knowledge ones that match
    /// `query` within `knowledge_bytes`.
    pub(crate) async fn distill_memories(
        &self,
        query: &str,
        personal_bytes: usize,
        knowledge_bytes: usize,
    ) -> anyhow::Result<(Vec<MemoryRecord>, Vec<MemoryRecord>)> {
        let query = bounded_text(query, 4096).to_owned();
        self.call(self.access(None, Actor::System), move |store| {
            let mut personal = Vec::new();
            let mut used = 0;
            let mut after = None;
            'pages: loop {
                let page = store.list_memories(MemoryClass::Personal, after.as_ref(), 100)?;
                for memory in page.memories {
                    used += memory.body.text.len();
                    if used > personal_bytes {
                        break 'pages;
                    }
                    personal.push(memory);
                }
                match page.next {
                    Some(next) => after = Some(next),
                    None => break,
                }
            }
            let knowledge = if query.trim().is_empty() {
                Vec::new()
            } else {
                store.match_knowledge(&query, knowledge_bytes)?
            };
            Ok((personal, knowledge))
        })
        .await
    }

    /// Writes one distilled change, idempotently under `operation`. mmdb's
    /// refusals of the change itself come back as [`DistilledWrite::Refused`];
    /// any other failure is an error and the change can be retried.
    pub(crate) async fn write_distilled(
        &self,
        operation: OperationId,
        change: DistilledChange,
    ) -> anyhow::Result<DistilledWrite> {
        let written = self
            .call(self.access(None, Actor::System), move |store| {
                let distilled = |class, text| MemoryBody { class, text, origin: MemoryOrigin::Distilled };
                let result = match change {
                    DistilledChange::Add { class, text, sources } => {
                        store.save_memory(operation, MemoryInput { body: distilled(class, text), sources })
                    }
                    DistilledChange::Update { memory, expected_revision, text, sources } => store
                        .memory(&memory)
                        .and_then(|current| {
                            let body = distilled(current.body.class, text);
                            store.revise_memory(operation, &memory, Some(expected_revision), MemoryInput { body, sources })
                        }),
                    DistilledChange::Forget { memory, expected_revision } => {
                        store.retire_memory(operation, &memory, Some(expected_revision))
                    }
                };
                match result {
                    Ok(_) => Ok(DistilledWrite::Written),
                    Err(
                        error @ (ContextError::RevisionConflict { .. }
                        | ContextError::Unavailable(_)
                        | ContextError::NotFound(_)
                        | ContextError::InvalidInput(_)),
                    ) => Ok(DistilledWrite::Refused(error)),
                    Err(error) => Err(error),
                }
            })
            .await?;
        Ok(written)
    }

    /// The runs whose turns past `after` the owner undid, as the last
    /// disposition change of each says.
    async fn undone_runs(&self, session: &str, after: u64) -> anyhow::Result<HashSet<String>> {
        let mut dispositions = HashMap::new();
        let mut cursor = after;
        loop {
            let page = self.history(session, cursor, 100).await?;
            for header in page.entries {
                let Some(history) = &header.history else { continue };
                if history.kind != HistoryKind::Notice || !history.event_id.ends_with(":disposition") {
                    continue;
                }
                let Some(value) = self.event_value_available(&header).await? else { continue };
                let change = &value["disposition"];
                if let (Some(run), Ok(disposition)) = (
                    change["run_id"].as_str(),
                    serde_json::from_value::<ConversationDisposition>(change["value"].clone()),
                ) {
                    dispositions.insert(run.to_owned(), disposition);
                }
            }
            match page.next_sequence {
                Some(next) => cursor = next,
                None => break,
            }
        }
        Ok(dispositions
            .into_iter()
            .filter(|(_, disposition)| *disposition == ConversationDisposition::Undone)
            .map(|(run, _)| run)
            .collect())
    }

    /// The record the distiller reads from `header`, if it reads it.
    async fn distill_record(
        &self,
        session: &str,
        header: &RecordHeader,
        undone: &HashSet<String>,
        chat_runs: &mut HashMap<String, bool>,
        distillable: &(dyn Fn(&str) -> bool + Send + Sync),
    ) -> anyhow::Result<Option<DistillRecord>> {
        let Some(history) = &header.history else { return Ok(None) };
        let Some(run) = history.turn_run.as_deref() else { return Ok(None) };
        let candidate = matches!(
            history.kind,
            HistoryKind::UserMessage
                | HistoryKind::AssistantTerminal { status: MessageStatus::Completed, .. }
                | HistoryKind::ToolResult { outcome: ToolOutcome::Succeeded, .. }
        );
        if !candidate || undone.contains(run) || !self.root_chat_run(session, run, chat_runs).await? {
            return Ok(None);
        }
        let source = match &history.kind {
            HistoryKind::UserMessage => DistillSource::User,
            HistoryKind::AssistantTerminal { .. } => DistillSource::Assistant,
            HistoryKind::ToolResult { call_id, .. } => match self.called_tool(session, call_id).await? {
                Some(name) if distillable(&name) => DistillSource::Tool { name },
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Some(value) = self.event_value_available(header).await? else { return Ok(None) };
        let text = match source {
            DistillSource::User => serde_json::from_value::<UserHistory>(value)
                .ok()
                .map(|user| crate::llm::types::content_parts_text(&user.parts)),
            DistillSource::Assistant => assistant_text(value),
            DistillSource::Tool { .. } => value.get("result").and_then(Value::as_str).map(str::to_owned),
        };
        Ok(text
            .filter(|text| !text.trim().is_empty())
            .map(|text| DistillRecord {
                pin: header.pin.clone(),
                source,
                text: bounded_text(&text, RECORD_TEXT_BYTES).to_owned(),
            }))
    }

    /// Whether `run`'s turn in `session` is a root chat turn: the owner's.
    async fn root_chat_run(
        &self,
        session: &str,
        run: &str,
        known: &mut HashMap<String, bool>,
    ) -> anyhow::Result<bool> {
        if let Some(chat) = known.get(run) {
            return Ok(*chat);
        }
        let (session_owned, run_owned) = (session.to_owned(), run.to_owned());
        let state = self
            .call(self.access(None, Actor::System), move |store| store.turn(&session_owned, &run_owned))
            .await?;
        let chat = match state {
            Some(TurnState::Closed(summary)) => summary.kind == TurnKind::Chat,
            Some(TurnState::Open(open)) => open.kind == TurnKind::Chat,
            None => false,
        };
        known.insert(run.to_owned(), chat);
        Ok(chat)
    }

    /// The name of the tool a call in `session` named.
    async fn called_tool(&self, session: &str, call_id: &str) -> anyhow::Result<Option<String>> {
        let (session, call_id) = (session.to_owned(), call_id.to_owned());
        let (call, _) = self
            .call(self.access(None, Actor::System), move |store| store.tool_history(&session, &call_id))
            .await?;
        Ok(call.and_then(|header| match header.history.map(|h| h.kind) {
            Some(HistoryKind::ToolCall { tool_name, .. }) => Some(tool_name),
            _ => None,
        }))
    }
}

/// Whether a record belongs to a turn that has closed, and which kind.
enum RecordTurn {
    Closed { kind: TurnKind },
    Open,
}

fn record_turn(
    store: &ContextStore<'_>,
    session: &str,
    history: &HistoryEntry,
    known: &mut HashMap<String, RecordTurn>,
) -> ContextResult<RecordTurn> {
    if let TurnMark::Once { kind, .. } = history.turn {
        return Ok(RecordTurn::Closed { kind });
    }
    let Some(run) = history.turn_run.as_deref() else {
        return Ok(RecordTurn::Closed { kind: TurnKind::Notice });
    };
    if let Some(RecordTurn::Closed { kind }) = known.get(run) {
        return Ok(RecordTurn::Closed { kind: *kind });
    }
    let turn = match store.turn(session, run)? {
        Some(TurnState::Closed(summary)) => RecordTurn::Closed { kind: summary.kind },
        // Never opened: nothing will close it, so it does not hold the window back.
        None => RecordTurn::Closed { kind: TurnKind::Notice },
        Some(TurnState::Open(_)) => RecordTurn::Open,
    };
    if let RecordTurn::Closed { kind } = &turn {
        known.insert(run.to_owned(), RecordTurn::Closed { kind: *kind });
    }
    Ok(turn)
}

/// The text of a completed assistant message.
fn assistant_text(mut value: Value) -> Option<String> {
    let message: ModelMessage = serde_json::from_value(value.get_mut("message")?.take()).ok()?;
    let ModelMessage::Assistant { content, .. } = message else { return None };
    let text: Vec<String> = content
        .into_iter()
        .filter_map(|part| match part {
            AssistantContent::Text { text } => Some(text),
            _ => None,
        })
        .collect();
    Some(text.join("\n"))
}
