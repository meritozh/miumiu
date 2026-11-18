//! A preview is scoped to the running future. Dropping that future also
//! drops its cached text, including when cancellation races with handoff.
use super::{
    ledger::{AttemptKey, AttemptPhase, RunSnapshot},
    AttemptCoordinator,
};
use miumiu_contracts::agent_event::HarnessDraft;
use std::{collections::HashMap, sync::Mutex};

const MAX_PREVIEW_BYTES: usize = 4096;

#[derive(Default)]
pub(super) struct LiveDrafts(Mutex<HashMap<String, (u64, HarnessDraft)>>);

pub(super) struct DraftWriter<'a> {
    cache: &'a LiveDrafts,
    draft: HarnessDraft,
    dirty: bool,
}

impl LiveDrafts {
    pub(super) fn open<'a>(&'a self, key: &AttemptKey) -> DraftWriter<'a> {
        DraftWriter {
            cache: self,
            draft: HarnessDraft {
                key: key.clone(),
                live_sequence: 0,
                base_cursor: 0,
                text: String::new(),
                truncated: false,
            },
            dirty: false,
        }
    }
}

impl DraftWriter<'_> {
    pub(super) fn append(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let preview = &mut self.draft.text;
        if chunk.len() >= MAX_PREVIEW_BYTES {
            let start = chunk.ceil_char_boundary(chunk.len() - MAX_PREVIEW_BYTES);
            self.draft.truncated |= !preview.is_empty() || start > 0;
            preview.clear();
            preview.push_str(&chunk[start..]);
        } else {
            let excess = (preview.len() + chunk.len()).saturating_sub(MAX_PREVIEW_BYTES);
            if excess > 0 {
                preview.drain(..preview.ceil_char_boundary(excess));
                self.draft.truncated = true;
            }
            preview.push_str(chunk);
        }
        self.dirty = true;
    }

    pub(super) fn changed(&self) -> bool {
        self.dirty
    }

    pub(super) fn publish(&mut self, snapshot: &RunSnapshot, epoch: u64) -> Option<HarnessDraft> {
        let attempt = snapshot.current.as_ref()?;
        if attempt.key != self.draft.key || attempt.phase != AttemptPhase::Running {
            return None;
        }
        self.draft.live_sequence += 1;
        self.draft.base_cursor = snapshot.last_cursor;
        self.dirty = false;
        self.cache
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(attempt.key.run_id.clone(), (epoch, self.draft.clone()));
        Some(self.draft.clone())
    }
}

impl Drop for DraftWriter<'_> {
    fn drop(&mut self) {
        let mut cache = self.cache.0.lock().unwrap_or_else(|e| e.into_inner());
        if cache
            .get(&self.draft.key.run_id)
            .is_some_and(|(_, v)| v.key == self.draft.key)
        {
            cache.remove(&self.draft.key.run_id);
        }
    }
}

impl AttemptCoordinator {
    /// Readers must have reached the durable base. Recovery and historical
    /// snapshots never reconstruct these previews from driver output.
    pub(crate) fn current_draft(&self, snapshot: &RunSnapshot) -> Option<HarnessDraft> {
        let attempt = snapshot.current.as_ref()?;
        if attempt.phase != AttemptPhase::Running {
            return None;
        }
        let (epoch, draft) = self
            .drafts
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&attempt.key.run_id)
            .cloned()?;
        if draft.key != attempt.key || draft.base_cursor > snapshot.last_cursor {
            return None;
        }
        if let Some(parent) = attempt.scope.pointer("/parent/key") {
            let parent: AttemptKey = serde_json::from_value(parent.clone()).ok()?;
            if !self.ledger().child_parent_active(&parent).ok()? {
                return None;
            }
        }
        let context = self.context.get()?.upgrade()?;
        let store = context
            .database
            .context(context.access(None, mmdb::native_memory::Actor::System))
            .ok()?;
        let sources: Vec<mmdb::context::RecordPin> =
            serde_json::from_value(attempt.scope.get("sources")?.clone()).ok()?;
        let _current = store
            .validate_current_guard(&sources, None, Some(epoch))
            .ok()?;
        Some(draft)
    }
}
