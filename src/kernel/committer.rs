//! All physical changes pass through this bounded queue. MMDB reserves
//! the next cursor *in* the transaction. Only its acknowledgement may
//! advance the published frontier, even if a racing reader sees new data.
use super::{ports::Store, supervisor::Supervisor, Error, Result};
use miumiu_core::{
    decide::{ChangeSet, Rejection},
    entry::{Entry, ResourceClaim},
    session::{SessionId, Turn},
};
use mmdb::{CommitCursor, StoreError};
use std::{sync::Arc, thread};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

struct Write {
    batch: Vec<ChangeSet>,
    reply: oneshot::Sender<Result<Vec<ChangeSet>>>,
}

#[derive(Clone)]
pub(super) struct Committer {
    tx: mpsc::Sender<Write>,
    pub published: watch::Receiver<CommitCursor>,
    stop: CancellationToken,
}

impl Committer {
    pub fn start(
        store: Arc<dyn Store>,
        supervisor: &Supervisor,
        drivers: super::Drivers,
    ) -> Result<(Self, thread::JoinHandle<()>)> {
        let (tx, rx) = mpsc::channel(32);
        let (ready, opened) = std::sync::mpsc::sync_channel(1);
        let stop = supervisor.root.clone();
        let shutdown = stop.clone();
        let thread = thread::Builder::new()
            .name("miumiu-committer".into())
            .spawn(move || {
                // Do not accept commands or expose a cursor until recovery is durable.
                let cursor = super::recovery::recover(&*store, &drivers);
                drop(drivers);
                match cursor {
                    Ok(cursor) => {
                        let (notify, published) = watch::channel(cursor);
                        if ready.send(Ok(published)).is_ok() {
                            write_loop(store, rx, notify, shutdown);
                        }
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                    }
                }
            })
            .map_err(StoreError::Io)?;
        let published = match opened.recv().unwrap_or(Err(Error::Stopped)) {
            Ok(published) => published,
            Err(error) => {
                let _ = thread.join();
                return Err(error);
            }
        };
        Ok((
            Self {
                tx,
                published,
                stop,
            },
            thread,
        ))
    }

    /// Return ownership to the actor for apply only after a successful write.
    pub async fn commit(&self, batch: Vec<ChangeSet>) -> Result<Vec<ChangeSet>> {
        if self.stop.is_cancelled() {
            return Err(Error::Stopped);
        }
        let (reply, ack) = oneshot::channel();
        self.tx
            .send(Write { batch, reply })
            .await
            .map_err(|_| Error::Stopped)?;
        ack.await.map_err(|_| Error::Stopped)?
    }
}

fn write_loop(
    store: Arc<dyn Store>,
    mut rx: mpsc::Receiver<Write>,
    notify: watch::Sender<CommitCursor>,
    stop: CancellationToken,
) {
    // Closing the channel or unwinding also fences every surviving worker.
    let _guard = stop.clone().drop_guard();
    while let Some(Write { batch, reply }) = rx.blocking_recv() {
        if stop.is_cancelled() {
            break;
        }
        match commit(&*store, &batch) {
            Err(Error::Rejected(reason)) => {
                let _ = reply.send(Err(reason.into()));
            }
            Ok(cursor) => {
                notify.send_replace(cursor);
                // A client disconnect is not a rollback or a stop command.
                let _ = reply.send(Ok(batch));
            }
            Err(error) => {
                stop.cancel();
                let _ = reply.send(Err(error));
                break;
            }
        }
    }
}

// Cross-tree admission and the physical write cannot be interleaved by
// another actor. A busy resource is an ordinary refusal, not store failure.
fn commit(store: &dyn Store, batch: &[ChangeSet]) -> Result<CommitCursor> {
    for change in batch {
        for record in &change.entries {
            let Entry::Intent(intent) = &record.entry else {
                continue;
            };
            let Some(wanted) = &intent.claim else {
                continue;
            };
            check_claim(store, (change.session, record.turn), wanted)?;
        }
    }
    Ok(store.commit_tree(batch)?)
}

fn check_claim(store: &dyn Store, owner: (SessionId, Turn), wanted: &ResourceClaim) -> Result<()> {
    for claim in store.snapshot().claims() {
        let claim = claim?;
        if owner != (claim.session, claim.turn) && wanted.overlaps(&claim.resource) {
            return Err(Rejection::Denied.into());
        }
    }
    Ok(())
}
