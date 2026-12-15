//! Seekable in-memory conversation layout cached per MMDB revision.
//! Only run identities, dispositions and sequence numbers live in RAM; every
//! byte shown is projected from a currently readable original.
use super::*;
use crate::agent::types::AgentEvent;
use crate::runtime::conversation::{
    ConversationDisposition, ConversationProjector, ConversationStatus,
};
use crate::runtime::run::RunKind;
use std::collections::HashMap;

#[derive(Serialize, PartialEq, Eq, Clone)]
struct Revision {
    era: mmdb::EraId,
    position: u64,
    availability: u64,
}

#[derive(Clone)]
struct Row {
    run: String,
    sequences: Vec<u64>,
    disposition: Option<ConversationDisposition>,
}

pub(crate) struct CachedSession {
    revision: Revision,
    rows: Vec<Row>,
    by_run: HashMap<String, usize>,
}

pub(crate) struct SessionReader<'a> {
    #[cfg(test)]
    pub(super) events_read: std::sync::atomic::AtomicUsize,
    context: &'a ContextCoordinator,
    session: String,
    layout: Arc<CachedSession>,
    status_revision: u64,
}

enum Event {
    Start(ConversationTurnRecord),
    Replace(ConversationTurnRecord),
    Apply(AgentEvent, Option<String>),
    StepInput(String, String),
    Draft(Vec<AgentEvent>, ConversationStatus),
}

fn apply_event(
    projector: &mut Option<ConversationProjector>,
    h: &RecordHeader,
    ev: Option<Event>,
) {
    let at = h.temporal.observed_at_ms.max(0) as u64;
    match ev {
        Some(Event::Start(t) | Event::Replace(t)) => *projector = Some(ConversationProjector::new(t)),
        Some(Event::StepInput(id, text)) => {
            if let Some(p) = projector {
                p.apply_step_input(id, text, h.pin.clone(), at);
            }
        }
        Some(Event::Draft(events, status)) => {
            if let Some(p) = projector {
                for e in events {
                    p.apply_saved_event_at(e, h.pin.clone(), None, at);
                }
                p.settle_draft(status, h.pin.clone(), at);
            }
        }
        Some(Event::Apply(e, id)) => {
            if let Some(p) = projector {
                p.apply_saved_event_at(e, h.pin.clone(), id, at);
            }
        }
        None => {}
    }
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
            if turn.topic_id.is_none() {
                turn.topic_id = history
                    .topic_id
                    .as_deref()
                    .and_then(|raw| raw.parse().ok());
            }
            for i in &mut turn.items {
                if i.source.is_none() {
                    i.source = Some(h.pin.clone());
                }
            }
            return Ok(Some(Event::Replace(turn)));
        }
        if history.kind == HistoryKind::UserMessage
            || (history.kind == HistoryKind::Notice
                && value.as_ref().is_some_and(|v| v.get("execution_input").is_some()))
        {
            let mut turn = if let Some(v) = value {
                serde_json::from_value::<UserHistory>(v)?.turn
            } else {
                let kind = self
                    .runtime
                    .cached_conversation_turn(session, run_id)
                    .await?
                    .map_or(RunKind::Chat, |t| t.run_kind);
                ConversationTurnRecord::new_at(
                    session.to_owned(),
                    run_id.to_owned(),
                    kind,
                    format!(
                        "Large original input ({} bytes). Open its source to read the complete content.",
                        h.payload.bytes
                    ),
                    h.temporal.observed_at_ms.max(0) as u64,
                )
            };
            if turn.topic_id.is_none() {
                turn.topic_id = history
                    .topic_id
                    .as_deref()
                    .and_then(|raw| raw.parse().ok());
            }
            if let Some(item) = turn.items.first_mut() {
                item.source = Some(h.pin.clone());
            }
            return Ok(Some(Event::Start(turn)));
        }
        if let HistoryKind::AssistantTerminal { status, message_id } = &history.kind {
            let Some(payload) = value else {
                return Ok((message_id.contains(":step:") && *status == MessageStatus::Completed).then(|| {
                    Event::Draft(
                        vec![AgentEvent::TextDelta {
                            delta: format!(
                                "Large assistant response ({} bytes). Open its source to read the complete content.",
                                h.payload.bytes
                            ),
                        }],
                        ConversationStatus::Completed,
                    )
                }));
            };
            if payload.get("model_draft") != Some(&Value::Bool(true)) {
                return Ok(None);
            }
            let state = recovery::message_to_conversation_status(*status);
            let events = if let Some(message) = payload.get("message") {
                use miumiu_contracts::model::{AssistantContent, ModelMessage};
                let mut events = Vec::new();
                if let ModelMessage::Assistant { content, .. } =
                    serde_json::from_value(message.clone())?
                {
                    for item in content {
                        match item {
                            AssistantContent::Text { text } => {
                                events.push(AgentEvent::TextDelta { delta: text })
                            }
                            AssistantContent::Reasoning { summary, text, .. } => {
                                for delta in summary {
                                    events.push(AgentEvent::Reasoning { delta });
                                }
                                if let Some(delta) = text {
                                    events.push(AgentEvent::Reasoning { delta });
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
        let e = value.and_then(|v| serde_json::from_value::<AgentEvent>(v).ok()).or_else(|| {
            if let HistoryKind::ToolResult { call_id, outcome } = &history.kind {
                Some(AgentEvent::ToolEnd {
                    tool_name: "tool".into(),
                    tool_call_id: call_id.clone(),
                    result: serde_json::json!({"original_bytes": h.payload.bytes, "source": h.pin}).to_string(),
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

    async fn build_layout(
        &self,
        session: &str,
        revision: Revision,
        project: bool,
    ) -> anyhow::Result<(Arc<CachedSession>, Vec<Option<ConversationProjector>>)> {
        let view = self.session_view(session).await?;
        let mut by_run = HashMap::<String, usize>::new();
        let mut rows = Vec::<Row>::new();
        let mut projectors = Vec::<Option<ConversationProjector>>::new();
        let mut cursor = view.after;
        loop {
            let page = self.history(session, cursor, 100).await?;
            for h in page.entries {
                let seq = h.history.as_ref().map_or(0, |v| v.sequence);
                if seq > revision.position {
                    break;
                }
                let ev = self.read_event(session, &h).await?;
                match &ev {
                    Some(Event::Start(t)) | Some(Event::Replace(t)) if t.run_id.is_empty() => {
                        anyhow::bail!("missing run identity")
                    }
                    Some(Event::Replace(t)) if by_run.contains_key(&t.run_id) => {
                        let idx = by_run[&t.run_id];
                        rows[idx].sequences = vec![seq];
                        if project {
                            apply_event(&mut projectors[idx], &h, ev);
                        }
                    }
                    Some(Event::Start(t)) | Some(Event::Replace(t)) => {
                        by_run.insert(t.run_id.clone(), rows.len());
                        rows.push(Row {
                            disposition: view.dispositions.get(&t.run_id).copied(),
                            run: t.run_id.clone(),
                            sequences: vec![seq],
                        });
                        if project {
                            let mut p = None;
                            apply_event(&mut p, &h, ev);
                            projectors.push(p);
                        }
                    }
                    Some(Event::Apply(..) | Event::StepInput(..) | Event::Draft(..)) => {
                        if let Some(&idx) = by_run.get(h.provenance.run.as_deref().unwrap_or_default()) {
                            rows[idx].sequences.push(seq);
                            if project {
                                apply_event(&mut projectors[idx], &h, ev);
                            }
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
        let layout = Arc::new(CachedSession { revision, rows, by_run });
        self.session_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.to_owned(), layout.clone());
        Ok((layout, projectors))
    }

    fn cached_layout(&self, session: &str, revision: &Revision) -> Option<Arc<CachedSession>> {
        self.session_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session)
            .filter(|c| &c.revision == revision)
            .cloned()
    }

    pub(crate) async fn session_reader(&self, session: &str) -> anyhow::Result<SessionReader<'_>> {
        let revision = self.layout_revision(session).await?;
        let layout = match self.cached_layout(session, &revision) {
            Some(cached) => cached,
            None => self.build_layout(session, revision, false).await?.0,
        };
        Ok(SessionReader {
            #[cfg(test)]
            events_read: Default::default(),
            context: self,
            session: session.into(),
            layout,
            status_revision: self.status_revision(session)?,
        })
    }

    async fn finalize_projected_turn(
        &self,
        session: &str,
        row: &Row,
        mut turn: ConversationTurnRecord,
    ) -> anyhow::Result<ConversationTurnRecord> {
        anyhow::ensure!(turn.run_id == row.run, "invalid projected run");
        if let Some(cache) = self.runtime.cached_conversation_turn(session, &row.run).await? {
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
            turn.elapsed_ms = turn.completed_at_ts.map(|c| c.saturating_sub(turn.started_at_ts));
        }
        if let Some(d) = row.disposition {
            turn.disposition = d;
        }
        Ok(turn)
    }

    pub async fn conversation(&self, session: &str) -> anyhow::Result<Vec<ConversationTurnRecord>> {
        for _ in 0..3 {
            let revision = self.layout_revision(session).await?;
            let status_revision = self.status_revision(session)?;
            if let Some(cached) = self.cached_layout(session, &revision) {
                let reader = SessionReader {
                    #[cfg(test)]
                    events_read: Default::default(),
                    context: self,
                    session: session.into(),
                    layout: cached,
                    status_revision,
                };
                let mut turns = Vec::with_capacity(reader.len());
                for i in 0..reader.len() {
                    turns.push(reader.turn(i).await?);
                }
                if reader.current().await? {
                    return Ok(turns);
                }
                continue;
            }
            let (layout, projectors) = self.build_layout(session, revision.clone(), true).await?;
            let mut turns = Vec::with_capacity(layout.rows.len());
            for (row, projector) in layout.rows.iter().zip(projectors) {
                let base = projector
                    .ok_or_else(|| anyhow::anyhow!("turn source became unavailable"))?
                    .turn()
                    .clone();
                turns.push(self.finalize_projected_turn(session, row, base).await?);
            }
            if self.layout_revision(session).await? == revision
                && self.status_revision(session)? == status_revision
            {
                return Ok(turns);
            }
        }
        anyhow::bail!("conversation changed repeatedly during read")
    }
}

impl SessionReader<'_> {
    pub fn len(&self) -> usize {
        self.layout.rows.len()
    }

    pub fn token(&self) -> anyhow::Result<String> {
        Ok(blake3::hash(&serde_json::to_vec(&(
            &self.session,
            &self.layout.revision,
            self.layout.rows.len(),
            self.status_revision,
        ))?)
        .to_hex()
        .to_string())
    }

    pub async fn current(&self) -> anyhow::Result<bool> {
        Ok(
            self.context.layout_revision(&self.session).await? == self.layout.revision
                && self.context.status_revision(&self.session)? == self.status_revision,
        )
    }

    pub async fn find(&self, run: &str) -> anyhow::Result<Option<ConversationTurnRecord>> {
        let Some(&slot) = self.layout.by_run.get(run) else {
            return Ok(None);
        };
        let turn = self.turn(slot).await?;
        anyhow::ensure!(turn.run_id == run, "run index identity mismatch");
        Ok(Some(turn))
    }

    pub async fn turn(&self, index: usize) -> anyhow::Result<ConversationTurnRecord> {
        anyhow::ensure!(index < self.len(), "invalid turn index");
        let row = &self.layout.rows[index];
        let mut projector = None;
        for &seq in &row.sequences {
            #[cfg(test)]
            self.events_read.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
            let ev = self.context.read_event(&self.session, &h).await?;
            apply_event(&mut projector, &h, ev);
        }
        let base = projector
            .ok_or_else(|| anyhow::anyhow!("turn source became unavailable"))?
            .turn()
            .clone();
        self.context.finalize_projected_turn(&self.session, row, base).await
    }
}
