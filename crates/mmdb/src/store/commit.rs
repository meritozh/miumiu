use super::{blobs::References, *};
use miumiu_core::{
    decide::{ChangeSet, PendingCall, Receipt, ReceiptStatus, TurnRecord},
    entry::{Ask, Entry},
    session::SessionKind,
};

impl Store {
    /// Commit a decision once. A replay is answered directly by the actor.
    /// After an I/O error the committer must stop and reopen to determine
    /// whether the write landed. Never infer rollback from a lost reply.
    pub fn commit(&self, change: &ChangeSet) -> Result<CommitCursor> {
        self.commit_tree(std::slice::from_ref(change))
    }

    /// Apply ordered decisions (including parent and child) atomically.
    /// Later changes observe earlier ones. Any failed check drops the entire
    /// transaction, including the cursor reservation.
    pub fn commit_tree(&self, changes: &[ChangeSet]) -> Result<CommitCursor> {
        if changes.is_empty() {
            return Err(StoreError::Invalid("empty commit"));
        }
        let storage = &self.0;
        let mut tx = storage.engine.write_tx();
        let next = storage.spaces.reserve_cursor(&mut tx)?;
        let mut mode = PersistMode::Buffer;
        for change in changes {
            let durability = storage.stage(&mut tx, change, next)?;
            if matches!(durability, PersistMode::SyncAll) {
                mode = PersistMode::SyncAll;
            }
        }
        if matches!(mode, PersistMode::SyncAll) {
            storage
                .spaces
                .update_hints(&mut tx, |h| h.sessions = next)?;
        }
        tx.durability(Some(mode)).commit()?;
        Ok(next)
    }
}

impl Spaces {
    pub(super) fn update_hints(
        &self,
        tx: &mut Tx<'_>,
        update: impl FnOnce(&mut ChangeHints),
    ) -> Result<()> {
        let mut hints = get(tx, &self.meta, HINTS)?.unwrap_or_default();
        update(&mut hints);
        tx.insert(&self.meta, HINTS, serde_json::to_vec(&hints)?);
        Ok(())
    }

    pub(super) fn reserve_cursor(&self, tx: &mut Tx<'_>) -> Result<CommitCursor> {
        let last = cursor(tx, self)?;
        let next = last
            .0
            .checked_add(1)
            .ok_or(StoreError::Invalid("commit cursor exhausted"))?;
        tx.insert(&self.meta, CURSOR, next.to_be_bytes());
        Ok(CommitCursor(next))
    }

    pub(super) fn session(&self, tx: &Tx<'_>, id: SessionId) -> Result<Option<Session>> {
        match get::<Option<Session>>(tx, &self.sessions, id.0.as_bytes())? {
            Some(None)
            | Some(Some(Session {
                expired_at_ms: Some(_),
                ..
            })) => Err(StoreError::Gone),
            live => Ok(live.flatten()),
        }
    }

    fn updated(&self, tx: &Tx<'_>, old: Option<&Session>, change: &ChangeSet) -> Result<Session> {
        if old.map(|s| s.state.version) != change.expected_version {
            return Err(StoreError::Stale);
        }
        let head = change
            .head
            .as_ref()
            .or_else(|| old.map(|s| &s.head))
            .ok_or(StoreError::Invalid("new session requires a head"))?;
        if head.spec.id != change.session {
            return Err(StoreError::Invalid("wrong session identity"));
        }
        let root = match old {
            Some(session) => {
                if session.state.version.checked_add(1) != Some(change.state.version) {
                    return Err(StoreError::Stale);
                }
                if change.head.is_some()
                    && (head.spec.epoch <= session.head.spec.epoch
                        || head.spec.visible_from < session.head.spec.visible_from
                        || head.spec.kind != session.head.spec.kind)
                {
                    return Err(StoreError::Invalid("invalid head replacement"));
                }
                session.root
            }
            None => {
                if change.state.version != 0 {
                    return Err(StoreError::Stale);
                }
                match head.spec.kind {
                    SessionKind::Child { parent, .. } => {
                        self.session(tx, parent)?.ok_or(StoreError::Stale)?.root
                    }
                    _ => change.session,
                }
            }
        };
        Ok(Session {
            expired_at_ms: None,
            head: head.clone(),
            state: change.state.clone(),
            root,
        })
    }

    fn receipts(&self, tx: &mut Tx<'_>, change: &ChangeSet) -> Result<()> {
        for (&id, receipt) in &change.receipts {
            let key = receipt_key(change.session, id);
            let prior: Option<Receipt> = get(tx, &self.receipts, key)?;
            if let Some(previous) = prior {
                if previous.status == ReceiptStatus::Tombstone {
                    return Err(StoreError::Gone);
                }
                if previous.digest != receipt.digest {
                    return Err(StoreError::ReceiptConflict);
                }
            }
            match (prior.map(|r| r.status), receipt.status) {
                (None, ReceiptStatus::Pending | ReceiptStatus::Accepted(_))
                | (
                    Some(ReceiptStatus::Pending),
                    ReceiptStatus::Withdrawn | ReceiptStatus::Accepted(_),
                ) => {}
                _ => return Err(StoreError::Stale),
            }
            tx.insert(&self.receipts, key, serde_json::to_vec(receipt)?);
        }
        Ok(())
    }

    fn append(
        &self,
        tx: &mut Tx<'_>,
        mut seq: u64,
        change: &ChangeSet,
        refs: &mut References,
    ) -> Result<()> {
        for record in &change.entries {
            if seq.checked_add(1) != Some(record.seq) {
                return Err(StoreError::Invalid("non-contiguous append"));
            }
            seq = record.seq;
            refs.entry(&record.entry, 1);
            tx.insert(
                &self.log,
                numbered(change.session, seq),
                serde_json::to_vec(record)?,
            );
        }
        if seq != change.state.seq {
            return Err(StoreError::Invalid("incorrect log tip"));
        }
        Ok(())
    }
}

enum Hold {
    Acquire,
    Quarantine,
    ReturnLoan,
    Release,
}

impl Storage {
    fn stage(
        &self,
        tx: &mut Tx<'_>,
        change: &ChangeSet,
        next: CommitCursor,
    ) -> Result<PersistMode> {
        if change.replay.is_some() {
            return Err(StoreError::Invalid("receipt replay is not a write"));
        }
        let spaces = &self.spaces;
        let old = spaces.session(tx, change.session)?;
        let session = spaces.updated(tx, old.as_ref(), change)?;
        let mut refs = References::default();
        if let Some(prior) = &old {
            refs.session(prior, -1);
        }
        refs.session(&session, 1);
        spaces.append(
            tx,
            old.as_ref().map_or(0, |s| s.state.seq),
            change,
            &mut refs,
        )?;
        spaces.index_entries(tx, change.session, &change.entries);
        spaces.receipts(tx, change)?;
        let old_turn = self.turn(tx, old.as_ref(), change)?;
        self.gates(tx, change, session.root, next)?;
        refs.apply(tx, &spaces.blobs, &change.blobs)?;
        tx.insert(
            &spaces.sessions,
            change.session.0.as_bytes(),
            serde_json::to_vec(&session)?,
        );
        Ok(durability(change, old, old_turn))
    }

    fn turn(
        &self,
        tx: &mut Tx<'_>,
        old: Option<&Session>,
        change: &ChangeSet,
    ) -> Result<Option<TurnRecord>> {
        let last = old.map_or(0, |s| s.state.last_turn);
        let previous: Option<TurnRecord> = if last == 0 {
            None
        } else {
            Some(
                get(tx, &self.spaces.turns, numbered(change.session, last))?
                    .ok_or(StoreError::Corrupt("missing latest turn"))?,
            )
        };
        let Some(turn) = &change.turn else {
            if change.state.last_turn != 0 || last != 0 {
                return Err(StoreError::Invalid("missing turn"));
            }
            return Ok(previous);
        };
        if turn.id == 0
            || turn.id != change.state.last_turn
            || (old.is_some() && turn.id != last && last.checked_add(1) != Some(turn.id))
        {
            return Err(StoreError::Invalid("wrong turn number"));
        }
        if let Some(prior) = &previous {
            for resource in &prior.claims {
                if prior.id != turn.id || !turn.claims.contains(resource) {
                    self.claim(tx, resource, change.session, prior.id, Hold::Release)?;
                }
            }
        }
        // A child can finish while an unrelated ACP turn widens. Returning
        // the original loan performs no I/O on the resource. Every later
        // dispatch must still pass check_available, even for a retained hold.
        let pending = previous.as_ref().and_then(|t| t.pending.front());
        let returned = match (pending, change.entries.as_slice()) {
            (Some(PendingCall::Child { call, lent, .. }), [row]) if matches!(&row.entry, Entry::ChildEnd { call: id, .. } if id == call) => {
                Some(lent)
            }
            _ => None,
        };
        for resource in &turn.claims {
            if !previous
                .as_ref()
                .is_some_and(|t| t.id == turn.id && t.claims.contains(resource))
            {
                let hold = if returned.is_some_and(|lent| lent.contains(resource)) {
                    Hold::ReturnLoan
                } else {
                    Hold::Acquire
                };
                self.claim(tx, resource, change.session, turn.id, hold)?;
            } else if change.entries.iter().any(
                |row| matches!(&row.entry, Entry::Intent(i) if i.claim.as_ref() == Some(resource)),
            ) {
                // A newly discovered quarantine can overlap an earlier hold.
                self.check_available(tx, resource, change.session, turn.id)?;
            }
        }
        tx.insert(
            &self.spaces.turns,
            numbered(change.session, turn.id),
            serde_json::to_vec(turn)?,
        );
        Ok(previous)
    }

    fn gates(
        &self,
        tx: &mut Tx<'_>,
        change: &ChangeSet,
        root: SessionId,
        cursor: CommitCursor,
    ) -> Result<()> {
        for (id, gate) in &change.gates {
            let key = id.0.as_bytes();
            let previous: Option<GateProjection> = get(tx, &self.spaces.gates, key)?;
            let hold = match previous {
                None if gate.revision == 1 && gate.answer.is_none() => Hold::Quarantine,
                Some(old)
                    if old.session == change.session
                        && old.gate.answer.is_none()
                        && gate.answer.is_some()
                        && old.gate.turn == gate.turn
                        && old.gate.ask == gate.ask
                        && old.gate.revision.checked_add(1) == Some(gate.revision) =>
                {
                    Hold::Release
                }
                _ => return Err(StoreError::StaleGate),
            };
            if let Ask::ConfirmEffect { claim, .. } = &gate.ask {
                self.claim(tx, claim, change.session, gate.turn, hold)?;
            }
            let projection = GateProjection {
                session: change.session,
                root,
                gate: gate.clone(),
                cursor,
            };
            tx.insert(&self.spaces.gates, key, serde_json::to_vec(&projection)?);
        }
        Ok(())
    }

    // Read our own writes, including earlier transfers in this same tree
    // batch. BTreeSet iteration fixes the acquisition order. The overlap
    // rule itself is shared with core's unresolved-effect check.
    fn check_available(
        &self,
        tx: &Tx<'_>,
        resource: &ResourceClaim,
        session: SessionId,
        turn: Turn,
    ) -> Result<()> {
        for item in tx.iter(&self.spaces.claims) {
            let other = decode::<HeldClaim>(&item.value()?)?.holder;
            if (other.session, other.turn) != (session, turn) && resource.overlaps(&other.resource)
            {
                return Err(StoreError::ClaimConflict);
            }
        }
        Ok(())
    }

    fn claim(
        &self,
        tx: &mut Tx<'_>,
        resource: &ResourceClaim,
        session: SessionId,
        turn: Turn,
        hold: Hold,
    ) -> Result<()> {
        // An observed effect is a fact, not a request for permission. A
        // widened ACP turn may have no prior claim. Record each holder
        // independently, even when another turn quarantines the same target.
        let delta = match hold {
            Hold::Acquire => {
                self.check_available(tx, resource, session, turn)?;
                1
            }
            Hold::Quarantine | Hold::ReturnLoan => 1,
            Hold::Release => -1,
        };
        let space = &self.spaces.claims;
        let holder = Claim {
            resource: resource.clone(),
            session,
            turn,
        };
        let key = blake3::keyed_hash(&self.identity.digest_key, &serde_json::to_vec(&holder)?);
        let previous: Option<HeldClaim> = get(tx, space, key.as_bytes())?;
        if previous.as_ref().is_some_and(|row| row.holder != holder) {
            return Err(StoreError::Corrupt("claim identity mismatch"));
        }
        let holds = previous
            .map_or(0, |row| row.holds)
            .checked_add_signed(delta)
            .ok_or(StoreError::Corrupt("wrong claim hold count"))?;
        if holds == 0 {
            tx.remove(space, key.as_bytes());
        } else {
            tx.insert(
                space,
                key.as_bytes(),
                serde_json::to_vec(&HeldClaim { holder, holds })?,
            );
        }
        Ok(())
    }
}

// Only a draft (plus its revision) may be lost. This also syncs inputs,
// queued receipts, head changes and budget reservations before acknowledging.
fn durability(
    change: &ChangeSet,
    old: Option<Session>,
    previous: Option<TurnRecord>,
) -> PersistMode {
    let (Some(mut session), Some(mut turn), Some(next)) = (old, previous, &change.turn) else {
        return PersistMode::SyncAll;
    };
    if !change.entries.is_empty()
        || change.head.is_some()
        || !change.receipts.is_empty()
        || !change.gates.is_empty()
        || !change.blobs.is_empty()
    {
        return PersistMode::SyncAll;
    }
    session.state.version = change.state.version;
    turn.draft.clone_from(&next.draft);
    if session.state == change.state && turn == *next {
        PersistMode::Buffer
    } else {
        PersistMode::SyncAll
    }
}
