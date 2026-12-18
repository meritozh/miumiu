//! The owner's controls over memories: list, show with sources, write,
//! rewrite, forget and clear the distilled ones. Every write is the owner's
//! (`Actor::User`); an owner revision has no sources and origin `Owner`.
use super::*;
use base64::Engine;
use miumiu_contracts::memory as wire;
use mmdb::context::{MemoryBody, MemoryClass, MemoryCursor, MemoryInput, MemoryOrigin, MemoryRecord, SourceState};

/// How much of a source original a memory's detail shows.
const EXCERPT_CHARS: usize = 240;

/// A listing position: the class being listed and where in it.
#[derive(Serialize, Deserialize)]
struct ListCursor {
    class: MemoryClass,
    after: Option<MemoryCursor>,
}

impl ListCursor {
    fn encode(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("cursor serializes");
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    fn decode(text: &str) -> ContextResult<Self> {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(text)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or_else(|| ContextError::InvalidInput("invalid memory cursor".into()))
    }
}

fn class(class: wire::MemoryClass) -> MemoryClass {
    match class {
        wire::MemoryClass::Personal => MemoryClass::Personal,
        wire::MemoryClass::Knowledge => MemoryClass::Knowledge,
    }
}

pub(super) fn view(memory: &MemoryRecord) -> wire::MemoryView {
    wire::MemoryView {
        id: memory.pin.record.id.to_string(),
        revision: memory.pin.revision,
        class: match memory.body.class {
            MemoryClass::Personal => wire::MemoryClass::Personal,
            MemoryClass::Knowledge => wire::MemoryClass::Knowledge,
        },
        origin: match memory.body.origin {
            MemoryOrigin::Distilled => wire::MemoryOrigin::Distilled,
            MemoryOrigin::Owner => wire::MemoryOrigin::Owner,
        },
        state: match memory.state {
            mmdb::RecordState::Active => wire::MemoryState::Active,
            _ => wire::MemoryState::Forgotten,
        },
        text: memory.body.text.clone(),
        revised_at_ms: memory.recorded_at_ms,
        source_count: memory.sources.len(),
    }
}

/// The text a history original holds, for an excerpt: a user message's text
/// parts, or a tool result's result.
fn original_text(kind: &HistoryKind, payload: Value) -> Option<String> {
    match kind {
        HistoryKind::UserMessage => serde_json::from_value::<UserHistory>(payload)
            .ok()
            .map(|user| crate::llm::types::content_parts_text(&user.parts)),
        HistoryKind::ToolResult { .. } => payload.get("result").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    }
}

impl ContextCoordinator {
    fn memory_ref(&self, id: &str) -> ContextResult<ContextRef> {
        let id = id
            .parse::<ulid::Ulid>()
            .map_err(|_| ContextError::InvalidInput("invalid memory id".into()))?;
        Ok(ContextRef { era: self.database.era_id(), owner: OWNER.into(), kind: RecordKind::Memory, id })
    }

    fn owner_access(&self) -> ContextAccess {
        self.access(None, Actor::User)
    }

    /// Active memories, newest revision first: one class, or personal then
    /// knowledge. `cursor` continues a previous page.
    pub async fn memories(
        &self,
        only: Option<wire::MemoryClass>,
        cursor: Option<String>,
        limit: usize,
    ) -> anyhow::Result<wire::MemoryPage> {
        let classes: Vec<MemoryClass> = match only {
            Some(only) => vec![class(only)],
            None => vec![MemoryClass::Personal, MemoryClass::Knowledge],
        };
        self.call(self.owner_access(), move |store| {
            if !(1..=100).contains(&limit) {
                return Err(ContextError::InvalidInput("memory page limit must be 1..=100".into()));
            }
            let mut at = match cursor {
                Some(text) => ListCursor::decode(&text)?,
                None => ListCursor { class: classes[0], after: None },
            };
            let mut position = classes
                .iter()
                .position(|c| *c == at.class)
                .ok_or_else(|| ContextError::InvalidInput("memory cursor belongs to another listing".into()))?;
            let mut memories = Vec::new();
            loop {
                let page = store.list_memories(at.class, at.after.as_ref(), limit - memories.len())?;
                memories.extend(page.memories.iter().map(view));
                if let Some(next) = page.next {
                    let next = ListCursor { class: at.class, after: Some(next) };
                    return Ok(wire::MemoryPage { memories, next: Some(next.encode()), distillation: None });
                }
                position += 1;
                let Some(class) = classes.get(position) else {
                    return Ok(wire::MemoryPage { memories, next: None, distillation: None });
                };
                at = ListCursor { class: *class, after: None };
                if memories.len() == limit {
                    return Ok(wire::MemoryPage { memories, next: Some(at.encode()), distillation: None });
                }
            }
        })
        .await
    }

    /// One memory with what has become of each source, and an excerpt of
    /// each source still available.
    pub async fn memory_detail(&self, id: &str) -> anyhow::Result<wire::MemoryDetail> {
        let memory = self.memory_ref(id)?;
        let record = self.call(self.owner_access(), move |store| store.memory(&memory)).await?;
        let mut sources = Vec::with_capacity(record.sources.len());
        for source in &record.sources {
            let state = match source.state {
                SourceState::Available => wire::MemorySourceState::Available,
                SourceState::Expired => wire::MemorySourceState::Expired,
                SourceState::Purged => wire::MemorySourceState::Purged,
            };
            let excerpt = match state {
                wire::MemorySourceState::Available => self.excerpt(&source.pin).await?,
                _ => None,
            };
            sources.push(wire::MemorySourceView {
                session_id: source.session.clone(),
                sequence: source.sequence,
                state,
                excerpt,
            });
        }
        Ok(wire::MemoryDetail { memory: view(&record), sources })
    }

    async fn excerpt(&self, pin: &RecordPin) -> anyhow::Result<Option<String>> {
        let pin = pin.clone();
        let header = self.call(self.owner_access(), move |store| store.inspect_header(&pin)).await?;
        let Some(history) = header.history.as_ref() else {
            return Ok(None);
        };
        // An original too large to read whole gets no excerpt.
        let Ok(payload) = self.read_json(&header).await else {
            return Ok(None);
        };
        Ok(original_text(&history.kind, payload).map(|text| text.chars().take(EXCERPT_CHARS).collect()))
    }

    /// A memory the owner writes: no sources, origin `Owner`.
    pub async fn add_memory(
        &self,
        operation: OperationId,
        class_of: wire::MemoryClass,
        text: String,
    ) -> anyhow::Result<wire::MemoryView> {
        let input = MemoryInput {
            body: MemoryBody { class: class(class_of), text, origin: MemoryOrigin::Owner },
            sources: Vec::new(),
        };
        self.call(self.owner_access(), move |store| {
            let receipt = store.save_memory(operation, input)?;
            store.memory(&receipt.pin.record).map(|memory| view(&memory))
        })
        .await
    }

    /// The owner's rewrite: a new revision in the same class, origin
    /// `Owner`, without sources, so clearing distilled memories keeps it.
    pub async fn edit_memory(
        &self,
        operation: OperationId,
        id: &str,
        text: String,
        expected_revision: Option<u64>,
    ) -> anyhow::Result<wire::MemoryView> {
        let memory = self.memory_ref(id)?;
        self.call(self.owner_access(), move |store| {
            let class = store.memory(&memory)?.body.class;
            let input = MemoryInput { body: MemoryBody { class, text, origin: MemoryOrigin::Owner }, sources: Vec::new() };
            store.revise_memory(operation, &memory, expected_revision, input)?;
            store.memory(&memory).map(|memory| view(&memory))
        })
        .await
    }

    /// Forgets a memory: it is no longer listed or recalled.
    pub async fn forget_memory(
        &self,
        operation: OperationId,
        id: &str,
        expected_revision: Option<u64>,
    ) -> anyhow::Result<wire::MemoryView> {
        let memory = self.memory_ref(id)?;
        self.call(self.owner_access(), move |store| {
            store.retire_memory(operation, &memory, expected_revision)?;
            store.memory(&memory).map(|memory| view(&memory))
        })
        .await
    }

    /// Forgets every active distilled memory and keeps the owner's own,
    /// including distilled ones the owner has since rewritten. Returns how
    /// many it forgot.
    pub async fn clear_distilled_memories(&self) -> anyhow::Result<usize> {
        self.call(self.owner_access(), |store| {
            // Forgetting takes a memory out of the listing, so list everything first.
            let mut distilled = Vec::new();
            for class in [MemoryClass::Personal, MemoryClass::Knowledge] {
                let mut after = None;
                loop {
                    let page = store.list_memories(class, after.as_ref(), 100)?;
                    distilled.extend(
                        page.memories
                            .into_iter()
                            .filter(|memory| memory.body.origin == MemoryOrigin::Distilled)
                            .map(|memory| memory.pin),
                    );
                    match page.next {
                        Some(next) => after = Some(next),
                        None => break,
                    }
                }
            }
            let mut forgotten = 0;
            for pin in distilled {
                match store.retire_memory(OperationId::new(), &pin.record, Some(pin.revision)) {
                    Ok(_) => forgotten += 1,
                    // Changed since it was listed: forget it only if it is still distilled.
                    Err(ContextError::RevisionConflict { actual, .. }) => {
                        let current = store.memory(&pin.record)?;
                        if current.state == mmdb::RecordState::Active && current.body.origin == MemoryOrigin::Distilled {
                            store.retire_memory(OperationId::new(), &pin.record, Some(actual))?;
                            forgotten += 1;
                        }
                    }
                    Err(ContextError::Unavailable(_)) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(forgotten)
        })
        .await
    }
}
