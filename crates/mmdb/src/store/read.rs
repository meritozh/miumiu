use super::*;
use miumiu_core::{
    decide::{Receipt, SessionView, TurnRecord},
    entry::Record,
    session::{BlobRef, GateId, Seq, SessionHead},
};
use std::ops::Bound::{Excluded, Included};
use uuid::Uuid;

pub struct ReadView {
    pub(super) snapshot: fjall::Snapshot,
    pub(super) storage: Arc<Storage>,
}

impl ReadView {
    pub fn era(&self) -> &StoreEraId {
        &self.storage.identity.era
    }

    pub fn cursor(&self) -> Result<CommitCursor> {
        cursor(&self.snapshot, &self.storage.spaces)
    }

    pub fn change_hints(&self) -> Result<ChangeHints> {
        Ok(get(&self.snapshot, &self.storage.spaces.meta, HINTS)?.unwrap_or_default())
    }

    /// Last purge watermark, advanced atomically with the tombstones.
    pub fn visibility_epoch(&self) -> Result<CommitCursor> {
        let Some(bytes) = self.snapshot.get(&self.storage.spaces.meta, VISIBILITY)? else {
            return Ok(CommitCursor::default());
        };
        Ok(CommitCursor(u64::from_be_bytes(fixed(&bytes)?)))
    }

    pub fn state(&self, id: SessionId) -> Result<Option<SessionState>> {
        Ok(self.row(id)?.map(|row| row.state))
    }

    pub fn sessions(&self) -> impl Iterator<Item = Result<HeadRecord>> + '_ {
        self.snapshot
            .iter(&self.storage.spaces.sessions)
            .map(|item| decode::<Option<Session>>(&item.value()?))
            .filter_map(Result::transpose)
            .map(|row| row.map(|s| s.head))
    }

    pub fn expired_at(&self, id: SessionId) -> Result<Option<u64>> {
        Ok(self.row(id)?.and_then(|row| row.expired_at_ms))
    }

    pub fn head_record(&self, id: SessionId) -> Result<Option<HeadRecord>> {
        Ok(self.row(id)?.map(|row| row.head))
    }

    fn live(&self, id: SessionId) -> Result<Option<Session>> {
        Ok(self.row(id)?.filter(|row| row.expired_at_ms.is_none()))
    }

    pub(super) fn row(&self, id: SessionId) -> Result<Option<Session>> {
        get::<Option<Session>>(
            &self.snapshot,
            &self.storage.spaces.sessions,
            id.0.as_bytes(),
        )
        .map(Option::flatten)
    }

    /// Only rehydrate logs that require work during startup.
    pub fn unfinished(&self) -> impl Iterator<Item = Result<(SessionId, SessionId)>> + '_ {
        self.snapshot
            .iter(&self.storage.spaces.sessions)
            .map(|item| decode::<Option<Session>>(&item.value()?))
            .filter_map(Result::transpose)
            .map(|row| {
                let row = row?;
                let id = row.head.spec.id;
                let active = if row.state.last_turn == 0 {
                    false
                } else {
                    let turn = self
                        .turn(id, row.state.last_turn)?
                        .ok_or(StoreError::Corrupt("missing latest turn"))?;
                    !matches!(turn.state, miumiu_core::decide::TurnState::Ended(_))
                };
                Ok((active || !row.state.queue.is_empty()).then_some((row.root, id)))
            })
            .filter_map(Result::transpose)
    }

    /// Actor ownership follows parent links at creation. Cache lineage may
    /// name another tree after a fork.
    pub fn actor_root(&self, id: SessionId) -> Result<Option<SessionId>> {
        Ok(self.row(id)?.map(|row| row.root))
    }

    /// The visibility boundary and last sequence in this snapshot. A watch
    /// can seek directly to a bounded tail without restoring the actor.
    pub fn session_tip(&self, id: SessionId) -> Result<Option<(HeadRecord, Seq)>> {
        Ok(self.live(id)?.map(|row| (row.head, row.state.seq)))
    }

    /// Resolve and verify the frozen content, including canonical tool bytes.
    pub fn head(&self, id: SessionId) -> Result<Option<SessionHead>> {
        let Some(session) = self.live(id)? else {
            return Ok(None);
        };
        let head = session.head;
        let required = |key| {
            self.blob(key)?
                .ok_or(StoreError::Corrupt("missing head content"))
        };
        let text = |key| {
            String::from_utf8(required(key)?).map_err(|_| StoreError::Corrupt("invalid head text"))
        };
        let system = text(head.system)?;
        let tools = required(head.tools)?;
        let card = head.owner_card.map(text).transpose()?;
        SessionHead::load(head, system, &tools, card)
            .map(Some)
            .map_err(|_| StoreError::Corrupt("invalid frozen head"))
    }

    /// Rehydrate the actor's persisted view. Streaming consumers can use
    /// records() directly without materializing an entire session.
    pub fn session(&self, id: SessionId) -> Result<Option<SessionView>> {
        let Some(Session { head, state, .. }) = self.live(id)? else {
            return Ok(None);
        };
        let mut view = SessionView::new(head);
        if state.last_turn != 0 {
            view.turn = Some(
                self.turn(id, state.last_turn)?
                    .ok_or(StoreError::Corrupt("missing latest turn"))?,
            );
        }
        view.state = state;
        self.visit_log(id, view.state.seq, |record| view.window.push(record))?;
        for item in self
            .snapshot
            .prefix(&self.storage.spaces.receipts, id.0.as_bytes())
        {
            let (key, value) = item.into_inner()?;
            let receipt = ReceiptId(Uuid::from_bytes(fixed(&key[16..])?));
            view.receipts.insert(receipt, decode(&value)?);
        }
        for gate in self.gates() {
            let (key, projection) = gate?;
            if projection.session == id {
                view.gates.insert(key, projection.gate);
            }
        }
        Ok(Some(view))
    }

    // Both recovery and purge must account for every entry up to the tip.
    pub(super) fn visit_log(
        &self,
        id: SessionId,
        tip: Seq,
        mut visit: impl FnMut(Record),
    ) -> Result<()> {
        let mut seq = 0_u64;
        for item in self.records(id, 0) {
            let record = item?;
            if seq.checked_add(1) != Some(record.seq) {
                return Err(StoreError::Corrupt("non-contiguous log"));
            }
            seq = record.seq;
            visit(record);
        }
        if seq != tip {
            return Err(StoreError::Corrupt("wrong log tip"));
        }
        Ok(())
    }

    /// Strictly after the supplied sequence and confined to this session.
    pub fn records(
        &self,
        id: SessionId,
        after: Seq,
    ) -> impl DoubleEndedIterator<Item = Result<Record>> + '_ {
        let bounds = (
            Excluded(numbered(id, after)),
            Included(numbered(id, Seq::MAX)),
        );
        self.snapshot
            .range(&self.storage.spaces.log, bounds)
            .map(move |item| {
                let (key, bytes) = item.into_inner()?;
                let record: Record = decode(&bytes)?;
                if key.as_ref() != numbered(id, record.seq) {
                    return Err(StoreError::Corrupt("log key differs from record"));
                }
                Ok(record)
            })
    }

    pub fn turn(&self, id: SessionId, turn: Turn) -> Result<Option<TurnRecord>> {
        get(
            &self.snapshot,
            &self.storage.spaces.turns,
            numbered(id, turn),
        )
    }

    pub fn receipt(&self, id: SessionId, receipt: ReceiptId) -> Result<Option<Receipt>> {
        get(
            &self.snapshot,
            &self.storage.spaces.receipts,
            receipt_key(id, receipt),
        )
    }

    pub fn gate(&self, id: GateId) -> Result<Option<GateProjection>> {
        get(&self.snapshot, &self.storage.spaces.gates, id.0.as_bytes())
    }

    pub fn gates(&self) -> impl Iterator<Item = Result<(GateId, GateProjection)>> + '_ {
        self.snapshot.iter(&self.storage.spaces.gates).map(|item| {
            let (key, value) = item.into_inner()?;
            Ok((GateId(Uuid::from_bytes(fixed(&key)?)), decode(&value)?))
        })
    }

    pub fn claims(&self) -> impl Iterator<Item = Result<Claim>> + '_ {
        self.snapshot
            .iter(&self.storage.spaces.claims)
            .map(|item| Ok(decode::<HeldClaim>(&item.value()?)?.holder))
    }

    pub fn blob(&self, key: BlobRef) -> Result<Option<Vec<u8>>> {
        let Some(value) = self.snapshot.get(&self.storage.spaces.blobs, key.0)? else {
            return Ok(None);
        };
        Ok(Some(blob_parts(key, &value)?.1.to_vec()))
    }

    pub fn blob_refcount(&self, key: BlobRef) -> Result<u64> {
        let Some(value) = self.snapshot.get(&self.storage.spaces.blobs, key.0)? else {
            return Ok(0);
        };
        Ok(blob_parts(key, &value)?.0)
    }
}

// Count followed by raw bytes. Never encode large binary outputs as JSON arrays.
pub(super) fn blob_parts(key: BlobRef, value: &[u8]) -> Result<(u64, &[u8])> {
    let (count, bytes) = value
        .split_at_checked(8)
        .ok_or(StoreError::Corrupt("short blob"))?;
    let count = u64::from_be_bytes(fixed(count)?);
    if count == 0 || BlobRef::of(bytes) != key {
        return Err(StoreError::Corrupt("invalid blob"));
    }
    Ok((count, bytes))
}
