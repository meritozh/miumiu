//! Pulling a page, including a process-local settings invalidation, has
//! identical cursor semantics on both transports.
use super::{view, wire, Composition};
use crate::kernel;
use futures::{stream, Stream};
use miumiu_core::session::SessionId;

fn from(app: &Composition, cursor: Option<wire::Cursor>) -> Option<u64> {
    cursor
        .filter(|c| c.era == app.kernel().era().as_str())
        .map(|c| c.cursor)
}

pub(crate) fn session(
    app: &Composition,
    id: SessionId,
    cursor: Option<wire::Cursor>,
) -> impl Stream<Item = kernel::Result<wire::SessionFrame>> + Send + 'static {
    let watch = app.kernel().watch(id, from(app, cursor));
    stream::try_unfold(watch, |mut watch| async move {
        let frame = view::watch(watch.next_with_drafts().await?);
        Ok(Some((frame, watch)))
    })
}

pub(crate) fn inbox(
    app: &Composition,
    cursor: Option<wire::Cursor>,
) -> impl Stream<Item = kernel::Result<wire::InboxFrame>> + Send + 'static {
    let revisions = app.settings_revision();
    let inbox = app
        .kernel()
        .inbox(from(app, cursor).map(mmdb::CommitCursor));
    stream::try_unfold(
        (inbox, revisions, true),
        |(mut inbox, mut revisions, initial)| async move {
            let page = if initial {
                inbox.current().await?
            } else {
                tokio::select! {
                    changed=revisions.changed()=>{
                        changed.map_err(|_|kernel::Error::Stopped)?;
                        inbox.current().await?
                    }
                    page=inbox.next()=>page?,
                }
            };
            let frame = view::inbox(page, *revisions.borrow_and_update());
            Ok(Some((frame, (inbox, revisions, false))))
        },
    )
}
