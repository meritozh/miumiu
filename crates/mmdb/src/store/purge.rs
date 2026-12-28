//! Physical removal after the kernel has confirmed the purge scope. Pin
//! the previewed session revisions and remove all their references together.
use super::{blobs::References, *};
use miumiu_core::decide::{Receipt, ReceiptStatus, TurnState};
use std::collections::BTreeSet;

impl Store {
    /// Retire the selected (session, version) pairs in one durable commit.
    /// The kernel must settle active work and unresolved effects first.
    pub fn purge(&self, sessions: &[(SessionId, u64)]) -> Result<CommitCursor> {
        if sessions.is_empty() {
            return Err(StoreError::Invalid("empty purge"));
        }
        let spaces = &self.0.spaces;
        let mut tx = self
            .0
            .engine
            .write_tx()
            .durability(Some(PersistMode::SyncAll));
        // Take the read snapshot under the writer lock. Scans then cannot
        // observe our own deletions or race new references from another tree.
        let view = self.snapshot();
        let mut ids = BTreeSet::new();
        let mut refs = References::default();
        for &(id, version) in sessions {
            if !ids.insert(id) {
                return Err(StoreError::Invalid("duplicate purge target"));
            }
            let row = spaces.session(&tx, id)?.ok_or(StoreError::Stale)?;
            if row.state.version != version {
                return Err(StoreError::Stale);
            }
            view.retire(&mut tx, id, &row, &mut refs)?;
        }
        for gate in view.gates() {
            let (id, projection) = gate?;
            if !ids.contains(&projection.session) {
                continue;
            }
            if projection.gate.answer.is_none() {
                return Err(StoreError::Invalid("unresolved gate"));
            }
            tx.remove(&spaces.gates, id.0.as_bytes());
        }
        for claim in view.claims() {
            if ids.contains(&claim?.session) {
                return Err(StoreError::Invalid("unreleased resource claim"));
            }
        }
        refs.apply(&mut tx, &spaces.blobs, &Default::default())?;
        let cursor = spaces.reserve_cursor(&mut tx)?;
        let removed = view.purge_memories(&mut tx, &ids)?;
        spaces.update_hints(&mut tx, |h| {
            h.sessions = cursor;
            if removed {
                h.memory = cursor;
            }
        })?;
        // A consumer resuming before this cursor may have missed a gate
        // deletion or hold a disclosure from a now-retired source.
        tx.insert(&spaces.meta, VISIBILITY, cursor.0.to_be_bytes());
        tx.commit()?;
        Ok(cursor)
    }
}

impl ReadView {
    fn retire(
        &self,
        tx: &mut Tx<'_>,
        id: SessionId,
        row: &Session,
        refs: &mut References,
    ) -> Result<()> {
        let spaces = &self.storage.spaces;
        if row.state.last_turn != 0 {
            let turn = self
                .turn(id, row.state.last_turn)?
                .ok_or(StoreError::Corrupt("missing latest turn"))?;
            if !matches!(turn.state, TurnState::Ended(_)) {
                return Err(StoreError::Invalid("active turn"));
            }
        }
        tx.remove(&spaces.meta, settings::title_key(id));
        refs.session(row, -1);
        self.visit_log(id, row.state.seq, |record| {
            refs.entry(&record.entry, -1);
            tx.remove(&spaces.log, numbered(id, record.seq));
        })?;
        for item in self.snapshot.prefix(&spaces.turns, id.0.as_bytes()) {
            tx.remove(&spaces.turns, item.key()?);
        }
        let tombstone = serde_json::to_vec(&Receipt {
            digest: [0; 32],
            status: ReceiptStatus::Tombstone,
        })?;
        for item in self.snapshot.prefix(&spaces.receipts, id.0.as_bytes()) {
            tx.insert(&spaces.receipts, item.key()?, tombstone.as_slice());
        }
        // Even a session without any receipts must never be recreated by a
        // stale open. A null value retains just the retired ID.
        tx.insert(
            &spaces.sessions,
            id.0.as_bytes(),
            serde_json::to_vec(&None::<Session>)?,
        );
        Ok(())
    }
}
