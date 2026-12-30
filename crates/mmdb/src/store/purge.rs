//! Physical removal after the kernel has confirmed the purge scope. Pin
//! the previewed session revisions and remove all their references together.
use super::{blobs::References, *};
use miumiu_core::decide::{Receipt, ReceiptStatus, TurnState};
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
enum Retirement {
    Purge,
    Expire(u64),
}

impl Store {
    /// Retire the selected (session, version) pairs in one durable commit.
    /// The kernel must settle active work and unresolved effects first.
    pub fn purge(&self, sessions: &[(SessionId, u64)]) -> Result<CommitCursor> {
        self.retire_tree(sessions, Retirement::Purge)
    }

    /// Decay retires the originals, but keeps titles and derived facts.
    pub fn expire(&self, sessions: &[(SessionId, u64)], at_ms: u64) -> Result<CommitCursor> {
        self.retire_tree(sessions, Retirement::Expire(at_ms))
    }

    fn retire_tree(
        &self,
        sessions: &[(SessionId, u64)],
        retirement: Retirement,
    ) -> Result<CommitCursor> {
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
            let row = view.row(id)?.ok_or(StoreError::Stale)?;
            if row.state.version != version {
                return Err(StoreError::Stale);
            }
            if row.expired_at_ms.is_none() {
                view.retire(&mut tx, id, &row, &mut refs)?;
            }
            spaces.retire_session(&mut tx, id, row, retirement)?;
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
        let cursor = spaces.reserve_cursor(&mut tx)?;
        let memory_changed = match retirement {
            Retirement::Purge => {
                let facts = view.purge_memories(&mut tx, &ids, cursor)?;
                if !facts.is_empty() {
                    view.withdraw_cards(&mut tx, &ids, &facts, &mut refs)?;
                }
                !facts.is_empty()
            }
            Retirement::Expire(_) => {
                // Source availability changed even though facts remain.
                let mut sourced = false;
                for id in &ids {
                    sourced |= view
                        .memories_from_session(*id)
                        .next()
                        .transpose()?
                        .is_some();
                }
                sourced
            }
        };
        refs.apply(&mut tx, &spaces.blobs, &Default::default())?;
        spaces.update_hints(&mut tx, |h| {
            h.sessions = cursor;
            if memory_changed {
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
    /// A single card can combine several facts. Withdraw the entire blob
    /// without changing prompt lineage, mode, log entries or turn versions.
    fn withdraw_cards(
        &self,
        tx: &mut Tx<'_>,
        retired: &BTreeSet<SessionId>,
        facts: &BTreeSet<miumiu_core::alignment::FactId>,
        refs: &mut References,
    ) -> Result<()> {
        let sessions = &self.storage.spaces.sessions;
        for head in self.sessions() {
            let head = head?;
            let id = head.spec.id;
            if retired.contains(&id) || head.owner_card.is_none() || head.card_facts.is_disjoint(facts) {
                continue;
            }
            let mut row = self.row(id)?.ok_or(StoreError::Stale)?;
            // Expiry already released all blob references.
            if row.expired_at_ms.is_some() {
                continue;
            }
            refs.session(&row, -1);
            row.head.owner_card = None;
            refs.session(&row, 1);
            tx.insert(sessions, id.0.as_bytes(), serde_json::to_vec(&row)?);
        }
        Ok(())
    }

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
        if !row.state.queue.is_empty() {
            return Err(StoreError::Invalid("pending input"));
        }
        refs.session(row, -1);
        self.visit_log(id, row.state.seq, |record| {
            refs.entry(&record.entry, -1);
            tx.remove(&spaces.log, numbered(id, record.seq));
        })?;
        spaces.remove_text(tx, id)?;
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
        Ok(())
    }
}

impl Spaces {
    fn retire_session(
        &self,
        tx: &mut Tx<'_>,
        id: SessionId,
        row: Session,
        retirement: Retirement,
    ) -> Result<()> {
        let marker = match retirement {
            Retirement::Expire(at_ms) => {
                if row.expired_at_ms.is_some() {
                    return Err(StoreError::Gone);
                }
                let version = row.state.version.checked_add(1).ok_or(StoreError::Stale)?;
                Some(Session {
                    expired_at_ms: Some(at_ms),
                    state: SessionState {
                        version,
                        ..Default::default()
                    },
                    ..row
                })
            }
            Retirement::Purge => {
                self.retitle(tx, id, None)?;
                tx.remove(&self.meta, settings::title_key(id));
                // A null tombstone prevents a stale open from recreating the ID.
                None
            }
        };
        tx.insert(
            &self.sessions,
            id.0.as_bytes(),
            serde_json::to_vec(&marker)?,
        );
        Ok(())
    }
}
