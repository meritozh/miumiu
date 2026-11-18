//! Application-owned work actor on EngineHandle's Tokio runtime. UI entities
//! send bounded requests and retain editing state; this actor owns remote truth.
use super::{
    outbox::{Outbox, PendingOperation, Submission},
    state::*,
};
use crate::{
    daemon::{client::DaemonClient, protocol::DaemonEventPayload},
    work::*,
};
use miumiu_core::WorkId;
use mmdb::{
    context::{PayloadPage, RecordPin},
    native_memory::OperationId,
};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub(crate) struct WorkHandle {
    commands: mpsc::Sender<WorkCommand>,
    snapshots: watch::Receiver<Arc<WorkClientState>>,
}
impl WorkHandle {
    pub(super) fn send(&self, command: WorkCommand) -> Result<(), String> {
        self.commands
            .try_send(command)
            .map_err(|_| "工作请求队列已满或连接已关闭，请稍后重试".into())
    }
    pub(super) fn snapshots(&self) -> watch::Receiver<Arc<WorkClientState>> {
        self.snapshots.clone()
    }
}
#[derive(Clone)]
pub(super) enum WorkCommand {
    Visible(bool),
    Select(WorkId),
    Filter(Option<WorkPhase>),
    Refresh,
    NextList,
    Notifications {
        unread: bool,
        after: Option<String>,
    },
    Read {
        request: ReadNotifications,
        binding: WorkStoreBinding,
    },
    History {
        work: WorkId,
        kind: RecordKind,
        after: Option<String>,
    },
    Execution {
        work: WorkId,
        run: String,
        after: u64,
    },
    Delivery {
        work: WorkId,
        version: u64,
    },
    LoadSpec(SpecRequest, Arc<WorkDetail>),
    Attention {
        work: WorkId,
        id: u64,
    },
    Body {
        work: WorkId,
        pin: RecordPin,
        offset: u64,
        append: bool,
    },
    Export {
        work: WorkId,
        record: ContentRecord,
        target: PathBuf,
        overwrite: bool,
    },
    Submit {
        draft_key: String,
        store_identity: String,
        request: Submission,
    },
    Lookup(OperationId),
    Retry(OperationId),
    AcknowledgeStore,
}
pub(crate) struct WorkChannels {
    commands: mpsc::Receiver<WorkCommand>,
    snapshots: watch::Sender<Arc<WorkClientState>>,
}
pub(crate) fn channel() -> (WorkHandle, WorkChannels) {
    let (commands, rx) = mpsc::channel(64);
    let (tx, snapshots) = watch::channel(Arc::new(WorkClientState::default()));
    (
        WorkHandle {
            commands,
            snapshots,
        },
        WorkChannels {
            commands: rx,
            snapshots: tx,
        },
    )
}
pub(crate) fn startup_failed(channels: &WorkChannels, error: &str) {
    channels.snapshots.send_replace(Arc::new(WorkClientState {
        revision: 1,
        error: Some(error.into()),
        ..Default::default()
    }));
}

enum Signal {
    Connected(u64),
    Changed(u64, WorkSync),
    Resync(u64),
    Disconnected(u64, String),
}
async fn subscribe(client: DaemonClient, tx: mpsc::Sender<Signal>, stop: CancellationToken) {
    let mut generation = 0;
    loop {
        generation += 1;
        let connection = tokio::select! { _ = stop.cancelled() => return, result = client.owned_work_events() => result };
        match connection {
            Ok(mut stream) => {
                if tx.send(Signal::Connected(generation)).await.is_err() {
                    stream.shutdown().await;
                    return;
                }
                let error = loop {
                    let event = tokio::select! { _ = stop.cancelled() => { stream.shutdown().await; return; }, result = stream.recv() => result };
                    let signal = match event {
                        Some(Ok(event)) => match event.payload {
                            DaemonEventPayload::WorkChanged(sync) => {
                                Signal::Changed(generation, sync)
                            }
                            DaemonEventPayload::ResyncRequired => Signal::Resync(generation),
                            _ => continue,
                        },
                        Some(Err(error)) => break error,
                        None => break "工作连接已中断，正在重新连接".into(),
                    };
                    if tx.send(signal).await.is_err() {
                        stream.shutdown().await;
                        return;
                    }
                };
                stream.shutdown().await;
                if tx
                    .send(Signal::Disconnected(generation, error))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(error) => {
                if tx
                    .send(Signal::Disconnected(generation, error.to_string()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        tokio::select! { _ = stop.cancelled() => return, _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
    }
}

enum Answer {
    List {
        phase: Option<WorkPhase>,
        append: bool,
        value: WorkSummaries,
    },
    Form(SpecRequest, ResearchSpec),
    Detail(WorkDetail),
    Inbox(WorkNotifications),
    Changes(Page<WorkEvent, u64>),
    Read(ReadNotificationsResult),
    History(WorkId, RecordKind, HistoryPage),
    Execution(WorkId, crate::daemon::work_wire::WorkExecutionView),
    Delivery(WorkId, Delivery),
    Attention(WorkId, Attention),
    Body {
        work: WorkId,
        pin: RecordPin,
        offset: u64,
        append: bool,
        page: PayloadPage,
        record: ContentRecord,
    },
    Export(WorkId, RecordPin, String),
    Operation {
        id: OperationId,
        store: String,
        status: WorkOperationStatus,
        error: Option<String>,
    },
}
struct ResultEvent {
    key: String,
    sequence: u64,
    generation: u64,
    epoch: u64,
    result: Result<Answer, String>,
}
struct WorkClient {
    client: DaemonClient,
    state: WorkClientState,
    outbox: Outbox,
    requests: tokio::task::JoinSet<ResultEvent>,
    pending: HashMap<String, u64>,
    sequence: u64,
    epoch: u64,
    visible: bool,
    list_dirty: bool,
    detail_dirty: bool,
    inbox_dirty: bool,
    cursor: Option<u64>,
    target: u64,
    changes_retry: Option<(std::time::Instant, String)>,
    suppress_toasts: bool,
    looked_up: HashSet<OperationId>,
    stream_position: Option<WorkSync>,
    reconnect_position: Option<WorkSync>,
}
impl WorkClient {
    fn spawn(
        &mut self,
        key: String,
        future: impl std::future::Future<Output = anyhow::Result<Answer>> + Send + 'static,
    ) -> bool {
        if self.pending.contains_key(&key) {
            return false;
        }
        if self.requests.len() >= 12 {
            self.state.error = Some("工作请求正在处理中，请稍后重试该操作".into());
            return false;
        }
        self.sequence += 1;
        let sequence = self.sequence;
        self.pending.insert(key.clone(), sequence);
        let generation = self.state.generation;
        let epoch = self.epoch;
        self.requests.spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(45), future)
                .await
                .map_err(|_| "工作请求超时；提交结果需要查回".to_string())
                .and_then(|result| result.map_err(|e| e.to_string()));
            ResultEvent {
                key,
                sequence,
                generation,
                epoch,
                result,
            }
        });
        true
    }
    fn list(&mut self, after: Option<String>) -> bool {
        let client = self.client.clone();
        let phase = self.state.phase;
        self.spawn("list".into(), async move {
            let append = after.is_some();
            let mut query = vec![("limit", "50".into())];
            if let Some(phase) = phase {
                query.push((
                    "phase",
                    serde_json::to_value(phase)?
                        .as_str()
                        .unwrap_or_default()
                        .into(),
                ));
            }
            if let Some(after) = after {
                query.push(("after", after));
            }
            Ok(Answer::List {
                phase,
                append,
                value: client.get_json("/v1/work-items/summaries", &query).await?,
            })
        })
    }
    fn inbox(&mut self) -> bool {
        let client = self.client.clone();
        let unread = self.state.unread_only;
        let after = self.state.notice_next.clone();
        self.spawn("inbox".into(), async move {
            let mut query = vec![("limit", "50".into()), ("unread", unread.to_string())];
            if let Some(after) = after {
                query.push(("after", after));
            }
            Ok(Answer::Inbox(
                client.get_json("/v1/work-notifications", &query).await?,
            ))
        })
    }
    fn operation(&mut self, id: OperationId, retry: bool) {
        let Some(saved) = self
            .outbox
            .records()
            .iter()
            .find(|r| r.request.operation() == id)
            .cloned()
        else {
            return;
        };
        if saved.terminal() {
            return;
        }
        if retry && (!self.state.connected || saved.quarantined) {
            self.state.error =
                Some("工作历史发生过替换或回退，此操作仅可查回。请核对当前版本后重新操作".into());
            return;
        }
        if self.state.identity_changed
            || self
                .state
                .sync
                .as_ref()
                .is_none_or(|s| s.store_identity != saved.store_identity)
        {
            self.state.error =
                Some("该操作属于另一份工作存储，已保留待核对；不会发送到当前目录".into());
            return;
        }
        let client = self.client.clone();
        let store = saved.store_identity.clone();
        if self.spawn(format!("operation/{id}"), async move {
            let mut error = None;
            if retry {
                let binding = WorkStoreBinding {
                    store_identity: saved.store_identity.clone(),
                    minimum_change_cursor: saved.minimum_change_cursor,
                };
                let receipt = match &saved.request {
                    Submission::Create(body) => client.work_create_at(body, &binding).await,
                    Submission::Command { work_id, body } => {
                        client.work_command_at(*work_id, body, &binding).await
                    }
                };
                match receipt {
                    Ok(receipt) => {
                        return Ok(Answer::Operation {
                            id,
                            store,
                            status: WorkOperationStatus::Accepted { receipt },
                            error: None,
                        })
                    }
                    Err(e) => error = Some(e.to_string()),
                }
            }
            let status = match client
                .get_json(&format!("/v1/work-operations/{id}"), &[])
                .await
            {
                Ok(status) => status,
                Err(e) => {
                    error = Some(
                        error.map_or_else(|| e.to_string(), |old| format!("{old}；查回失败：{e}")),
                    );
                    WorkOperationStatus::Unknown
                }
            };
            Ok(Answer::Operation {
                id,
                store,
                status,
                error,
            })
        }) {
            self.looked_up.insert(id);
            if let Some(item) = self
                .state
                .operations
                .iter_mut()
                .find(|r| r.request.operation() == id)
            {
                item.busy = true;
                item.error = None;
            }
        }
    }
    fn kick(&mut self) {
        if !self.state.available || !self.state.connected {
            return;
        }
        if self.list_dirty && self.list(None) {
            self.list_dirty = false;
        }
        if self.inbox_dirty && self.inbox() {
            self.inbox_dirty = false;
        }
        if self.detail_dirty && self.visible {
            if let Some(id) = self.state.selected {
                let client = self.client.clone();
                if self.spawn(format!("detail/{id}"), async move {
                    Ok(Answer::Detail(
                        client
                            .get_json(&format!("/v1/work-items/{id}/detail"), &[])
                            .await?,
                    ))
                }) {
                    self.detail_dirty = false;
                }
            }
        }
        let retry_due = self
            .changes_retry
            .as_ref()
            .is_none_or(|(deadline, _)| std::time::Instant::now() >= *deadline);
        if let Some(after) = self
            .cursor
            .filter(|cursor| *cursor < self.target && retry_due)
        {
            let client = self.client.clone();
            self.spawn("changes".into(), async move {
                let result: WorkQueryResult = client
                    .get_json(
                        "/v1/work-items/changes",
                        &[("after", after.to_string()), ("limit", "200".into())],
                    )
                    .await?;
                match result {
                    WorkQueryResult::Events(page) => Ok(Answer::Changes(page)),
                    _ => anyhow::bail!("工作变化响应类型不匹配"),
                }
            });
        }
        let lookup = self
            .state
            .operations
            .iter()
            .filter(|r| !r.terminal() && !self.looked_up.contains(&r.request.operation()))
            .map(|r| r.request.operation())
            .collect::<Vec<_>>();
        for id in lookup {
            self.operation(id, false);
        }
    }
    fn sync(&mut self, sync: &WorkSync, authoritative: bool) {
        // An HTTP projection can overtake an earlier SSE frame. Compare ordered
        // stream positions for rollback detection, not that mixed response order.
        let previous = if authoritative {
            self.stream_position
                .as_ref()
                .or(self.reconnect_position.as_ref())
                .or_else(|| self.outbox.observed())
        } else {
            self.state.sync.as_ref()
        };
        let changed = previous.is_some_and(|old| old.store_identity != sync.store_identity);
        let rewind = authoritative
            && previous.is_some_and(|old| {
                old.change_cursor > sync.change_cursor || old.inbox_revision > sync.inbox_revision
            });
        if changed || rewind {
            self.state.identity_changed = true;
            self.state.reset_projection();
            self.epoch += 1;
            self.cursor = None;
            self.suppress_toasts = true;
            self.list_dirty = true;
            self.detail_dirty = true;
            self.inbox_dirty = true;
            self.state.error = Some(
                "工作数据集或同步位置发生变化。草稿和待查回操作已保留，请核对当前工作后再提交"
                    .into(),
            );
        }
        if changed || rewind || self.state.sync.is_none() {
            self.target = sync.change_cursor;
            self.state.sync = Some(sync.clone());
        } else {
            self.target = self.target.max(sync.change_cursor);
            if let Some(current) = &mut self.state.sync {
                current.change_cursor = current.change_cursor.max(sync.change_cursor);
                current.inbox_revision = current.inbox_revision.max(sync.inbox_revision);
            }
        }
        if let Some(current) = &self.state.sync {
            match self.outbox.observe(current, changed || rewind) {
                Ok(()) => {
                    // Preserve in-flight flags, which intentionally are not
                    // durable and must not authorize replay after a restart.
                    for operation in &mut self.state.operations {
                        if let Some(saved) = self
                            .outbox
                            .records()
                            .iter()
                            .find(|r| r.request.operation() == operation.request.operation())
                        {
                            operation.quarantined = saved.quarantined;
                            if changed || rewind {
                                operation.busy = false;
                            }
                        }
                    }
                }
                Err(error) => {
                    self.state.identity_changed = true;
                    self.state.error = Some(format!("同步位置未能保存，暂时停止提交：{error}"));
                }
            }
        }
    }
    fn signal(&mut self, signal: Signal) {
        match signal {
            Signal::Connected(generation) => {
                self.state.generation = generation;
                self.state.connected = false;
                self.stream_position = None;
                self.changes_retry = None;
                self.reconnect_position = self.outbox.observed().cloned();
                self.state.error = None;
                self.suppress_toasts = true;
                self.list_dirty = true;
                self.inbox_dirty = true;
                self.detail_dirty = true;
                self.looked_up.clear();
            }
            Signal::Changed(generation, sync) if generation == self.state.generation => {
                let inbox_changed = self
                    .state
                    .sync
                    .as_ref()
                    .is_none_or(|s| s.inbox_revision != sync.inbox_revision);
                self.sync(&sync, true);
                self.stream_position = Some(sync.clone());
                self.state.connected = true;
                if self
                    .cursor
                    .is_some_and(|after| sync.change_cursor.saturating_sub(after) > 1000)
                {
                    self.cursor = None;
                    self.state.reset_projection();
                    self.list_dirty = true;
                    self.detail_dirty = true;
                    self.inbox_dirty = true;
                    self.suppress_toasts = true;
                }
                if inbox_changed {
                    self.inbox_dirty = true;
                }
            }
            Signal::Resync(generation) if generation == self.state.generation => {
                self.list_dirty = true;
                self.detail_dirty = true;
                self.inbox_dirty = true;
                self.suppress_toasts = true;
            }
            Signal::Disconnected(generation, error) if generation >= self.state.generation => {
                self.state.generation = generation;
                self.state.connected = false;
                self.state.error = Some(error);
                self.suppress_toasts = true;
            }
            _ => {}
        }
    }
    fn command(&mut self, command: WorkCommand) {
        match command {
            WorkCommand::Visible(visible) => {
                self.visible = visible;
                if visible {
                    self.detail_dirty = true;
                }
            }
            WorkCommand::Select(id) => {
                self.epoch += 1;
                self.state.selected = Some(id);
                self.detail_dirty = true;
                self.state.body = None;
                self.state.delivery = None;
                self.state.attention = None;
                self.state.history = None;
                self.state.execution = None;
            }
            WorkCommand::Filter(phase) => {
                self.epoch += 1;
                self.state.phase = phase;
                self.state.pages.clear();
                self.list_dirty = true;
            }
            WorkCommand::Refresh => {
                self.list_dirty = true;
                self.detail_dirty = true;
                self.inbox_dirty = true;
                self.looked_up.clear();
            }
            WorkCommand::NextList => {
                if let Some(after) = self.state.pages.back().and_then(|p| p.next.clone()) {
                    self.list(Some(after));
                }
            }
            WorkCommand::Notifications { unread, after } => {
                self.epoch += 1;
                self.state.unread_only = unread;
                self.state.notice_next = after;
                self.inbox_dirty = true;
            }
            WorkCommand::Read { request, binding } => {
                if !self.state.connected || self.state.identity_changed {
                    self.state.error = Some("请等待工作连接恢复并核对当前通知".into());
                    return;
                }
                let client = self.client.clone();
                self.spawn("read".into(), async move {
                    let mut result: ReadNotificationsResult = client
                        .read_work_notifications_at(&request, Some(&binding))
                        .await?;
                    // Bound each HTTP transaction; cancellation leaves an honest
                    // partial read operation and repeating the high-water is safe.
                    while result.remaining {
                        result = client
                            .read_work_notifications_at(&request, Some(&binding))
                            .await?;
                    }
                    Ok(Answer::Read(result))
                });
            }
            WorkCommand::History { work, kind, after } => {
                let client = self.client.clone();
                self.epoch += 1;
                self.state.execution = None;
                self.spawn(format!("history/{}", self.epoch), async move {
                    let mut query = vec![("limit", "50".into())];
                    if let Some(after) = after {
                        query.push(("after", after));
                    }
                    let path = format!("/v1/work-items/{work}/{}", kind.path());
                    let page = if kind == RecordKind::Artifacts {
                        HistoryPage::Artifacts(client.get_json(&path, &query).await?)
                    } else {
                        HistoryPage::Facts(client.get_json(&path, &query).await?)
                    };
                    Ok(Answer::History(work, kind, page))
                });
            }
            WorkCommand::Execution { work, run, after } => {
                let client = self.client.clone();
                self.epoch += 1;
                self.spawn(format!("execution/{}", self.epoch), async move {
                    Ok(Answer::Execution(
                        work,
                        client
                            .get_json(
                                &format!("/v1/work-items/{work}/runs/{run}"),
                                &[("after", after.to_string()), ("limit", "50".into())],
                            )
                            .await?,
                    ))
                });
            }
            WorkCommand::Delivery { work, version } => {
                let client = self.client.clone();
                self.epoch += 1;
                self.state.body = None;
                self.spawn(format!("delivery/{version}"), async move {
                    Ok(Answer::Delivery(
                        work,
                        client
                            .get_json(&format!("/v1/work-items/{work}/deliveries/{version}"), &[])
                            .await?,
                    ))
                });
            }
            WorkCommand::Attention { work, id } => {
                let client = self.client.clone();
                self.epoch += 1;
                self.spawn(format!("attention/{id}"), async move {
                    Ok(Answer::Attention(
                        work,
                        client
                            .get_json(&format!("/v1/work-items/{work}/attention/{id}"), &[])
                            .await?,
                    ))
                });
            }
            WorkCommand::Body {
                work,
                pin,
                offset,
                append,
            } => {
                let client = self.client.clone();
                // A new selection invalidates every older body request.
                if !append {
                    self.epoch += 1;
                    self.state.body = None;
                }
                let key = format!("body/{}", self.epoch);
                self.spawn(key, async move {
                    let page = client
                        .post_json(
                            &format!("/v1/work-items/{work}/content/text"),
                            &crate::daemon::work_wire::ContentRequest {
                                pin: pin.clone(),
                                offset,
                                limit: 64 * 1024,
                            },
                        )
                        .await?;
                    let record = client
                        .post_json(&format!("/v1/work-items/{work}/content/metadata"), &pin)
                        .await?;
                    Ok(Answer::Body {
                        work,
                        pin,
                        offset,
                        append,
                        page,
                        record,
                    })
                });
            }
            WorkCommand::LoadSpec(request, detail) => {
                // A newer form must run even when a previous load is in flight.
                // Sequence matching drops the old response, including its errors.
                self.pending.remove("form");
                self.state.form_source = None;
                let client = self.client.clone();
                self.spawn("form".into(), async move {
                    let work = detail.view.work_id;
                    let mut budget = crate::work::MAX_COMMAND_BYTES;
                    let goal = read_field(&client, work, &detail.goal.pin, &mut budget).await?;
                    let mut requirements = Vec::new();
                    for text in &detail.requirements {
                        requirements.push(read_field(&client, work, &text.pin, &mut budget).await?);
                    }
                    let mut constraints = Vec::new();
                    for text in &detail.constraints {
                        constraints.push(read_field(&client, work, &text.pin, &mut budget).await?);
                    }
                    let personal_goal = if let Some(p) = &detail.view.spec.definition.personal_goal
                    {
                        Some(GoalPlanInput {
                            plan: read_field(&client, work, &p.plan, &mut budget).await?,
                            session: p.session.clone(),
                            schedule: p.schedule.clone(),
                            max_rounds: p.max_rounds,
                        })
                    } else {
                        None
                    };
                    let resources = &detail.view.spec.definition.mandate.resources;
                    Ok(Answer::Form(
                        request,
                        ResearchSpec {
                            personal_goal,
                            harness: detail.view.spec.definition.harness.clone(),
                            coding: CodingProject::from_resources(resources).cloned(),
                            goal,
                            requirements,
                            constraints,
                            directories: resources
                                .iter()
                                .filter_map(|r| match r {
                                    WorkResource::Directory { path, .. } => Some(path.clone()),
                                    _ => None,
                                })
                                .collect(),
                            web_origins: resources
                                .iter()
                                .filter_map(|r| match r {
                                    WorkResource::WebOrigin { origin } => Some(origin.clone()),
                                    _ => None,
                                })
                                .collect(),
                            completion: detail.view.spec.definition.completion,
                            budget: detail.view.spec.definition.mandate.budget.clone(),
                        },
                    ))
                });
            }
            WorkCommand::Export {
                work,
                record,
                target,
                overwrite,
            } => {
                if self.state.exporting {
                    return;
                }
                let client = self.client.clone();
                self.state.exported = None;
                self.state.exporting = self.spawn("export".into(), async move {
                    super::export::save(&client, work, &record, &target, overwrite).await?;
                    Ok(Answer::Export(
                        work,
                        record.pin,
                        target.display().to_string(),
                    ))
                });
            }
            WorkCommand::Submit {
                draft_key,
                store_identity,
                request,
            } => {
                if !self.state.connected
                    || self.state.identity_changed
                    || self
                        .state
                        .sync
                        .as_ref()
                        .is_none_or(|s| s.store_identity != store_identity)
                {
                    self.state.error =
                        Some("连接或工作存储已变化，请刷新并核对所见版本后再提交".into());
                    return;
                }
                let id = request.operation();
                if let Some(previous) = self
                    .state
                    .operations
                    .iter()
                    .find(|r| r.request.operation() == id)
                {
                    if previous.request.semantic_key() != request.semantic_key() {
                        self.state.error = Some("操作身份已用于不同的请求".into());
                        return;
                    }
                    if previous.quarantined {
                        self.state.error =
                            Some("原请求所属历史已变化，请核对当前版本后重新操作".into());
                        return;
                    }
                    if previous.busy || previous.terminal() {
                        return;
                    }
                    self.operation(id, true);
                    return;
                }
                let operation = PendingOperation {
                    store_identity,
                    minimum_change_cursor: self.state.sync.as_ref().map_or(0, |s| s.change_cursor),
                    draft_key,
                    request,
                    outcome: None,
                    quarantined: false,
                    busy: false,
                    error: None,
                };
                match self.outbox.remember(operation) {
                    Ok(()) => {
                        self.state.operations = self.outbox.records().to_vec();
                        self.operation(id, true);
                    }
                    Err(error) => {
                        self.state.error = Some(format!("未发送：无法保存待查回操作。{error}"))
                    }
                }
            }
            WorkCommand::Lookup(id) => self.operation(id, false),
            WorkCommand::Retry(id) => self.operation(id, true),
            WorkCommand::AcknowledgeStore => {
                if !self.state.connected {
                    return;
                }
                if let Some(sync) = &self.state.sync {
                    match self.outbox.observe(sync, true) {
                        Ok(()) => {
                            self.state.operations = self.outbox.records().to_vec();
                            self.state.identity_changed = false;
                            self.state.error = None;
                            self.looked_up.clear();
                        }
                        Err(error) => {
                            self.state.error =
                                Some(format!("核对结果未能持久保存，仍不能提交：{error}"))
                        }
                    }
                }
            }
        }
    }
    fn result(&mut self, event: ResultEvent) {
        if self.pending.get(&event.key) != Some(&event.sequence) {
            return;
        }
        self.pending.remove(&event.key);
        if event.generation != self.state.generation || event.epoch != self.epoch {
            if !matches!(
                event.result,
                Ok(Answer::Operation { .. } | Answer::Export(..) | Answer::Read(_))
            ) {
                self.list_dirty = true;
                self.detail_dirty = true;
                self.inbox_dirty = true;
                return;
            }
        }
        let answer = match event.result {
            Ok(answer) => answer,
            Err(error) => {
                if event.key == "changes" {
                    self.changes_retry = Some((
                        std::time::Instant::now() + Duration::from_secs(15),
                        error.clone(),
                    ));
                }
                if event.key == "export" {
                    self.state.exporting = false;
                }
                if let Some(operation) = event.key.strip_prefix("operation/") {
                    for item in &mut self.state.operations {
                        if item.request.operation().to_string() == operation {
                            item.busy = false;
                            item.error = Some(error.clone());
                        }
                    }
                }
                self.state.error = Some(error);
                return;
            }
        };
        match answer {
            Answer::List {
                phase,
                append,
                value,
            } => {
                if phase != self.state.phase {
                    return;
                }
                self.sync(&value.sync, false);
                if self.cursor.is_none() {
                    self.cursor = Some(value.sync.change_cursor);
                }
                if !append {
                    self.state.pages.clear();
                }
                let mut page = value.page;
                if append {
                    let existing: HashSet<_> = self
                        .state
                        .pages
                        .iter()
                        .flat_map(|p| p.items.iter().map(|s| s.work_id))
                        .collect();
                    page.items.retain(|s| !existing.contains(&s.work_id));
                }
                self.state.pages.push_back(page);
                while self.state.pages.len() > MAX_LIST_PAGES {
                    self.state.pages.pop_front();
                }
            }
            Answer::Form(request, spec) => {
                if self
                    .state
                    .sync
                    .as_ref()
                    .is_some_and(|sync| sync.store_identity == request.store)
                {
                    self.state.form_source = Some((request, spec));
                }
            }
            Answer::Detail(detail) => {
                self.sync(&detail.sync, false);
                self.state.apply_detail(detail);
            }
            Answer::Inbox(value) => {
                let high_water = self
                    .state
                    .notifications
                    .as_ref()
                    .map_or(value.high_water, |v| v.high_water);
                if !self.suppress_toasts {
                    self.state.toast = value
                        .latest
                        .as_ref()
                        .filter(|n| {
                            n.id > high_water
                                && n.read_at_ms.is_none()
                                && matches!(
                                    n.state,
                                    NotificationState::Pending | NotificationState::Informational
                                )
                        })
                        .cloned();
                }
                self.sync(&value.sync, false);
                self.state.notifications = Some(value);
                if self.cursor.is_some_and(|cursor| cursor >= self.target) {
                    self.suppress_toasts = false;
                }
            }
            Answer::Changes(page) => {
                if let Some((_, message)) = self.changes_retry.take() {
                    if self.state.error.as_ref() == Some(&message) {
                        self.state.error = None;
                    }
                }
                let cursor = page.items.last().map(|e| e.change_cursor).or(page.next);
                if !page.items.is_empty() {
                    self.list_dirty = true;
                    self.inbox_dirty = true;
                    if page
                        .items
                        .iter()
                        .any(|e| Some(e.work_id) == self.state.selected)
                    {
                        self.detail_dirty = true;
                    }
                }
                // Projection invalidation is applied before advancing the cursor.
                self.cursor = Some(cursor.unwrap_or(self.target));
            }
            Answer::Read(result) => {
                self.sync(&result.sync, false);
                self.inbox_dirty = true;
            }
            Answer::History(id, kind, page) if Some(id) == self.state.selected => {
                self.state.history = Some((id, kind, page))
            }
            Answer::Execution(id, execution) if Some(id) == self.state.selected => {
                self.state.execution = Some((id, execution))
            }
            Answer::Delivery(id, delivery) if Some(id) == self.state.selected => {
                self.state.delivery = Some((id, delivery))
            }
            Answer::Attention(id, attention) if Some(id) == self.state.selected => {
                self.state.attention = Some((id, attention))
            }
            Answer::Body {
                work,
                pin,
                offset,
                append,
                page,
                record,
            } if Some(work) == self.state.selected => {
                if append {
                    if let Some(body) = self
                        .state
                        .body
                        .as_mut()
                        .filter(|b| b.work_id == work && b.pin == pin)
                    {
                        body.append(offset, page);
                    }
                } else {
                    self.state.body = Some(BodyPreview {
                        work_id: work,
                        pin,
                        start: offset,
                        bytes: page.bytes,
                        next: page.next_offset,
                        total: page.total_bytes,
                        record,
                    });
                }
            }
            Answer::Export(work, pin, path) => {
                self.state.exporting = false;
                self.state.exported = Some((work, pin, path));
            }
            Answer::Operation {
                id,
                store,
                status,
                error,
            } => {
                if !self.state.connected
                    || self.state.identity_changed
                    || self
                        .state
                        .sync
                        .as_ref()
                        .is_none_or(|s| s.store_identity != store)
                {
                    if let Some(item) = self
                        .state
                        .operations
                        .iter_mut()
                        .find(|r| r.request.operation() == id)
                    {
                        item.busy = false;
                    }
                    self.state.error = Some("操作回执来自先前的数据集，已保留待核对".into());
                    return;
                }
                if let Some(mut operation) = self
                    .outbox
                    .records()
                    .iter()
                    .find(|r| r.request.operation() == id)
                    .cloned()
                {
                    operation.outcome = Some(status);
                    operation.error = error;
                    operation.busy = false;
                    match self.outbox.remember(operation.clone()) {
                        Ok(()) => {
                            self.state.operations = self.outbox.records().to_vec();
                        }
                        Err(error) => {
                            operation.error = Some(format!("已收到回执，但本地保存失败：{error}"));
                            if let Some(v) = self
                                .state
                                .operations
                                .iter_mut()
                                .find(|r| r.request.operation() == id)
                            {
                                *v = operation;
                            }
                        }
                    }
                    self.list_dirty = true;
                    self.detail_dirty = true;
                    self.inbox_dirty = true;
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn unavailable_reason(
    bootstrap: &crate::daemon::protocol::DaemonBootstrap,
    config_path: &str,
) -> Option<String> {
    if bootstrap
        .feature_snapshot
        .contains_feature_id(crate::features::ORCHESTRATION_WORK)
    {
        return None;
    }
    if !bootstrap.compiled_features.is_empty()
        && !bootstrap
            .compiled_features
            .iter()
            .any(|id| id == crate::features::ORCHESTRATION_WORK)
    {
        return Some(format!("当前 {} 构建未包含工作能力。\n使用支持工作的 standard 或 research 构建后，再明确升级现有配置。\n配置文件：{config_path}", bootstrap.bundle_name));
    }
    let profile = &bootstrap.feature_snapshot;
    let prefix = if bootstrap.compiled_features.is_empty() {
        "当前服务未启用工作能力；此版本未提供构建能力清单，请先确认服务使用支持工作的构建。\n"
    } else {
        ""
    };
    Some(format!("{prefix}配置方案“{}”（修订 {}）尚未授权工作能力。\n配置文件：{config_path}\n在该方案的 features 中加入下面的条目，并将 revision 加一。保存后明确重启服务生效；已有工作仍需明确继续。\n\n{{\"id\":\"orchestration/work\",\"feature\":\"orchestration/work\",\"config\":null}}", profile.profile_id, profile.profile_revision))
}

pub(crate) async fn run(
    client: DaemonClient,
    root: String,
    unavailable_reason: Option<String>,
    channels: WorkChannels,
    stop: CancellationToken,
) {
    let WorkChannels {
        mut commands,
        snapshots,
    } = channels;
    let mut state = WorkClientState {
        // A window can already be displaying the revision-zero startup state.
        // Even an actor that exits before polling must publish a newer snapshot.
        revision: 1,
        available: unavailable_reason.is_none(),
        unavailable_reason,
        unread_only: true,
        ..Default::default()
    };
    let outbox = match Outbox::open(&root) {
        Ok(outbox) => outbox,
        Err(error) => {
            state.error = Some(error.to_string());
            snapshots.send_replace(Arc::new(state));
            return;
        }
    };
    state.operations = outbox.records().to_vec();
    if !state.available {
        snapshots.send_replace(Arc::new(state));
        return;
    }
    let mut actor = WorkClient {
        client: client.clone(),
        state,
        outbox,
        requests: tokio::task::JoinSet::new(),
        pending: HashMap::new(),
        sequence: 0,
        epoch: 0,
        visible: false,
        list_dirty: true,
        detail_dirty: true,
        inbox_dirty: true,
        cursor: None,
        target: 0,
        changes_retry: None,
        suppress_toasts: true,
        looked_up: HashSet::new(),
        stream_position: None,
        reconnect_position: None,
    };
    let (signals, mut incoming) = mpsc::channel(32);
    let subscription = tokio::spawn(subscribe(client, signals, stop.clone()));
    let mut refresh = tokio::time::interval(Duration::from_secs(15));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        actor.kick();
        actor.state.loading = !actor.pending.is_empty();
        actor.state.revision += 1;
        snapshots.send_replace(Arc::new(actor.state.clone()));
        tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            Some(command) = commands.recv() => actor.command(command),
            Some(signal) = incoming.recv() => actor.signal(signal),
            Some(result) = actor.requests.join_next(), if !actor.requests.is_empty() => match result { Ok(event) => actor.result(event), Err(error) => actor.state.error = Some(error.to_string()) },
            _ = refresh.tick() => if actor.visible { actor.detail_dirty = true; },
            else => break,
        }
    }
    stop.cancel();
    let _ = subscription.await;
    actor.requests.abort_all();
    while actor.requests.join_next().await.is_some() {}
}

async fn read_field(
    client: &DaemonClient,
    work: WorkId,
    pin: &RecordPin,
    budget: &mut usize,
) -> anyhow::Result<String> {
    let mut bytes = Vec::new();
    let mut offset = 0;
    loop {
        let page: PayloadPage = client
            .post_json(
                &format!("/v1/work-items/{work}/content/text"),
                &crate::daemon::work_wire::ContentRequest {
                    pin: pin.clone(),
                    offset,
                    limit: 64 * 1024,
                },
            )
            .await?;
        anyhow::ensure!(
            page.bytes.len() <= *budget,
            "完整工作定义超过编辑上限，请分项补充要求"
        );
        *budget -= page.bytes.len();
        bytes.extend(page.bytes);
        match page.next_offset {
            Some(next) if next > offset => offset = next,
            Some(_) => anyhow::bail!("原文读取没有推进"),
            None => break,
        }
    }
    Ok(String::from_utf8(bytes)?)
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
