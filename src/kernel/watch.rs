use super::{store::Reader, Error, Result};
use miumiu_core::{
    decide::TurnState,
    entry::Record,
    session::{HeadRecord, Seq, SessionId, Turn},
};
use mmdb::{store_format::StoreEraId, CommitCursor, ReadView, StoreError};
use tokio::sync::watch;

pub(super) const PAGE: usize = 128;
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

#[derive(Debug, PartialEq, Eq)]
pub struct Draft {
    pub turn: Turn,
    pub text: String,
}

pub struct Watch {
    pub(super) reader: Reader,
    pub(super) published: watch::Receiver<CommitCursor>,
    pub(super) session: SessionId,
    pub(super) after: Option<Seq>,
    pub(super) last_draft: Option<(Turn, blake3::Hash)>,
}

impl Watch {
    /// Notifications may coalesce. Every page is read strictly after the
    /// previously delivered sequence, including after a missed notification.
    pub async fn next(&mut self) -> Result<Page> {
        self.read(false).await.map(|(page, _)| page)
    }

    /// Include the current preview when caught up to the session tip.
    /// A preview change alone yields an empty delta with unchanged through.
    /// Replace the prior preview on each delivery, clearing it on None.
    pub async fn next_with_drafts(&mut self) -> Result<(Page, Option<Draft>)> {
        self.read(true).await
    }

    async fn read(&mut self, drafts: bool) -> Result<(Page, Option<Draft>)> {
        loop {
            let frontier = *self.published.borrow_and_update();
            let (id, after, last) = (self.session, self.after, self.last_draft);
            let update = self
                .reader
                .read(move |view| {
                    let Some(page) = page(view, frontier, id, after, drafts)? else {
                        return Ok(None);
                    };
                    let draft = if drafts {
                        preview(view, id, page.through)?
                    } else {
                        None
                    };
                    let key = draft
                        .as_ref()
                        .map(|d| (d.turn, blake3::hash(d.text.as_bytes())));
                    if page.previous == Some(page.through) && last == key {
                        return Ok(None);
                    }
                    Ok(Some((page, draft, key)))
                })
                .await?;
            self.reader.supervisor.running()?;
            if let Some((page, draft, key)) = update {
                self.after = Some(page.through);
                self.last_draft = key;
                return Ok((page, draft));
            }
            tokio::select! {
                _ = self.reader.supervisor.root.cancelled() => return Err(Error::Stopped),
                changed = self.published.changed() => changed.map_err(|_| Error::Stopped)?,
            }
        }
    }
}

fn preview(view: &ReadView, id: SessionId, through: Seq) -> Result<Option<Draft>> {
    let state = view.state(id)?.ok_or(Error::NotFound)?;
    if state.seq != through || state.last_turn == 0 {
        return Ok(None);
    }
    let turn = view
        .turn(id, state.last_turn)?
        .ok_or(StoreError::Corrupt("missing latest turn"))?;
    Ok(
        (turn.state == TurnState::Running && !turn.draft.is_empty()).then_some(Draft {
            turn: turn.id,
            text: turn.draft,
        }),
    )
}

fn page(
    view: &ReadView,
    frontier: CommitCursor,
    id: SessionId,
    after: Option<Seq>,
    drafts: bool,
) -> Result<Option<Page>> {
    let cursor = view.cursor()?;
    if cursor > frontier {
        return Ok(None);
    }
    let (head, tip) = view.session_tip(id)?.ok_or(Error::NotFound)?;
    let floor = head.spec.visible_from.saturating_sub(1);
    let previous = after.filter(|seq| (floor..=tip).contains(seq) && tip - seq <= MAX_REPLAY);
    if previous == Some(tip) && !drafts {
        return Ok(None);
    }
    let start = previous.unwrap_or_else(|| floor.max(tip.saturating_sub(PAGE as u64)));
    let through = tip.min(start.saturating_add(PAGE as u64));
    let records = records(view, id, start, through)?;
    Ok(Some(Page {
        era: view.era().clone(),
        cursor,
        head: previous.is_none().then_some(head),
        previous,
        through,
        records,
    }))
}

pub(super) fn records(view: &ReadView, id: SessionId, start: Seq, end: Seq) -> Result<Vec<Record>> {
    let records = view
        .records(id, start)
        .take((end - start) as usize)
        .collect::<Result<Vec<_>, _>>()?;

    if records.len() != (end - start) as usize
        || records
            .iter()
            .enumerate()
            .any(|(i, r)| r.seq != start + i as u64 + 1)
    {
        return Err(StoreError::Corrupt("gap in session log").into());
    }
    Ok(records)
}

/// Open gates on reset, otherwise latest projections (including closures)
/// changed since previous. Multiple updates to the same gate can coalesce.
#[derive(Debug)]
pub struct InboxPage {
    pub era: StoreEraId,
    pub previous: Option<CommitCursor>,
    pub cursor: CommitCursor,
    pub hints: mmdb::store::ChangeHints,
    pub gates: Vec<(miumiu_core::session::GateId, mmdb::store::GateProjection)>,
}

pub struct Inbox {
    pub(super) reader: Reader,
    pub(super) published: watch::Receiver<CommitCursor>,
    pub(super) after: Option<CommitCursor>,
}

impl Inbox {
    pub async fn next(&mut self) -> Result<InboxPage> {
        self.read(false).await
    }

    /// Refresh a subscriber after a process-local invalidation even if
    /// the durable frontier is unchanged. Never mint a store cursor.
    pub async fn current(&mut self) -> Result<InboxPage> {
        self.read(true).await
    }

    async fn read(&mut self, current: bool) -> Result<InboxPage> {
        loop {
            let frontier = *self.published.borrow_and_update();
            let after = self.after;
            let update = self
                .reader
                .read(move |view| inbox(view, frontier, after, current))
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
    current: bool,
) -> Result<Option<InboxPage>> {
    if view.cursor()? > frontier {
        return Ok(None);
    }
    // A buffered draft cursor can be reused after power loss. Only return
    // cursors that were synced with the underlying facts.
    let hints = view.change_hints()?;
    let cursor = hints.cursor();
    if !current && after == Some(cursor) {
        return Ok(None);
    }
    let floor = view.visibility_epoch()?;
    let previous =
        after.filter(|from| *from >= floor && *from <= cursor && cursor.0 - from.0 <= MAX_REPLAY);
    let mut gates = Vec::new();
    for gate in view.gates() {
        let (id, row) = gate?;
        if previous.map_or(row.gate.answer.is_none(), |from| row.cursor > from) {
            gates.push((id, row));
        }
    }
    gates.sort_by_key(|(id, row)| (row.cursor, *id));
    Ok(Some(InboxPage {
        era: view.era().clone(),
        previous,
        cursor,
        hints,
        gates,
    }))
}
