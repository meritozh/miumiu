//! Owner-facing reads use one snapshot each. No method returns a read
//! transaction to async callers or hydrates the actor's entire window.
use super::{definable, Error, Kernel, Result};
use miumiu_core::{
    capabilities::ToolTable,
    decide::{Rejection, TurnState},
    entry::Record,
    session::{AgentRef, BlobRef, GateId, HeadRecord, ReceiptId, Seq, SessionId, Turn},
    AgentOptionValue,
};
use mmdb::{store::GateProjection, ReadView, SessionSearch, StoreError};
use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
pub struct SessionSummary {
    pub head: HeadRecord,
    pub mode: miumiu_core::permission::EffectiveMode,
    pub agent_options: BTreeMap<String, AgentOptionValue>,
    pub root: SessionId,
    pub title: Option<String>,
    /// Compare this version when expiring a previously inspected tree.
    pub version: u64,
    pub expired_at_ms: Option<u64>,
    pub through: Seq,
    pub last_turn: Turn,
    pub state: Option<TurnState>,
    pub pending: Vec<ReceiptId>,
    pub last_activity_ms: u64,
    pub recovery_blocked: bool,
}

#[derive(Debug)]
pub struct HistoryPage {
    pub records: Vec<Record>,
    /// Exclusive upper bound for the next older page.
    pub before: Option<Seq>,
}

impl Kernel {
    /// Includes children, identified by their actor root and session kind.
    pub async fn sessions(&self) -> Result<Vec<SessionSummary>> {
        let fenced = self.writer.fenced.clone();
        self.reader
            .read(move |db| {
                let mut rows = db
                    .sessions()
                    .map(|head| summary(db, head?, &fenced))
                    .collect::<Result<Vec<_>>>()?;
                rows.sort_by_key(|row| std::cmp::Reverse((row.last_activity_ms, row.head.spec.id)));
                Ok(rows)
            })
            .await
    }

    /// Local Owner search includes incognito roots and their child answers.
    pub async fn search_sessions(&self, query: String, limit: usize) -> Result<SessionSearch> {
        self.reader
            .read(move |db| db.search_sessions(&query, limit).map_err(Error::request))
            .await
    }

    pub async fn head(&self, id: SessionId) -> Result<SessionSummary> {
        let fenced = self.writer.fenced.clone();
        self.reader
            .read(move |db| {
                let head = db.head_record(id)?.ok_or(Error::NotFound)?;
                summary(db, head, &fenced)
            })
            .await
    }

    /// Freeze the read-side comparison point before consulting the live host.
    pub async fn tool_table(&self, id: SessionId) -> Result<(SessionSummary, ToolTable)> {
        let fenced = self.writer.fenced.clone();
        let (row, head) = self
            .reader
            .read(move |db| {
                let head = db.head(id)?.ok_or(Error::NotFound)?;
                let row = summary(db, head.record().clone(), &fenced)?;
                Ok((row, head))
            })
            .await?;
        let spec = head.spec();
        let offered = match spec.agent {
            AgentRef::Builtin { .. } => self.drivers.tools.snapshot(spec).ok().map(|offers| {
                definable(spec, offers)
                    .into_iter()
                    .map(|tool| (tool.definition, tool.effect))
                    .collect()
            }),
            AgentRef::External { .. } => Some(Vec::new()),
        };
        let table = ToolTable::classify(
            head.tools(),
            offered.as_deref(),
            &spec.mode_ceiling,
            &row.mode,
        );
        Ok((row, table))
    }

    pub async fn set_title(&self, id: SessionId, title: Option<String>) -> Result<()> {
        self.writer.set_title(id, title).await
    }

    pub async fn gates(&self) -> Result<Vec<(GateId, GateProjection)>> {
        Ok(self.inbox(None).next().await?.gates)
    }

    pub async fn history(
        &self,
        id: SessionId,
        before: Option<Seq>,
        limit: usize,
    ) -> Result<HistoryPage> {
        if !(1..=super::watch::PAGE).contains(&limit) {
            return Err(Rejection::InvalidInput.into());
        }
        self.reader
            .read(move |db| {
                let (head, tip) = db.session_tip(id)?.ok_or(Error::NotFound)?;
                let floor = head.spec.visible_from.saturating_sub(1);
                let end = before
                    .map_or(tip, |n| tip.min(n.saturating_sub(1)))
                    .max(floor);
                let start = floor.max(end.saturating_sub(limit as u64));
                let records = super::watch::records(db, id, start, end)?;
                Ok(HistoryPage {
                    records,
                    before: (start > floor).then(|| start + 1),
                })
            })
            .await
    }

    /// The digest alone is never authority. Check visible log references
    /// (not the frozen head, pending inputs or another session) in the
    /// same snapshot that supplies the bytes.
    pub async fn blob(&self, id: SessionId, key: BlobRef) -> Result<Vec<u8>> {
        self.reader
            .read(move |db| db.session_blob(id, key)?.ok_or(Error::NotFound))
            .await
    }
}

fn summary(
    db: &ReadView,
    head: HeadRecord,
    fenced: &std::collections::BTreeSet<SessionId>,
) -> Result<SessionSummary> {
    let id = head.spec.id;
    let root = db.actor_root(id)?.ok_or(Error::NotFound)?;
    let state = db.state(id)?.ok_or(Error::NotFound)?;
    let turn = if state.last_turn == 0 {
        None
    } else {
        Some(
            db.turn(id, state.last_turn)?
                .ok_or(StoreError::Corrupt("missing latest turn"))?
                .state,
        )
    };
    let last_activity_ms = if state.seq == 0 {
        id.0.get_timestamp().map_or(0, |ts| {
            let (s, n) = ts.to_unix();
            s * 1000 + u64::from(n) / 1_000_000
        })
    } else {
        db.records(id, state.seq - 1)
            .next()
            .transpose()?
            .ok_or(StoreError::Corrupt("missing latest entry"))?
            .at_ms
    };
    Ok(SessionSummary {
        mode: state.mode.unwrap_or(head.spec.mode_ceiling),
        agent_options: state.agent_options.clone(),
        head,
        root,
        title: db.title(id)?,
        version: state.version,
        expired_at_ms: db.expired_at(id)?,
        through: state.seq,
        last_turn: state.last_turn,
        state: turn,
        pending: state.queue.iter().map(|input| input.receipt).collect(),
        last_activity_ms,
        recovery_blocked: fenced.contains(&root),
    })
}
