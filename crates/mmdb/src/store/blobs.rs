//! Count references in durable facts, including queued media. Moving a
//! submission from the queue to the log has zero net cost for its blobs.
use super::*;
use miumiu_core::{
    entry::{Entry, Part, ToolResult},
    session::BlobRef,
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct References(BTreeMap<BlobRef, i64>);

impl ReadView {
    pub fn session_blob(&self, id: SessionId, key: BlobRef) -> Result<Option<Vec<u8>>> {
        let Some((head, _)) = self.session_tip(id)? else {
            return Ok(None);
        };
        for row in self.records(id, head.spec.visible_from.saturating_sub(1)) {
            let mut refs = References::default();
            refs.entry(&row?.entry, 1);
            if refs.0.contains_key(&key) {
                return self
                    .blob(key)?
                    .map(Some)
                    .ok_or(StoreError::Corrupt("missing referenced blob"));
            }
        }
        Ok(None)
    }
}

impl References {
    fn add(&mut self, key: BlobRef, delta: i64) {
        *self.0.entry(key).or_default() += delta;
    }

    fn parts(&mut self, parts: &[Part], delta: i64) {
        for part in parts {
            if let Part::Media { blob, .. } = part {
                self.add(*blob, delta);
            }
        }
    }

    pub(super) fn session(&mut self, session: &Session, delta: i64) {
        let head = &session.head;
        self.add(head.system, delta);
        self.add(head.tools, delta);
        if let Some(card) = head.owner_card {
            self.add(card, delta);
        }
        for submission in &session.state.queue {
            self.parts(&submission.parts, delta);
        }
    }

    pub(super) fn entry(&mut self, entry: &Entry, delta: i64) {
        match entry {
            Entry::Input { parts, .. } => self.parts(parts, delta),
            Entry::Outcome {
                result: ToolResult::Ok(output) | ToolResult::Err(output),
                ..
            } => {
                if let Some(key) = output.blob() {
                    self.add(key, delta);
                }
            }
            Entry::ExternalPrompt { package: brief, .. } | Entry::Child { brief, .. } => {
                self.add(*brief, delta)
            }
            Entry::ChildEnd { artifacts, .. } => {
                for key in artifacts {
                    self.add(*key, delta);
                }
            }
            Entry::Compaction {
                provider_item: Some(key),
                ..
            } => self.add(*key, delta),
            Entry::Context { .. }
            | Entry::Model { .. }
            | Entry::Intent(_)
            | Entry::External { .. }
            | Entry::WithdrawnOnRestart { .. }
            | Entry::Gate { .. }
            | Entry::Verdict { .. }
            | Entry::TurnEnd { .. }
            | Entry::Compaction {
                provider_item: None,
                ..
            }
            | Entry::Outcome {
                result: ToolResult::Interrupted | ToolResult::EffectUnknown,
                ..
            } => {}
        }
    }

    pub(super) fn apply(
        self,
        tx: &mut Tx<'_>,
        space: &Space,
        supplied: &BTreeMap<BlobRef, Vec<u8>>,
    ) -> Result<()> {
        for (key, bytes) in supplied {
            if !self.0.contains_key(key) || BlobRef::of(bytes) != *key {
                return Err(StoreError::Invalid("unreferenced or misaddressed blob"));
            }
        }
        for (key, delta) in self.0 {
            if delta == 0 {
                continue;
            }
            let stored = tx.get(space, key.0)?;
            let (count, bytes) = match stored.as_deref() {
                Some(value) => read::blob_parts(key, value)?,
                None if delta < 0 => return Err(StoreError::Corrupt("missing referenced blob")),
                None => (
                    0,
                    supplied
                        .get(&key)
                        .ok_or(StoreError::MissingBlob)?
                        .as_slice(),
                ),
            };
            let count = count
                .checked_add_signed(delta)
                .ok_or(StoreError::Corrupt("blob refcount overflow"))?;
            if count == 0 {
                tx.remove(space, key.0);
                continue;
            }
            let mut value = Vec::with_capacity(8 + bytes.len());
            value.extend_from_slice(&count.to_be_bytes());
            value.extend_from_slice(bytes);
            tx.insert(space, key.0, value);
        }
        Ok(())
    }
}
