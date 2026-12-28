//! Forks own their copied prefix and its blob references. No live grant,
//! receipt, gate or turn is inherited. Purge follows actor ownership, not
//! prompt-cache lineage, and reports independent forks in the preview.
use super::{ports::Store, Error, Result};
use miumiu_core::{
    decide::{ChangeSet, Rejection, SessionState, TurnState},
    entry::Entry,
    session::{Digest, Seq, SessionId},
};
use mmdb::{CommitCursor, ReadView, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreviewDigest(pub Digest);

#[derive(Debug, PartialEq, Eq)]
pub struct PurgeReport {
    pub root: SessionId,
    pub sessions: Vec<SessionId>,
    pub forks: Vec<SessionId>,
    /// All sourced revisions in the confirmation scope, including retired facts.
    pub memories: BTreeMap<Uuid, u64>,
    pub blocked: Vec<SessionId>,
    pub digest: PreviewDigest,
    pub visibility_epoch: CommitCursor,
    pub purged: bool,
}

/// The writer computes this against one snapshot at confirmation too. No
/// admissions or changes to the fork list can slip between check and write.
pub(super) fn purge(
    store: &dyn Store,
    root: SessionId,
    confirm: Option<PreviewDigest>,
) -> Result<PurgeReport> {
    let db = store.snapshot();
    let Scope {
        versions,
        blocked,
        branches,
    } = scope(&db, root)?;
    let forks = branches
        .into_iter()
        .filter_map(|(source, id)| versions.contains_key(&source).then_some(id))
        .collect::<Vec<_>>();
    let mut memories = BTreeMap::new();
    for &session in versions.keys() {
        for id in db.memories_from_session(session) {
            let id = id?;
            let item = db
                .memory(id)?
                .ok_or(StoreError::Corrupt("missing sourced fact"))?;
            memories.insert(id, item.revision);
        }
    }
    let sessions = versions.keys().copied().collect();
    let versions = versions.into_iter().collect::<Vec<_>>();
    let bytes = serde_json::to_vec(&(db.era(), root, &versions, &forks, &memories))
        .map_err(anyhow::Error::from)?;
    let digest = PreviewDigest(*blake3::hash(&bytes).as_bytes());
    let mut report = PurgeReport {
        root,
        sessions,
        forks,
        memories,
        digest,
        visibility_epoch: db.visibility_epoch()?,
        blocked: blocked.into_iter().collect(),
        purged: false,
    };
    let Some(expected) = confirm else {
        return Ok(report);
    };
    if expected != digest {
        return Err(Rejection::Stale.into());
    }
    if !report.blocked.is_empty() {
        return Err(Rejection::Busy.into());
    }
    report.visibility_epoch = store.purge(&versions)?;
    report.purged = true;
    Ok(report)
}

struct Scope {
    versions: BTreeMap<SessionId, u64>,
    blocked: BTreeSet<SessionId>,
    branches: Vec<(SessionId, SessionId)>,
}

fn scope(db: &ReadView, root: SessionId) -> Result<Scope> {
    if db.actor_root(root)?.ok_or(Error::NotFound)? != root {
        return Err(Rejection::Denied.into());
    }
    let mut versions = BTreeMap::new();
    let mut blocked = BTreeSet::new();
    let mut branches = Vec::new();
    for row in db.sessions() {
        let spec = row?.spec;
        let id = spec.id;
        if db.actor_root(id)? != Some(root) {
            if let Some((source, _)) = spec.forked_from {
                branches.push((source, id));
            }
            continue;
        }
        let state = db.state(id)?.ok_or(Error::NotFound)?;
        versions.insert(id, state.version);
        if !state.queue.is_empty() || active(db, id, &state)? {
            blocked.insert(id);
        }
    }
    for row in db.gates() {
        let (_, gate) = row?;
        if gate.root == root && gate.gate.answer.is_none() {
            blocked.insert(gate.session);
        }
    }
    Ok(Scope {
        versions,
        blocked,
        branches,
    })
}

pub(super) fn expire(
    store: &dyn Store,
    root: SessionId,
    version: u64,
    at_ms: u64,
) -> Result<CommitCursor> {
    let db = store.snapshot();
    let scope = scope(&db, root)?;
    if scope.versions.get(&root) != Some(&version) || db.expired_at(root)?.is_some() {
        return Err(Rejection::Stale.into());
    }
    if !scope.blocked.is_empty() {
        return Err(Rejection::Busy.into());
    }
    let versions = scope.versions.into_iter().collect::<Vec<_>>();
    store.expire(&versions, at_ms).map_err(Error::request)
}

fn active(db: &ReadView, id: SessionId, state: &SessionState) -> Result<bool> {
    if state.last_turn == 0 {
        return Ok(false);
    }
    let turn = db
        .turn(id, state.last_turn)?
        .ok_or(StoreError::Corrupt("missing latest turn"))?;
    Ok(!matches!(turn.state, TurnState::Ended(_)))
}

fn last_closed(db: &ReadView, id: SessionId) -> Result<Seq> {
    for row in db.records(id, 0).rev() {
        let record = row?;
        if matches!(record.entry, Entry::TurnEnd { .. }) {
            return Ok(record.seq);
        }
    }
    Ok(0)
}

/// Fork only at a closed turn boundary. In particular, never copy a dangling
/// tool proposal into a new request or revive a withdrawn prefix.
pub(super) fn fork(
    db: &ReadView,
    id: SessionId,
    at: Option<Seq>,
    drivers: &super::Drivers,
    open: Option<super::OpenSession>,
) -> Result<(SessionId, Vec<ChangeSet>)> {
    let head = db.head(id)?.ok_or(Error::NotFound)?;
    if head.spec().visible_from != 1 {
        return Err(Rejection::InvalidInput.into());
    }
    let at = match at {
        Some(seq) => seq,
        None => last_closed(db, id)?,
    };
    if at > db.session_tip(id)?.ok_or(Error::NotFound)?.1 {
        return Err(Rejection::InvalidInput.into());
    }
    let fork = SessionId(Uuid::now_v7());
    let branch = match open {
        Some(open) => super::Kernel::chat_head(db, drivers, open, fork, Some((head.spec(), at)))?,
        None => head.fork(fork, at),
    };
    let epoch = branch.spec().epoch;
    let mut batch = vec![ChangeSet::open(&branch)];
    let mut records = Vec::new();
    let mut mode = None;
    for record in db.records(id, 0).take(at as usize) {
        let record = record?;
        let (seq, number) = (record.seq, record.turn);
        let closed = matches!(record.entry, Entry::TurnEnd { .. });
        records.push(record);
        if !closed {
            continue;
        }
        let turn = db
            .turn(id, number)?
            .ok_or(StoreError::Corrupt("missing fork turn"))?;
        if !matches!(turn.state, TurnState::Ended(_)) || !turn.claims.is_empty() {
            return Err(Rejection::Busy.into());
        }
        mode = SessionState::mode_at(epoch, &records)?.or(mode);
        let version = batch.len() as u64;
        batch.push(ChangeSet {
            session: fork,
            expected_version: Some(version - 1),
            head: None,
            state: SessionState {
                version,
                mode,
                seq,
                last_turn: number,
                ..Default::default()
            },
            turn: Some(turn),
            entries: std::mem::take(&mut records),
            receipts: Default::default(),
            gates: Default::default(),
            blobs: Default::default(),
            replay: None,
        });
    }
    // A verdict resolving an earlier unknown effect can follow TurnEnd.
    // These and idle mode changes are safe. An open turn is never copied.
    if !records.is_empty()
        && records.iter().all(|r| {
            matches!(
                r.entry,
                Entry::Verdict { .. }
                    | Entry::WithdrawnOnRestart { .. }
                    | Entry::Context {
                        kind: miumiu_core::entry::ContextKind::ModeChanged,
                        ..
                    }
            )
        })
    {
        let tail = batch.last_mut().unwrap();
        tail.state.mode = SessionState::mode_at(epoch, &records)?.or(mode);
        tail.state.seq = records.last().unwrap().seq;
        tail.entries.extend(records);
    }
    if batch.last().unwrap().state.seq != at {
        return Err(Rejection::InvalidInput.into());
    }
    Ok((fork, batch))
}
