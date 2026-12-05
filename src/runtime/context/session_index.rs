//! Seekable conversation layout. Only run identities, dispositions and sequence
//! numbers enter operational storage. Every byte shown is projected from a
//! currently readable original, with terminal status from the runtime ledger.
use super::*;
use crate::agent::types::AgentEvent;
use crate::runtime::conversation::{
    ConversationDisposition, ConversationProjector, ConversationStatus,
};
use crate::runtime::run::RunKind;
use std::collections::HashMap;
const NS: &str = "context.session_layout_v1";

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
struct Revision {
    era: mmdb::native_memory::EraId,
    position: u64,
    availability: u64,
}
#[derive(Serialize, Deserialize)]
struct Head {
    revision: Revision,
    rows: usize,
}
#[derive(Serialize, Deserialize)]
struct Row {
    run: String,
    sequences: Vec<u64>,
    disposition: Option<ConversationDisposition>,
}
pub(crate) struct SessionReader<'a> {
    events_read: std::sync::atomic::AtomicUsize,
    context: &'a ContextCoordinator,
    session: String,
    key: String,
    head: Head,
    status_revision: u64,
}
enum Event {
    Start(ConversationTurnRecord),
    Replace(ConversationTurnRecord),
    Apply(AgentEvent, Option<String>),
    StepInput(String, String),
    Draft(Vec<AgentEvent>, ConversationStatus),
}

impl ContextCoordinator {
    async fn read_event(&self, session: &str, h: &RecordHeader) -> anyhow::Result<Option<Event>> {
        let Some(history) = &h.history else {
            return Ok(None);
        };
        let run_id = h.provenance.run.as_deref().unwrap_or_default();
        let value = match self.event_value(h).await {
            Ok(v) => v,
            Err(e) if recovery::unavailable(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        if let Some(input) = value.as_ref().and_then(|v| v.get("step_input")) {
            let pin: crate::harness::inbox::Projection = serde_json::from_value(input.clone())?;
            return Ok(Some(Event::StepInput(pin.event_id(), pin.text)));
        }
        if let Some(p) = value.as_ref().and_then(|v| v.get("presentation")) {
            let mut turn: ConversationTurnRecord = serde_json::from_value(p.clone())?;
            for i in &mut turn.items {
                if i.source.is_none() {
                    i.source = Some(h.pin.clone());
                }
            }
            return Ok(Some(Event::Replace(turn)));
        }
        if history.kind == HistoryKind::UserMessage
            || history.kind == HistoryKind::Notice
                && value.as_ref().is_some_and(|v| {
                    v.get("execution_input").is_some() || v.get("delegated_input").is_some()
                })
        {
            let mut turn = if let Some(v) = value {
                serde_json::from_value::<UserHistory>(v)?.turn
            } else {
                let kind = self
                    .runtime
                    .cached_conversation_turn(session, run_id)
                    .await?
                    .map_or(RunKind::Chat, |t| t.run_kind);
                ConversationTurnRecord::new_at(session.to_owned(),run_id.to_owned(),kind,
                    format!("Large original input ({} bytes). Open its source to read the complete content.",h.payload.bytes),h.temporal.observed_at_ms.max(0) as u64)
            };
            if let Some(item) = turn.items.first_mut() {
                item.source = Some(h.pin.clone());
            }
            return Ok(Some(Event::Start(turn)));
        }
        if let HistoryKind::AssistantTerminal { status, message_id } = &history.kind {
            let Some(payload) = value else {
                // Inline decoding is bounded. Preserve a readable source for
                // an unusually large confirmed message on the new protocol.
                return Ok((message_id.contains(":step:") && *status == MessageStatus::Completed).then(||
                    Event::Draft(vec![AgentEvent::TextDelta {delta:format!("Large assistant response ({} bytes). Open its source to read the complete content.",h.payload.bytes)}], ConversationStatus::Completed)));
            };
            if payload.get("model_draft") != Some(&Value::Bool(true)) {
                return Ok(None);
            }
            let state = match status {
                MessageStatus::Completed => ConversationStatus::Completed,
                MessageStatus::Interrupted => ConversationStatus::Interrupted,
                MessageStatus::Failed => ConversationStatus::Failed,
            };
            let events = if let Some(message) = payload.get("message") {
                use rig_core::completion::{AssistantContent, Message};
                use rig_core::message::ReasoningContent;
                let mut events = Vec::new();
                if let Message::Assistant { content, .. } = serde_json::from_value(message.clone())?
                {
                    for item in content {
                        match item {
                            AssistantContent::Text(t) => {
                                events.push(AgentEvent::TextDelta { delta: t.text })
                            }
                            AssistantContent::Reasoning(r) => {
                                for entry in r.content {
                                    if let ReasoningContent::Text { text, .. }
                                    | ReasoningContent::Summary(text) = entry
                                    {
                                        events.push(AgentEvent::Reasoning { delta: text });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                events
            } else {
                payload
                    .get("partial")
                    .map(|v| serde_json::from_value(v.clone()))
                    .transpose()?
                    .unwrap_or_default()
            };
            return Ok(Some(Event::Draft(events, state)));
        }
        let id = match &history.kind {
            HistoryKind::AssistantStarted { message_id } => Some(message_id.clone()),
            _ => None,
        };
        let e = value
            .and_then(|v| serde_json::from_value::<AgentEvent>(v).ok())
            .or_else(|| {
                if let HistoryKind::ToolResult { call_id, outcome } = &history.kind {
                    Some(AgentEvent::ToolEnd {
                        tool_name: "tool".into(),
                        tool_call_id: call_id.clone(),
                        result:
                            serde_json::json!({"original_bytes":h.payload.bytes,"source":h.pin})
                                .to_string(),
                        success: *outcome == ToolOutcome::Succeeded,
                        outcome: recovery::runtime_outcome(*outcome),
                        error: None,
                    })
                } else {
                    None
                }
            });
        Ok(e.map(|e| Event::Apply(e, id)))
    }
    async fn layout_revision(&self, session: &str) -> anyhow::Result<Revision> {
        let session = session.to_owned();
        let era = self.database.era_id();
        self.call(self.access(None, Actor::System), move |store| {
            Ok(Revision {
                era,
                position: store.history_position(&session)?,
                availability: store.availability_epoch()?,
            })
        })
        .await
    }
    fn status_revision(&self, session: &str) -> anyhow::Result<u64> {
        Ok(self
            .state
            .get("runtime.session_view_revision", session)?
            .map_or(0, |e| e.revision))
    }
    pub(crate) async fn session_reader(&self, session: &str) -> anyhow::Result<SessionReader<'_>> {
        let _guard = self.session_index_write.lock().await;
        let key = blake3::hash(session.as_bytes()).to_hex().to_string();
        let revision = self.layout_revision(session).await?;
        let existing = self
            .state
            .get(NS, &key)?
            .map(|e| serde_json::from_value::<Head>(e.value))
            .transpose()?;
        let head = if let Some(head) = existing.filter(|h| h.revision == revision) {
            head
        } else {
            let view = self.session_view(session).await?;
            let mut by_run = HashMap::<String, usize>::new();
            let mut rows: Vec<Row> = Vec::new();
            let mut cursor = view.after;
            loop {
                let page = self.history(session, cursor, 100).await?;
                for h in page.entries {
                    let seq = h.history.as_ref().map_or(0, |v| v.sequence);
                    if seq > revision.position {
                        break;
                    }
                    match self.read_event(session, &h).await? {
                        Some(Event::Start(t)) | Some(Event::Replace(t)) if t.run_id.is_empty() => {
                            anyhow::bail!("missing run identity")
                        }
                        Some(Event::Replace(t)) if by_run.contains_key(&t.run_id) => {
                            rows[by_run[&t.run_id]].sequences = vec![seq];
                        }
                        Some(Event::Start(t)) | Some(Event::Replace(t)) => {
                            by_run.insert(t.run_id.clone(), rows.len());
                            rows.push(Row {
                                disposition: view.dispositions.get(&t.run_id).copied(),
                                run: t.run_id,
                                sequences: vec![seq],
                            });
                        }
                        Some(Event::Apply(..) | Event::StepInput(..) | Event::Draft(..)) => {
                            if let Some(i) =
                                by_run.get(h.provenance.run.as_deref().unwrap_or_default())
                            {
                                rows[*i].sequences.push(seq);
                            }
                        }
                        None => {}
                    }
                }
                match page.next_sequence {
                    Some(n) if n < revision.position => cursor = n,
                    _ => break,
                }
            }
            anyhow::ensure!(
                self.layout_revision(session).await? == revision,
                "conversation changed while indexing"
            );
            let head = Head {
                revision,
                rows: rows.len(),
            };
            // Publish the manifest and all its coordinates atomically. A reader holding
            // an older generation will reject the page before returning its content.
            let mut batch = Vec::with_capacity(rows.len() + 1);
            let mut seen = std::collections::HashSet::new();
            for (i, row) in rows.into_iter().enumerate() {
                if seen.insert(row.run.clone()) {
                    batch.push(StateMutation::Put {
                        key: run_key(&key, &row.run).into_bytes(),
                        value: serde_json::to_value((&head.revision, i))?,
                        expected_revision: None,
                    });
                }
                batch.push(StateMutation::Put {
                    key: format!("{key}/{i}").into_bytes(),
                    value: serde_json::to_value(row)?,
                    expected_revision: None,
                });
            }
            batch.push(StateMutation::Put {
                key: key.as_bytes().to_vec(),
                value: serde_json::to_value(&head)?,
                expected_revision: None,
            });
            let state = self.state.clone();
            self.blocking.run(move || state.apply(NS, batch)).await??;
            head
        };
        Ok(SessionReader {
            events_read: Default::default(),
            context: self,
            key,
            head,
            status_revision: self.status_revision(session)?,
            session: session.into(),
        })
    }
}
fn run_key(layout: &str, run: &str) -> String {
    format!("{layout}/run/{}", blake3::hash(run.as_bytes()).to_hex())
}
impl SessionReader<'_> {
    pub fn len(&self) -> usize {
        self.head.rows
    }
    pub fn token(&self) -> anyhow::Result<String> {
        Ok(blake3::hash(&serde_json::to_vec(&(
            &self.session,
            &self.head,
            self.status_revision,
        ))?)
        .to_hex()
        .to_string())
    }
    pub async fn current(&self) -> anyhow::Result<bool> {
        Ok(
            self.context.layout_revision(&self.session).await? == self.head.revision
                && self.context.status_revision(&self.session)? == self.status_revision,
        )
    }
    pub async fn find(&self, run: &str) -> anyhow::Result<Option<ConversationTurnRecord>> {
        let Some(entry) = self.context.state.get(NS, run_key(&self.key, run))? else {
            return Ok(None);
        };
        let (revision, slot): (Revision, usize) = serde_json::from_value(entry.value)?;
        if revision != self.head.revision {
            return Ok(None);
        }
        let turn = self.turn(slot).await?;
        anyhow::ensure!(turn.run_id == run, "run index identity mismatch");
        Ok(Some(turn))
    }
    pub async fn turn(&self, index: usize) -> anyhow::Result<ConversationTurnRecord> {
        anyhow::ensure!(index < self.len(), "invalid turn index");
        let row: Row = serde_json::from_value(
            self.context
                .state
                .get(NS, format!("{}/{index}", self.key))?
                .ok_or_else(|| anyhow::anyhow!("missing layout row"))?
                .value,
        )?;
        let mut projector = None;
        for seq in row.sequences {
            self.events_read
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let h = self
                .context
                .history(&self.session, seq - 1, 1)
                .await?
                .entries
                .into_iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing history sequence"))?;
            anyhow::ensure!(
                h.history.as_ref().is_some_and(|v| v.sequence == seq),
                "history position changed"
            );
            match self.context.read_event(&self.session, &h).await? {
                Some(Event::Start(t) | Event::Replace(t)) => {
                    projector = Some(ConversationProjector::new(t))
                }
                Some(Event::StepInput(id, text)) => {
                    if let Some(p) = &mut projector {
                        p.apply_step_input(
                            id,
                            text,
                            h.pin,
                            h.temporal.observed_at_ms.max(0) as u64,
                        );
                    }
                }
                Some(Event::Draft(events, status)) => {
                    if let Some(p) = &mut projector {
                        let at = h.temporal.observed_at_ms.max(0) as u64;
                        for e in events {
                            p.apply_saved_event_at(e, h.pin.clone(), None, at);
                        }
                        p.settle_draft(status, h.pin, at);
                    }
                }
                Some(Event::Apply(e, id)) => {
                    if let Some(p) = &mut projector {
                        p.apply_saved_event_at(
                            e,
                            h.pin,
                            id,
                            h.temporal.observed_at_ms.max(0) as u64,
                        );
                    }
                }
                None => {}
            }
        }
        let mut turn = projector
            .ok_or_else(|| anyhow::anyhow!("turn source became unavailable"))?
            .turn()
            .clone();
        anyhow::ensure!(turn.run_id == row.run, "invalid projected run");
        if let Some(cache) = self
            .context
            .runtime
            .cached_conversation_turn(&self.session, &row.run)
            .await?
        {
            turn.status = cache.status;
            turn.disposition = cache.disposition;
            turn.completed_at_ts = cache.completed_at_ts;
            if cache.elapsed_ms.is_some() {
                turn.elapsed_ms = cache.elapsed_ms;
            }
            turn.error = cache.error;
            for item in &mut turn.items {
                if item.status == ConversationStatus::Running
                    && turn.status != ConversationStatus::Running
                {
                    item.status = turn.status;
                    item.completed_at_ts = turn.completed_at_ts;
                }
            }
        }
        if turn.elapsed_ms.is_none() {
            turn.elapsed_ms = turn
                .completed_at_ts
                .map(|c| c.saturating_sub(turn.started_at_ts));
        }
        if let Some(d) = row.disposition {
            turn.disposition = d;
        }
        Ok(turn)
    }
}

impl Drop for SessionReader<'_> {
    fn drop(&mut self) {
        tracing::debug!(
            history_events = self.events_read.load(std::sync::atomic::Ordering::Relaxed),
            turns_in_session = self.head.rows,
            "conversation page source reads"
        );
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stable_deep_row_reads_only_its_original_after_reopen() {
        let tmp = tempfile::tempdir().unwrap();
        let dbpath = tmp.path().join("context");
        let statepath = tmp.path().join("state");
        let runtime = Arc::new(RuntimeStore::open(&statepath).unwrap());
        let ctx = ContextCoordinator::new(
            Arc::new(MemoryDatabase::create_context(&dbpath).unwrap()),
            runtime,
        )
        .unwrap();
        for i in 0..70 {
            let t = ConversationTurnRecord::new(
                "pages",
                format!("run-{i}"),
                RunKind::Workflow,
                format!("task {i}"),
            );
            ctx.record_presentation(&t).await.unwrap();
        }
        let original = ctx.session_reader("pages").await.unwrap();
        let token = original.token().unwrap();
        drop(original);
        drop(ctx);
        let runtime = Arc::new(RuntimeStore::open(&statepath).unwrap());
        let ctx = ContextCoordinator::new(
            Arc::new(MemoryDatabase::open_context(&dbpath).unwrap()),
            runtime,
        )
        .unwrap();
        let view = ctx.session_reader("pages").await.unwrap();
        assert_eq!(view.token().unwrap(), token);
        let turn = view.turn(69).await.unwrap();
        assert_eq!(turn.run_id, "run-69");
        assert_eq!(
            view.events_read.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let pin = turn.items[0].source.clone().unwrap();
        ctx.database
            .context(ctx.access(None, Actor::User))
            .unwrap()
            .purge(OperationId::new(), pin)
            .unwrap();
        assert!(!view.current().await.unwrap());
        assert_eq!(ctx.session_reader("pages").await.unwrap().len(), 69);
    }
}
