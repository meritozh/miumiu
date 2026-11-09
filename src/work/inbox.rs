//! Durable notification projection. Work commits append these mutations to the
//! same StateStore batch; reads never infer notifications from a client cache.
use super::{
    contracts::*,
    model::*,
    store::{numbered, WorkStore},
};
use miumiu_core::WorkId;
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::sync::Arc;

pub(super) const NS: &str = "runtime.work_inbox_v1";
pub(super) const META: &str = "meta";
const VERSION: u64 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkSync {
    pub store_identity: String,
    pub change_cursor: u64,
    pub inbox_revision: u64,
}
/// Frozen at submission. The daemon checks this as well as work versions, so a
/// restart between the desktop check and HTTP admission cannot change stores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkStoreBinding {
    pub store_identity: String,
    pub minimum_change_cursor: u64,
}
impl From<&WorkSync> for WorkStoreBinding {
    fn from(sync: &WorkSync) -> Self {
        Self {
            store_identity: sync.store_identity.clone(),
            minimum_change_cursor: sync.change_cursor,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    Created,
    NeedsAnswer,
    Reviewable,
    NeedsRecovery,
    Completed,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationState {
    Pending,
    Informational,
    Resolved,
    Superseded,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotificationTarget {
    Work,
    Attention {
        id: u64,
        revision: u64,
    },
    Delivery {
        version: u64,
    },
    Recovery {
        reason: RecoveryReason,
        revision: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkNotification {
    pub id: u64,
    pub work_id: WorkId,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub work_revision: u64,
    pub kind: NotificationKind,
    pub target: NotificationTarget,
    pub state: NotificationState,
    pub created_at_ms: u64,
    pub read_at_ms: Option<u64>,
}
impl WorkNotification {
    fn unread(&self) -> bool {
        self.read_at_ms.is_none()
            && matches!(
                self.state,
                NotificationState::Pending | NotificationState::Informational
            )
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkNotifications {
    pub page: Page<WorkNotification>,
    /// Coalesced newest notification, independent of the visible page. A page
    /// of older unread items must not hide a new reminder elsewhere in the list.
    pub latest: Option<WorkNotification>,
    pub unread_count: u64,
    /// Stable notification sequence, not a transport sequence or work revision.
    pub high_water: u64,
    pub sync: WorkSync,
    pub goals: std::collections::BTreeMap<WorkId, String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadNotifications {
    Ids {
        ids: Vec<u64>,
    },
    /// Each call processes at most MAX_PAGE_SIZE. Repeating this exact bound
    /// drains only items visible at confirmation time, including after restart.
    Through {
        high_water: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadNotificationsResult {
    pub remaining: bool,
    pub unread_count: u64,
    pub sync: WorkSync,
}
#[derive(Serialize, Deserialize)]
struct Meta {
    version: u64,
    identity: String,
    high_water: u64,
    unread: u64,
    initialized: bool,
    after: Option<String>,
}

pub(super) struct WorkInbox {
    state: Arc<StateStore>,
    changed: tokio::sync::watch::Sender<()>,
}
impl WorkInbox {
    pub(super) fn validate_existing(state: &StateStore) -> WorkResult<bool> {
        let Some(entry) = state.get(NS, META).map_err(WorkError::Storage)? else {
            super::store::require_empty_namespace(state, NS, "missing inbox metadata")?;
            return Ok(false);
        };
        super::store::check_schema_version(&entry.value, VERSION, "work inbox")?;
        let meta: Meta = serde_json::from_value(entry.value)?;
        if uuid::Uuid::parse_str(&meta.identity).is_err() {
            return Err(WorkError::Corrupt("invalid inbox identity".into()));
        }
        Ok(true)
    }

    pub fn open(state: Arc<StateStore>) -> WorkResult<Self> {
        Self::validate_existing(&state)?;
        let inbox = Self {
            state,
            changed: tokio::sync::watch::channel(()).0,
        };
        if inbox.get::<Meta>(META)?.is_none() {
            let meta = Meta {
                version: VERSION,
                identity: uuid::Uuid::new_v4().to_string(),
                high_water: 0,
                unread: 0,
                initialized: false,
                after: None,
            };
            match inbox.state.apply_namespaced(vec![put(META, &meta, 0)?]) {
                Ok(()) | Err(mmdb::core::Error::StateRevisionConflict { .. }) => {}
                Err(e) => return Err(WorkError::Storage(e)),
            }
        }
        inbox.meta()?;
        Ok(inbox)
    }
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }
    pub fn wake(&self) {
        self.changed.send_replace(());
    }

    fn get<T: DeserializeOwned>(&self, key: &str) -> WorkResult<Option<Stored<T>>> {
        self.state
            .get(NS, key)
            .map_err(WorkError::Storage)?
            .map(|entry| {
                Ok(Stored {
                    value: serde_json::from_value(entry.value)?,
                    revision: entry.revision,
                })
            })
            .transpose()
    }
    fn meta(&self) -> WorkResult<Stored<Meta>> {
        let meta = self
            .get::<Meta>(META)?
            .ok_or_else(|| WorkError::Corrupt("missing inbox metadata".into()))?;
        if meta.value.version != VERSION {
            return Err(WorkError::UnsupportedSchema(meta.value.version));
        }
        Ok(meta)
    }
    fn sync_with(&self, store: &WorkStore, meta: &Stored<Meta>) -> WorkResult<WorkSync> {
        Ok(WorkSync {
            store_identity: meta.value.identity.clone(),
            change_cursor: store.change_cursor()?,
            inbox_revision: meta.revision,
        })
    }
    pub fn sync(&self, store: &WorkStore) -> WorkResult<WorkSync> {
        for _ in 0..8 {
            let meta = self.meta()?;
            let sync = self.sync_with(store, &meta)?;
            if self.meta()?.revision == meta.revision {
                return Ok(sync);
            }
        }
        Err(WorkError::Busy)
    }

    /// Runs before admission/driver start. A crash can repeat a page: semantic
    /// identities and the per-work pending set make that repetition idempotent.
    pub fn initialize(&self, store: &WorkStore) -> WorkResult<()> {
        loop {
            let meta = self.meta()?;
            if meta.value.initialized {
                return Ok(());
            }
            let page = store.list(meta.value.after.as_deref(), DEFAULT_PAGE_SIZE)?;
            for work in page.items {
                let writes = self.prepare(store, None, &work, &[], None, true)?;
                if !writes.is_empty() {
                    self.state
                        .apply_namespaced(writes)
                        .map_err(WorkError::Storage)?;
                }
            }
            let mut meta = self.meta()?;
            meta.value.initialized = page.next.is_none();
            meta.value.after = page.next;
            self.state
                .apply_namespaced(vec![put(META, &meta.value, meta.revision)?])
                .map_err(WorkError::Storage)?;
        }
    }

    pub fn prepare_change(
        &self,
        store: &WorkStore,
        previous: Option<&WorkState>,
        change: &Change,
    ) -> WorkResult<Vec<NamespacedStateMutation>> {
        self.prepare(
            store,
            previous,
            &change.state,
            &change.records,
            Some(&change.event),
            false,
        )
    }
    fn prepare(
        &self,
        store: &WorkStore,
        previous: Option<&WorkState>,
        work: &WorkState,
        records: &[RecordChange],
        event: Option<&WorkEventKind>,
        bootstrap: bool,
    ) -> WorkResult<Vec<NamespacedStateMutation>> {
        let mut meta = self.meta()?;
        let slot_key = format!("pending/{}", work.work_id);
        let slots = self.get::<Vec<u64>>(&slot_key)?;
        let mut pending = Vec::new();
        let mut writes = Vec::new();
        for id in slots.as_ref().map_or(&[][..], |s| s.value.as_slice()) {
            let mut item = self
                .get::<WorkNotification>(&item_key(*id))?
                .ok_or_else(|| WorkError::Corrupt("missing pending notification".into()))?;
            if still_pending(&item.value, work) {
                pending.push(item.value);
                continue;
            }
            let unread = item.value.unread();
            item.value.state = if resolved(&item.value, work, records) {
                NotificationState::Resolved
            } else {
                NotificationState::Superseded
            };
            writes.push(put(&item_key(*id), &item.value, item.revision)?);
            if unread {
                writes.push(delete(&unread_key(*id)));
                meta.value.unread = meta
                    .value
                    .unread
                    .checked_sub(1)
                    .ok_or_else(|| WorkError::Corrupt("negative unread count".into()))?;
            }
        }
        let mut additions = Vec::new();
        if !bootstrap && event == Some(&WorkEventKind::Created) {
            additions.push((NotificationKind::Created, NotificationTarget::Work));
        }
        if work.outcome.is_none() {
            if let Some(id) = work.attention {
                let attention = records
                    .iter()
                    .find_map(|r| match r {
                        RecordChange::Attention(a) if a.value.id == id => Some(a.value.clone()),
                        _ => None,
                    })
                    .map(Ok)
                    .unwrap_or_else(|| {
                        store
                            .require::<Attention>(&numbered(work.work_id, "attention", id))
                            .map(|v| v.value)
                    })?;
                additions.push((
                    NotificationKind::NeedsAnswer,
                    NotificationTarget::Attention {
                        id,
                        revision: attention.revision,
                    },
                ));
            }
            if let Some(version) = work.current_delivery {
                additions.push((
                    NotificationKind::Reviewable,
                    NotificationTarget::Delivery { version },
                ));
            }
            for reason in &work.recovery {
                if !pending.iter().any(|n| matches!(n.target, NotificationTarget::Recovery { reason: r, .. } if r == *reason)) {
                    additions.push((NotificationKind::NeedsRecovery, NotificationTarget::Recovery { reason: *reason, revision: work.revision }));
                }
            }
        } else if !bootstrap && previous.is_some_and(|p| p.outcome.is_none()) {
            if let Some(CycleOutcome::Completed { completion }) = &work.outcome {
                if completion.method == CompletionPolicy::OnDelivery {
                    additions.push((
                        NotificationKind::Completed,
                        NotificationTarget::Delivery {
                            version: completion.delivery_version,
                        },
                    ));
                }
            }
        }
        for (kind, target) in additions {
            // Identity binds the semantic fact, never the number of refreshes.
            let identity = blake3::hash(&serde_json::to_vec(&(
                work.work_id,
                work.cycle_no,
                work.spec_revision,
                kind,
                &target,
            ))?)
            .to_hex();
            let identity_key = format!("identity/{identity}");
            if self.get::<u64>(&identity_key)?.is_some() {
                continue;
            }
            meta.value.high_water = meta
                .value
                .high_water
                .checked_add(1)
                .ok_or(WorkError::LimitExceeded)?;
            meta.value.unread = meta
                .value
                .unread
                .checked_add(1)
                .ok_or(WorkError::LimitExceeded)?;
            let item = WorkNotification {
                id: meta.value.high_water,
                work_id: work.work_id,
                cycle_no: work.cycle_no,
                spec_revision: work.spec_revision,
                work_revision: work.revision,
                kind,
                target,
                state: if matches!(
                    kind,
                    NotificationKind::Created | NotificationKind::Completed
                ) {
                    NotificationState::Informational
                } else {
                    NotificationState::Pending
                },
                created_at_ms: work.updated_at_ms,
                read_at_ms: None,
            };
            writes.extend([
                put(&identity_key, &item.id, 0)?,
                put(&item_key(item.id), &item, 0)?,
                put(&all_key(item.id), &item.id, 0)?,
                put(&unread_key(item.id), &item.id, 0)?,
            ]);
            if item.state == NotificationState::Pending {
                pending.push(item);
            }
        }
        let ids = pending.iter().map(|n| n.id).collect::<Vec<_>>();
        if ids != slots.as_ref().map_or(&[][..], |s| s.value.as_slice()) {
            writes.push(put(
                &slot_key,
                &ids,
                slots.as_ref().map_or(0, |s| s.revision),
            )?);
        }
        if !writes.is_empty() {
            writes.push(put(META, &meta.value, meta.revision)?);
        }
        Ok(writes)
    }

    fn ids(&self, unread: bool, after: Option<&str>, limit: usize) -> WorkResult<Page<u64>> {
        let limit = match limit {
            0 => DEFAULT_PAGE_SIZE,
            1..=MAX_PAGE_SIZE => limit,
            _ => return Err(WorkError::LimitExceeded),
        };
        let prefix = if unread { "unread/" } else { "all/" };
        if after.is_some_and(|s| !s.starts_with(prefix) || s.len() > 64) {
            return Err(WorkError::Invalid(
                "notification cursor belongs to another query",
            ));
        }
        let page = self
            .state
            .scan_page_after(
                NS,
                prefix,
                after.map(str::as_bytes),
                limit + 1,
                (limit * 4).min(512),
            )
            .map_err(WorkError::Storage)?;
        let mut rows = page.entries;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = if more {
            rows.last().map(|r| r.key.clone())
        } else {
            page.next_after
        };
        Ok(Page {
            items: rows
                .into_iter()
                .map(|r| serde_json::from_value(r.value).map_err(Into::into))
                .collect::<WorkResult<_>>()?,
            next: next
                .map(String::from_utf8)
                .transpose()
                .map_err(|_| WorkError::Corrupt("invalid inbox cursor".into()))?,
        })
    }
    pub fn list(
        &self,
        store: &WorkStore,
        unread: bool,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<WorkNotifications> {
        for _ in 0..8 {
            let meta = self.meta()?;
            let ids = self.ids(unread, after, limit)?;
            let mut items = Vec::new();
            for id in ids.items {
                items.push(
                    self.get::<WorkNotification>(&item_key(id))?
                        .ok_or(WorkError::NotFound)?
                        .value,
                );
            }
            let latest = self
                .get::<WorkNotification>(&item_key(meta.value.high_water))?
                .map(|item| item.value);
            let sync = self.sync_with(store, &meta)?;
            if self.meta()?.revision == meta.revision {
                return Ok(WorkNotifications {
                    latest,
                    page: Page {
                        items,
                        next: ids.next,
                    },
                    unread_count: meta.value.unread,
                    high_water: meta.value.high_water,
                    sync,
                    goals: Default::default(),
                });
            }
        }
        Err(WorkError::Busy)
    }
    pub fn mark_read(
        &self,
        store: &WorkStore,
        request: &ReadNotifications,
    ) -> WorkResult<ReadNotificationsResult> {
        if matches!(request, ReadNotifications::Ids { ids } if ids.len() > MAX_PAGE_SIZE) {
            return Err(WorkError::LimitExceeded);
        }
        for _ in 0..8 {
            let mut meta = self.meta()?;
            let ids = match request {
                ReadNotifications::Ids { ids } => ids.clone(),
                ReadNotifications::Through { high_water } => {
                    if *high_water > meta.value.high_water {
                        return Err(WorkError::Invalid("notification bound is ahead of store"));
                    }
                    // Unread index is oldest-first, so a bounded prefix suffices.
                    self.ids(true, None, MAX_PAGE_SIZE)?
                        .items
                        .into_iter()
                        .take_while(|id| id <= high_water)
                        .collect()
                }
            };
            let mut writes = Vec::new();
            for id in ids.into_iter().collect::<std::collections::BTreeSet<_>>() {
                let mut item = self
                    .get::<WorkNotification>(&item_key(id))?
                    .ok_or(WorkError::NotFound)?;
                if item.value.read_at_ms.is_some() {
                    continue;
                }
                if item.value.unread() {
                    writes.push(delete(&unread_key(id)));
                    meta.value.unread = meta
                        .value
                        .unread
                        .checked_sub(1)
                        .ok_or_else(|| WorkError::Corrupt("negative unread count".into()))?;
                }
                item.value.read_at_ms = Some(super::engine::now_ms());
                writes.push(put(&item_key(id), &item.value, item.revision)?);
            }
            if !writes.is_empty() {
                writes.push(put(META, &meta.value, meta.revision)?);
                match self.state.apply_namespaced(writes) {
                    Ok(()) => self.wake(),
                    Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                    Err(e) => return Err(WorkError::Storage(e)),
                }
            }
            // A successful earlier write may have lost its acknowledgement.
            self.state.confirm_durable().map_err(WorkError::Storage)?;
            let remaining = match request {
                ReadNotifications::Through { high_water } => self
                    .ids(true, None, 1)?
                    .items
                    .first()
                    .is_some_and(|id| id <= high_water),
                _ => false,
            };
            let meta = self.meta()?;
            return Ok(ReadNotificationsResult {
                remaining,
                unread_count: meta.value.unread,
                sync: self.sync_with(store, &meta)?,
            });
        }
        Err(WorkError::Busy)
    }
}

fn still_pending(item: &WorkNotification, work: &WorkState) -> bool {
    if work.outcome.is_some()
        || item.cycle_no != work.cycle_no
        || item.spec_revision != work.spec_revision
    {
        return false;
    }
    match item.target {
        NotificationTarget::Attention { id, .. } => work.attention == Some(id),
        NotificationTarget::Delivery { version } => work.current_delivery == Some(version),
        NotificationTarget::Recovery { reason, .. } => work.recovery.contains(&reason),
        NotificationTarget::Work => false,
    }
}
fn resolved(item: &WorkNotification, work: &WorkState, records: &[RecordChange]) -> bool {
    if item.cycle_no != work.cycle_no {
        return false;
    }
    match item.target {
        NotificationTarget::Attention { id, .. } => records.iter().any(|r| matches!(r, RecordChange::Attention(a) if a.value.id == id && matches!(a.value.status, AttentionStatus::Answered { .. }))),
        NotificationTarget::Delivery { version } => matches!(&work.outcome, Some(CycleOutcome::Completed { completion }) if completion.delivery_version == version),
        NotificationTarget::Recovery { reason, .. } => work.outcome.is_none() && !work.recovery.contains(&reason),
        NotificationTarget::Work => false,
    }
}
fn item_key(id: u64) -> String {
    format!("item/{id:020}")
}
fn all_key(id: u64) -> String {
    format!("all/{:020}", u64::MAX - id)
}
fn unread_key(id: u64) -> String {
    format!("unread/{id:020}")
}
fn put<T: Serialize>(key: &str, value: &T, revision: u64) -> WorkResult<NamespacedStateMutation> {
    Ok(NamespacedStateMutation::new(
        NS,
        StateMutation::Put {
            key: key.as_bytes().to_vec(),
            value: serde_json::to_value(value)?,
            expected_revision: Some(revision),
        },
    ))
}
fn delete(key: &str) -> NamespacedStateMutation {
    NamespacedStateMutation::new(
        NS,
        StateMutation::Delete {
            key: key.as_bytes().to_vec(),
            expected_revision: None,
        },
    )
}
