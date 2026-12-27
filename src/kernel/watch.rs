use super::{store::Reader, Error, Result};
use miumiu_core::{
    entry::Record,
    session::{HeadRecord, Seq, SessionId},
};
use mmdb::{store_format::StoreEraId, CommitCursor, ReadView, StoreError};
use tokio::sync::watch;

const PAGE: usize = 128;
const MAX_REPLAY: Seq = 4096;

#[derive(Debug)]
pub struct Page {
    pub era: StoreEraId,
    /// Global snapshot watermark. Resume the session with through, not this cursor.
    pub cursor: CommitCursor,
    /// Present on initial snapshot and whenever a cursor requires a reset.
    pub head: Option<HeadRecord>,
    pub previous: Option<Seq>,
    pub through: Seq,
    pub records: Vec<Record>,
}

pub struct Watch {
    pub(super) reader: Reader,
    pub(super) published: watch::Receiver<CommitCursor>,
    pub(super) session: SessionId,
    pub(super) after: Option<Seq>,
}

impl Watch {
    /// Notifications may coalesce. Every page is read strictly after the
    /// previously delivered sequence, including after a missed notification.
    pub async fn next(&mut self) -> Result<Page> {
        loop {
            let frontier = *self.published.borrow_and_update();
            let (id, after) = (self.session, self.after);
            let page = self
                .reader
                .read(move |view| page(view, frontier, id, after))
                .await?;
            self.reader.supervisor.running()?;
            if let Some(page) = page {
                self.after = Some(page.through);
                return Ok(page);
            }
            tokio::select! {
                _ = self.reader.supervisor.root.cancelled() => return Err(Error::Stopped),
                changed = self.published.changed() => changed.map_err(|_| Error::Stopped)?,
            }
        }
    }
}

fn page(
    view: &ReadView,
    frontier: CommitCursor,
    id: SessionId,
    after: Option<Seq>,
) -> Result<Option<Page>> {
    let cursor = view.cursor()?;
    if cursor > frontier {
        return Ok(None);
    }
    let (head, tip) = view.session_tip(id)?.ok_or(Error::NotFound)?;
    let floor = head.spec.visible_from.saturating_sub(1);
    let previous = after.filter(|seq| (floor..=tip).contains(seq) && tip - seq <= MAX_REPLAY);
    if previous == Some(tip) {
        return Ok(None);
    }
    let start = previous.unwrap_or_else(|| floor.max(tip.saturating_sub(PAGE as u64)));
    let records = view
        .records(id, start)
        .take(PAGE)
        .collect::<Result<Vec<_>, _>>()?;
    let through = records.last().map_or(start, |r| r.seq);
    if through != tip.min(start.saturating_add(PAGE as u64))
        || records
            .iter()
            .enumerate()
            .any(|(i, r)| r.seq != start + i as u64 + 1)
    {
        return Err(StoreError::Corrupt("gap in session watch").into());
    }
    Ok(Some(Page {
        era: view.era().clone(),
        cursor,
        head: previous.is_none().then_some(head),
        previous,
        through,
        records,
    }))
}

/// Open gates on reset, otherwise latest projections (including closures)
/// changed since previous. Multiple updates to the same gate can coalesce.
#[derive(Debug)]
pub struct InboxPage {
    pub era: StoreEraId,
    pub previous: Option<CommitCursor>,
    pub cursor: CommitCursor,
    pub gates: Vec<(miumiu_core::session::GateId, mmdb::store::GateProjection)>,
}

pub struct Inbox {
    pub(super) reader: Reader,
    pub(super) published: watch::Receiver<CommitCursor>,
    pub(super) after: Option<CommitCursor>,
}

impl Inbox {
    pub async fn next(&mut self) -> Result<InboxPage> {
        loop {
            let frontier = *self.published.borrow_and_update();
            let after = self.after;
            let update = self
                .reader
                .read(move |view| inbox(view, frontier, after))
                .await?;
            self.reader.supervisor.running()?;
            if let Some(page) = update {
                self.after = Some(page.cursor);
                return Ok(page);
            }
            tokio::select! {
                _ = self.reader.supervisor.root.cancelled() => return Err(Error::Stopped),
                changed = self.published.changed() => changed.map_err(|_| Error::Stopped)?,
            }
        }
    }
}

fn inbox(
    view: &ReadView,
    frontier: CommitCursor,
    after: Option<CommitCursor>,
) -> Result<Option<InboxPage>> {
    let cursor = view.cursor()?;
    if cursor > frontier || after == Some(cursor) {
        return Ok(None);
    }
    let floor = view.visibility_epoch()?;
    let previous =
        after.filter(|from| *from >= floor && *from < cursor && cursor.0 - from.0 <= MAX_REPLAY);
    let mut gates = Vec::new();
    for gate in view.gates() {
        let (id, row) = gate?;
        if previous.map_or(row.gate.answer.is_none(), |from| row.cursor > from) {
            gates.push((id, row));
        }
    }
    if previous.is_some() && gates.is_empty() {
        return Ok(None);
    }
    gates.sort_by_key(|(id, row)| (row.cursor, *id));
    Ok(Some(InboxPage {
        era: view.era().clone(),
        previous,
        cursor,
        gates,
    }))
}
