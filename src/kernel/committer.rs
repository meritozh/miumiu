//! All physical changes pass through this bounded queue. MMDB reserves
//! the next cursor *in* the transaction. Only its acknowledgement may
//! advance the published frontier, even if a racing reader sees new data.
use super::{ports::Store, supervisor::Supervisor, Error, Result};
use miumiu_core::decide::{ChangeSet, Rejection};
use mmdb::{
    store::memory::{Applied, Mutation},
    CommitCursor, StoreError,
};
use std::{sync::Arc, thread};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::{history, PreviewDigest, PurgeReport, SessionId};

type Patch = Box<dyn FnOnce(serde_json::Value) -> serde_json::Result<serde_json::Value> + Send>;

enum Write {
    PatchSetting(
        super::SettingKey,
        u64,
        Patch,
        oneshot::Sender<Result<Option<super::Setting>>>,
    ),
    Expire(SessionId, u64, u64, oneshot::Sender<Result<()>>),
    Memory(Mutation, u64, oneshot::Sender<Result<Applied>>),
    Title(SessionId, Option<String>, oneshot::Sender<Result<()>>),
    Setting(
        super::SettingKey,
        u64,
        Option<serde_json::Value>,
        oneshot::Sender<Result<u64>>,
    ),
    Batch(
        Option<CommitCursor>,
        Vec<ChangeSet>,
        oneshot::Sender<Result<Vec<ChangeSet>>>,
    ),
    Purge(
        SessionId,
        Option<PreviewDigest>,
        oneshot::Sender<Result<PurgeReport>>,
    ),
}

#[derive(Clone)]
pub(super) struct Committer {
    tx: mpsc::Sender<Write>,
    pub fenced: Arc<std::collections::BTreeSet<SessionId>>,
    pub published: watch::Receiver<CommitCursor>,
    pub visibility: watch::Receiver<CommitCursor>,
    stop: CancellationToken,
}

impl Committer {
    pub fn start(
        store: Arc<dyn Store>,
        supervisor: &Supervisor,
        drivers: super::Drivers,
    ) -> Result<(Self, thread::JoinHandle<()>)> {
        let (changed, visibility) = watch::channel(store.snapshot().visibility_epoch()?);
        let (tx, rx) = mpsc::channel(32);
        let (ready, opened) = std::sync::mpsc::sync_channel(1);
        let stop = supervisor.root.clone();
        let shutdown = stop.clone();
        let thread = thread::Builder::new()
            .name("miumiu-committer".into())
            .spawn(move || {
                // Do not accept commands or expose a cursor until recovery is durable.
                let recovery = super::recovery::recover(&*store, &drivers);
                drop(drivers);
                match recovery {
                    Ok(super::recovery::Recovery { cursor, fenced }) => {
                        let (notify, published) = watch::channel(cursor);
                        if ready.send(Ok((published, fenced))).is_ok() {
                            write_loop(store, rx, notify, changed, shutdown);
                        }
                    }
                    Err(err) => {
                        let _ = ready.send(Err(err));
                    }
                }
            })
            .map_err(StoreError::Io)?;
        let (published, fenced) = match opened.recv().unwrap_or(Err(Error::Stopped)) {
            Ok(published) => published,
            Err(error) => {
                let _ = thread.join();
                return Err(error);
            }
        };
        Ok((
            Self {
                tx,
                fenced: Arc::new(fenced),
                published,
                visibility,
                stop,
            },
            thread,
        ))
    }

    /// Return ownership to the actor for apply only after a successful write.
    pub async fn commit(&self, batch: Vec<ChangeSet>) -> Result<Vec<ChangeSet>> {
        self.commit_at(batch, None).await
    }

    /// A purge and a checked disclosure are serialized by this same writer.
    pub async fn commit_at(
        &self,
        batch: Vec<ChangeSet>,
        expected: Option<CommitCursor>,
    ) -> Result<Vec<ChangeSet>> {
        self.request(|reply| Write::Batch(expected, batch, reply))
            .await
    }

    pub async fn memory(&self, mutation: Mutation, now_ms: u64) -> Result<Applied> {
        self.request(|reply| Write::Memory(mutation, now_ms, reply))
            .await
    }

    pub async fn set_title(&self, id: SessionId, title: Option<String>) -> Result<()> {
        self.request(|reply| Write::Title(id, title, reply)).await
    }

    pub async fn patch_setting(
        &self,
        key: super::SettingKey,
        expected: u64,
        patch: Patch,
    ) -> Result<Option<super::Setting>> {
        self.request(|reply| Write::PatchSetting(key, expected, patch, reply))
            .await
    }

    pub async fn set_setting(
        &self,
        key: super::SettingKey,
        expected: u64,
        value: Option<serde_json::Value>,
    ) -> Result<u64> {
        self.request(|reply| Write::Setting(key, expected, value, reply))
            .await
    }

    pub async fn expire_session(&self, id: SessionId, version: u64, at_ms: u64) -> Result<()> {
        self.request(|reply| Write::Expire(id, version, at_ms, reply))
            .await
    }

    pub async fn purge(
        &self,
        id: SessionId,
        confirm: Option<PreviewDigest>,
    ) -> Result<PurgeReport> {
        self.request(|reply| Write::Purge(id, confirm, reply)).await
    }

    async fn request<T>(
        &self,
        write: impl FnOnce(oneshot::Sender<Result<T>>) -> Write,
    ) -> Result<T> {
        if self.stop.is_cancelled() {
            return Err(Error::Stopped);
        }
        let (reply, ack) = oneshot::channel();
        self.tx
            .send(write(reply))
            .await
            .map_err(|_| Error::Stopped)?;
        ack.await.map_err(|_| Error::Stopped)?
    }
}

fn write_loop(
    store: Arc<dyn Store>,
    mut rx: mpsc::Receiver<Write>,
    notify: watch::Sender<CommitCursor>,
    visibility: watch::Sender<CommitCursor>,
    stop: CancellationToken,
) {
    // Closing the channel or unwinding also fences every surviving worker.
    let _guard = stop.clone().drop_guard();
    while let Some(write) = rx.blocking_recv() {
        if stop.is_cancelled() {
            break;
        }
        match write {
            Write::Batch(expected, batch, reply) => {
                if expected.is_some_and(|epoch| epoch != *visibility.borrow()) {
                    let _ = reply.send(Err(Rejection::Stale.into()));
                    continue;
                }
                let result = match store.commit_tree(&batch) {
                    Ok(cursor) => Ok((Some(cursor), batch)),
                    Err(StoreError::ClaimConflict) => Err(Rejection::Denied.into()),
                    Err(error) => Err(error.into()),
                };
                publish(result, reply, &notify, &stop);
            }
            Write::Memory(mutation, now_ms, reply) => {
                let result = store
                    .commit_memory(&mutation, now_ms)
                    .map_err(Error::request);
                publish(result, reply, &notify, &stop);
            }
            Write::Title(id, title, reply) => {
                let result = store
                    .commit_title(id, title.as_deref())
                    .map(|cursor| (Some(cursor), ()))
                    .map_err(Error::request);
                publish(result, reply, &notify, &stop);
            }
            Write::PatchSetting(key, expected, patch, reply) => {
                let result = patch_setting(&*store, key, expected, patch);
                publish(result, reply, &notify, &stop);
            }
            Write::Setting(key, expected, value, reply) => {
                let result = store
                    .commit_setting(key, expected, value.as_ref())
                    .map(|(cursor, revision)| (Some(cursor), revision))
                    .map_err(Error::request);
                publish(result, reply, &notify, &stop);
            }
            Write::Expire(id, version, at_ms, reply) => {
                let result = history::expire(&*store, id, version, at_ms).map(|cursor| {
                    visibility.send_replace(cursor);
                    (Some(cursor), ())
                });
                publish(result, reply, &notify, &stop);
            }
            Write::Purge(id, confirm, reply) => {
                let result = history::purge(&*store, id, confirm).map(|report| {
                    if report.purged {
                        visibility.send_replace(report.visibility_epoch);
                    }
                    (report.purged.then_some(report.visibility_epoch), report)
                });
                publish(result, reply, &notify, &stop);
            }
        }
    }
}

// Read and merge on the writer. Even a request naming a future revision
// cannot race an intervening commit and overwrite fields it never read.
fn patch_setting(
    store: &dyn Store,
    key: super::SettingKey,
    expected: u64,
    patch: Patch,
) -> Result<(Option<CommitCursor>, Option<super::Setting>)> {
    let Some(row) = store
        .snapshot()
        .setting(key.clone())
        .map_err(Error::request)?
    else {
        return Ok((None, None));
    };
    let value = patch(row.value).map_err(anyhow::Error::from)?;
    let (cursor, revision) = store
        .commit_setting(key, expected, Some(&value))
        .map_err(Error::request)?;
    Ok((Some(cursor), Some(super::Setting { revision, value })))
}

fn publish<T>(
    result: Result<(Option<CommitCursor>, T)>,
    reply: oneshot::Sender<Result<T>>,
    notify: &watch::Sender<CommitCursor>,
    stop: &CancellationToken,
) {
    if matches!(result, Err(Error::Store(_))) {
        stop.cancel();
    }
    let _ = reply.send(result.map(|(cursor, value)| {
        if let Some(cursor) = cursor {
            notify.send_replace(cursor);
        }
        value
    }));
}
