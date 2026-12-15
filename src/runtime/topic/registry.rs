//! Single owner of per-session topic state, item-to-topic index, active-cap
//! auto-suspension/rehydration, and bounded Active Topics Board rendering.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use miumiu_contracts::topic::{TopicAttention, TopicRecord, TopicRouteSource, TopicStatus};
use miumiu_core::{TopicId, WorkId};
use mmdb::context::RecordPin;
use mmdb::{StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

pub const NS_SESSION_TOPICS: &str = "runtime.session_topics_v1";
pub const MAX_ACTIVE_TOPICS: usize = 8;
pub const AUTO_SUSPEND_IDLE_TURNS: u64 = 16;
pub const MAX_ACTIVE_TOPICS_BOARD_BYTES: usize = 2048;
const MAX_TITLE_BYTES: usize = 80;
const CAS_MAX_RETRIES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTopicsSnapshot {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_topic_id: Option<TopicId>,
    #[serde(default)]
    pub topics: Vec<TopicRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicEvent {
    pub session_id: String,
    pub topic: TopicRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<TopicRouteSource>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TopicPatch {
    pub title: Option<String>,
    /// `Some(None)` clears the override; `Some(Some(id))` sets it.
    pub project_id: Option<Option<String>>,
    /// `Some(None)` clears the override; `Some(Some(path))` sets it.
    pub workspace_root: Option<Option<String>>,
    pub status: Option<TopicStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedSessionTopics {
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    focus_topic_id: Option<TopicId>,
    #[serde(default)]
    turn_counter: u64,
    #[serde(default)]
    topics: Vec<TopicRecord>,
}

impl PersistedSessionTopics {
    fn empty(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            focus_topic_id: None,
            turn_counter: 0,
            topics: Vec::new(),
        }
    }
}

pub struct TopicRegistry {
    state: Arc<StateStore>,
    events: broadcast::Sender<TopicEvent>,
}

impl TopicRegistry {
    pub fn new(state: Arc<StateStore>) -> Arc<Self> {
        let (events, _) = broadcast::channel(512);
        Arc::new(Self { state, events })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TopicEvent> {
        self.events.subscribe()
    }

    pub fn list_topics(&self, session_id: &str) -> Result<SessionTopicsSnapshot> {
        let state = self.load_session(session_id)?.0;
        Ok(SessionTopicsSnapshot {
            session_id: state.session_id,
            focus_topic_id: state.focus_topic_id,
            topics: state.topics,
        })
    }

    pub fn get_topic(&self, session_id: &str, topic_id: TopicId) -> Result<Option<TopicRecord>> {
        let state = self.load_session(session_id)?.0;
        Ok(state.topics.into_iter().find(|t| t.topic_id == topic_id))
    }

    pub fn lookup_item_topic(&self, session_id: &str, item_id: &str) -> Result<Option<TopicId>> {
        if item_id.trim().is_empty() {
            return Ok(None);
        }
        let key = item_key(session_id, item_id);
        let Some(entry) = self.state.get(NS_SESSION_TOPICS, key.as_bytes())? else {
            return Ok(None);
        };
        let topic_id: TopicId = serde_json::from_value(entry.value)
            .context("invalid topic_id persisted in item index")?;
        Ok(Some(topic_id))
    }

    pub fn bind_item(&self, session_id: &str, item_id: &str, topic_id: TopicId) -> Result<()> {
        if item_id.trim().is_empty() {
            return Ok(());
        }
        let key = item_key(session_id, item_id);
        self.state
            .put(NS_SESSION_TOPICS, key.as_bytes(), serde_json::to_value(topic_id)?)?;
        Ok(())
    }

    pub fn bind_items(&self, session_id: &str, item_ids: &[String], topic_id: TopicId) -> Result<()> {
        let value = serde_json::to_value(topic_id)?;
        let mutations: Vec<StateMutation> = item_ids
            .iter()
            .filter(|id| !id.trim().is_empty())
            .map(|item_id| StateMutation::Put {
                key: item_key(session_id, item_id).into_bytes(),
                value: value.clone(),
                expected_revision: None,
            })
            .collect();
        if !mutations.is_empty() {
            self.state.apply(NS_SESSION_TOPICS, mutations)?;
        }
        Ok(())
    }

    pub fn create_topic(
        &self,
        session_id: &str,
        title: String,
        project_id: Option<String>,
        workspace_root: Option<String>,
        source: TopicRouteSource,
    ) -> Result<TopicRecord> {
        let normalized_title = normalize_title(&title);
        let (created, changed) = self.mutate_session(session_id, |state| {
            let now = now_u64();
            state.turn_counter = state.turn_counter.saturating_add(1);
            let record = TopicRecord {
                topic_id: TopicId::new(),
                session_id: session_id.to_string(),
                revision: 1,
                title: normalized_title.clone(),
                status: TopicStatus::Active,
                project_id: project_id.clone(),
                workspace_root: workspace_root.clone(),
                linked_works: Vec::new(),
                pending_attention: None,
                checkpoint_pin: None,
                compacted_through_seq: 0,
                last_turn_seq: state.turn_counter,
                created_at_ts: now,
                updated_at_ts: now,
            };
            let focus_id = record.topic_id;
            state.focus_topic_id = Some(focus_id);
            state.topics.push(record.clone());
            let mut suspended = enforce_active_policy(state, focus_id, None, now);
            suspended.push(record.clone());
            Ok((record, suspended))
        })?;
        self.emit_events(session_id, changed, Some(source));
        Ok(created)
    }

    pub fn touch_topic(
        &self,
        session_id: &str,
        topic_id: TopicId,
        source: TopicRouteSource,
    ) -> Result<TopicRecord> {
        self.touch_topic_with_active_works(session_id, topic_id, source, None)
    }

    pub fn touch_topic_with_active_works(
        &self,
        session_id: &str,
        topic_id: TopicId,
        source: TopicRouteSource,
        active_works: Option<&HashSet<WorkId>>,
    ) -> Result<TopicRecord> {
        let (updated, changed) = self.mutate_session(session_id, |state| {
            let now = now_u64();
            state.turn_counter = state.turn_counter.saturating_add(1);
            let turn_seq = state.turn_counter;
            let Some(topic) = state.topics.iter_mut().find(|t| t.topic_id == topic_id) else {
                bail!("topic '{topic_id}' does not belong to session '{session_id}'");
            };
            if matches!(topic.status, TopicStatus::Suspended | TopicStatus::Resolved) {
                topic.status = TopicStatus::Active;
            }
            topic.last_turn_seq = turn_seq;
            topic.revision = topic.revision.saturating_add(1);
            topic.updated_at_ts = now;
            let snapshot = topic.clone();
            state.focus_topic_id = Some(topic_id);
            let mut changed = enforce_active_policy(state, topic_id, active_works, now);
            changed.push(snapshot.clone());
            Ok((snapshot, changed))
        })?;
        self.emit_events(session_id, changed, Some(source));
        Ok(updated)
    }

    pub fn patch_topic(
        &self,
        session_id: &str,
        topic_id: TopicId,
        patch: TopicPatch,
    ) -> Result<TopicRecord> {
        let (updated, changed) = self.mutate_session(session_id, |state| {
            let now = now_u64();
            let Some(topic) = state.topics.iter_mut().find(|t| t.topic_id == topic_id) else {
                bail!("topic '{topic_id}' does not belong to session '{session_id}'");
            };
            if let Some(title) = &patch.title {
                topic.title = normalize_title(title);
            }
            if let Some(project_id) = &patch.project_id {
                topic.project_id = project_id.clone();
            }
            if let Some(workspace_root) = &patch.workspace_root {
                topic.workspace_root = workspace_root.clone();
            }
            if let Some(status) = patch.status {
                topic.status = status;
                if status == TopicStatus::Resolved {
                    topic.pending_attention = None;
                }
            }
            topic.revision = topic.revision.saturating_add(1);
            topic.updated_at_ts = now;
            let snapshot = topic.clone();
            let mut changed = Vec::new();
            if snapshot.status == TopicStatus::Active {
                changed.extend(enforce_active_policy(state, topic_id, None, now));
            }
            changed.push(snapshot.clone());
            Ok((snapshot, changed))
        })?;
        self.emit_events(session_id, changed, None);
        Ok(updated)
    }

    pub fn update_checkpoint(
        &self,
        session_id: &str,
        topic_id: TopicId,
        pin: RecordPin,
        compacted_through_seq: u64,
    ) -> Result<TopicRecord> {
        let updated = self.mutate_session(session_id, |state| {
            let now = now_u64();
            let Some(topic) = state.topics.iter_mut().find(|t| t.topic_id == topic_id) else {
                bail!("topic '{topic_id}' does not belong to session '{session_id}'");
            };
            topic.checkpoint_pin = Some(pin.clone());
            topic.compacted_through_seq = compacted_through_seq;
            topic.revision = topic.revision.saturating_add(1);
            topic.updated_at_ts = now;
            Ok(topic.clone())
        })?;
        self.emit_events(session_id, vec![updated.clone()], None);
        Ok(updated)
    }

    pub fn link_work(
        &self,
        session_id: &str,
        topic_id: TopicId,
        work_id: WorkId,
    ) -> Result<TopicRecord> {
        let updated = self.mutate_session(session_id, |state| {
            let now = now_u64();
            let Some(topic) = state.topics.iter_mut().find(|t| t.topic_id == topic_id) else {
                bail!("topic '{topic_id}' does not belong to session '{session_id}'");
            };
            if !topic.linked_works.contains(&work_id) {
                topic.linked_works.push(work_id);
                topic.revision = topic.revision.saturating_add(1);
                topic.updated_at_ts = now;
            }
            Ok(topic.clone())
        })?;
        self.emit_events(session_id, vec![updated.clone()], None);
        Ok(updated)
    }

    pub fn set_pending_attention(
        &self,
        session_id: &str,
        topic_id: TopicId,
        attention: Option<TopicAttention>,
        status_override: Option<TopicStatus>,
    ) -> Result<TopicRecord> {
        let updated = self.mutate_session(session_id, |state| {
            let now = now_u64();
            let Some(topic) = state.topics.iter_mut().find(|t| t.topic_id == topic_id) else {
                bail!("topic '{topic_id}' does not belong to session '{session_id}'");
            };
            topic.pending_attention = attention.clone();
            if let Some(status) = status_override {
                topic.status = status;
            } else if attention.is_some() {
                topic.status = TopicStatus::WaitingUser;
            } else if topic.status == TopicStatus::WaitingUser {
                topic.status = TopicStatus::Active;
            }
            topic.revision = topic.revision.saturating_add(1);
            topic.updated_at_ts = now;
            Ok(topic.clone())
        })?;
        self.emit_events(session_id, vec![updated.clone()], None);
        Ok(updated)
    }

    pub fn clear_session(&self, session_id: &str) -> Result<()> {
        let hash = session_hash(session_id);
        self.state
            .replace_prefix(NS_SESSION_TOPICS, format!("session/{hash}/"), Vec::new())?;
        self.state
            .replace_prefix(NS_SESSION_TOPICS, format!("item/{hash}/"), Vec::new())?;
        Ok(())
    }

    fn load_session(&self, session_id: &str) -> Result<(PersistedSessionTopics, u64)> {
        let key = topics_key(session_id);
        let Some(entry) = self.state.get(NS_SESSION_TOPICS, key.as_bytes())? else {
            return Ok((PersistedSessionTopics::empty(session_id), 0));
        };
        let state: PersistedSessionTopics = serde_json::from_value(entry.value)
            .context("corrupt persisted session topics record")?;
        Ok((state, entry.revision))
    }

    fn mutate_session<T>(
        &self,
        session_id: &str,
        mut apply: impl FnMut(&mut PersistedSessionTopics) -> Result<T>,
    ) -> Result<T> {
        let key = topics_key(session_id);
        for _ in 0..CAS_MAX_RETRIES {
            let (mut state, expected_revision) = self.load_session(session_id)?;
            let output = apply(&mut state)?;
            let mutation = StateMutation::Put {
                key: key.as_bytes().to_vec(),
                value: serde_json::to_value(&state)?,
                expected_revision: Some(expected_revision),
            };
            match self.state.apply(NS_SESSION_TOPICS, vec![mutation]) {
                Ok(()) => return Ok(output),
                Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                Err(err) => return Err(err.into()),
            }
        }
        bail!("session topic CAS update conflicted after {CAS_MAX_RETRIES} retries")
    }

    fn emit_events(
        &self,
        session_id: &str,
        topics: Vec<TopicRecord>,
        source: Option<TopicRouteSource>,
    ) {
        for topic in topics {
            let _ = self.events.send(TopicEvent {
                session_id: session_id.to_string(),
                topic,
                source,
            });
        }
    }
}

fn is_protected(topic: &TopicRecord, focus_id: TopicId, active_works: Option<&HashSet<WorkId>>) -> bool {
    if topic.topic_id == focus_id || topic.pending_attention.is_some() {
        return true;
    }
    match active_works {
        Some(active) => topic.linked_works.iter().any(|w| active.contains(w)),
        None => !topic.linked_works.is_empty(),
    }
}

fn enforce_active_policy(
    state: &mut PersistedSessionTopics,
    focus_id: TopicId,
    active_works: Option<&HashSet<WorkId>>,
    now: u64,
) -> Vec<TopicRecord> {
    let mut suspended = Vec::new();
    let current_turn = state.turn_counter;

    // 1. Auto-suspend ordinary Active topics untouched for >= AUTO_SUSPEND_IDLE_TURNS turns.
    for topic in &mut state.topics {
        if topic.status != TopicStatus::Active || is_protected(topic, focus_id, active_works) {
            continue;
        }
        if current_turn.saturating_sub(topic.last_turn_seq) >= AUTO_SUSPEND_IDLE_TURNS {
            topic.status = TopicStatus::Suspended;
            topic.revision = topic.revision.saturating_add(1);
            topic.updated_at_ts = now;
            suspended.push(topic.clone());
        }
    }

    // 2. Enforce MAX_ACTIVE_TOPICS cap on ordinary (unprotected) Active topics.
    let mut ordinary_active_indices: Vec<(usize, u64)> = state
        .topics
        .iter()
        .enumerate()
        .filter(|(_, t)| t.status == TopicStatus::Active && !is_protected(t, focus_id, active_works))
        .map(|(idx, t)| (idx, t.last_turn_seq))
        .collect();

    // Count includes the focus topic itself when focus is unprotected-eligible (focus is Active
    // without pending_attention or active work), so total ordinary active topics never exceed 8.
    let focus_counts_toward_cap = state.topics.iter().any(|t| {
        t.topic_id == focus_id
            && t.status == TopicStatus::Active
            && t.pending_attention.is_none()
            && match active_works {
                Some(active) => !t.linked_works.iter().any(|w| active.contains(w)),
                None => t.linked_works.is_empty(),
            }
    });
    let total_ordinary = ordinary_active_indices.len() + usize::from(focus_counts_toward_cap);
    if total_ordinary > MAX_ACTIVE_TOPICS {
        let excess = total_ordinary - MAX_ACTIVE_TOPICS;
        ordinary_active_indices.sort_by_key(|(_, seq)| *seq);
        for (idx, _) in ordinary_active_indices.into_iter().take(excess) {
            let topic = &mut state.topics[idx];
            topic.status = TopicStatus::Suspended;
            topic.revision = topic.revision.saturating_add(1);
            topic.updated_at_ts = now;
            suspended.push(topic.clone());
        }
    }

    suspended
}

/// Renders the bounded `Active Topics Board` injected via `PromptTarget::Ephemeral`
/// (hard byte ceiling `max_bytes`, default `2048`).
pub fn render_active_topics_board(
    topics: &[TopicRecord],
    focus_topic_id: TopicId,
    presented_works: &HashMap<WorkId, String>,
    max_bytes: usize,
) -> Option<String> {
    let mut siblings: Vec<&TopicRecord> = topics
        .iter()
        .filter(|t| {
            t.topic_id != focus_topic_id
                && matches!(t.status, TopicStatus::Active | TopicStatus::WaitingUser)
        })
        .collect();
    if siblings.is_empty() || max_bytes == 0 {
        return None;
    }
    siblings.sort_by(|a, b| {
        let a_wait = a.status == TopicStatus::WaitingUser || a.pending_attention.is_some();
        let b_wait = b.status == TopicStatus::WaitingUser || b.pending_attention.is_some();
        b_wait
            .cmp(&a_wait)
            .then_with(|| b.last_turn_seq.cmp(&a.last_turn_seq))
    });

    let header = "[Active Topics Board — other active topics in this session]\n";
    if header.len() >= max_bytes {
        return Some(truncate_utf8_bytes(header, max_bytes).to_string());
    }
    let mut out = String::from(header);
    let mut included = 0usize;
    for topic in &siblings {
        let status = match topic.status {
            TopicStatus::Active => "active",
            TopicStatus::WaitingUser => "waiting_user",
            TopicStatus::Suspended => "suspended",
            TopicStatus::Resolved => "resolved",
        };
        let mut line = format!(
            "- topic_id={} title=\"{}\" status={}",
            topic.topic_id,
            sanitize_inline(&topic.title, 60),
            status
        );
        if let Some(project) = &topic.project_id {
            line.push_str(&format!(" project={}", sanitize_inline(project, 32)));
        }
        if !topic.linked_works.is_empty() {
            let works: Vec<String> = topic
                .linked_works
                .iter()
                .map(|wid| match presented_works.get(wid) {
                    Some(ver) => format!("{wid}({ver})"),
                    None => wid.to_string(),
                })
                .collect();
            line.push_str(&format!(" works=[{}]", works.join(",")));
        }
        if let Some(att) = &topic.pending_attention {
            line.push_str(&format!(
                " pending=\"{}\"",
                sanitize_inline(&att.prompt, 80)
            ));
        }
        line.push('\n');
        if out.len() + line.len() > max_bytes {
            break;
        }
        out.push_str(&line);
        included += 1;
    }
    if included == 0 {
        return None;
    }
    let remaining = siblings.len().saturating_sub(included);
    if remaining > 0 {
        let footer = format!("(+{remaining} more topics omitted)\n");
        if out.len() + footer.len() <= max_bytes {
            out.push_str(&footer);
        }
    }
    Some(out)
}

/// Resolves the effective workspace root override and project record for a turn
/// using the single cascade rule: `TopicRecord -> Session Project -> Daemon Default`.
pub fn resolve_effective_workspace_and_project(
    topics: &TopicRegistry,
    store: &crate::runtime::store::RuntimeStore,
    session_id: &str,
    topic_id: Option<TopicId>,
) -> Result<(Option<std::path::PathBuf>, Option<miumiu_contracts::session::ProjectRecord>)> {
    let topic = match topic_id {
        Some(tid) => topics.get_topic(session_id, tid)?,
        None => None,
    };
    let topic_project = match topic.as_ref().and_then(|t| t.project_id.as_deref()) {
        Some(pid) => store.get_project_sync(pid)?,
        None => None,
    };
    let session_project = store.session_project_sync(session_id)?;
    let workspace = topic
        .as_ref()
        .and_then(|t| t.workspace_root.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            topic_project
                .as_ref()
                .and_then(|p| p.workspace_root.as_deref())
                .filter(|s| !s.trim().is_empty())
                .map(std::path::PathBuf::from)
        })
        .or_else(|| {
            session_project
                .as_ref()
                .and_then(|p| p.workspace_root.as_deref())
                .filter(|s| !s.trim().is_empty())
                .map(std::path::PathBuf::from)
        });
    let effective_project = topic_project.or(session_project);
    Ok((workspace, effective_project))
}

pub fn format_title_from_input(text: &str) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("New Topic");
    normalize_title(first_line)
}

pub fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn normalize_title(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return "New Topic".to_string();
    }
    truncate_utf8_bytes(trimmed, MAX_TITLE_BYTES).to_string()
}

fn sanitize_inline(raw: &str, max_bytes: usize) -> String {
    let cleaned = raw
        .replace(['\r', '\n', '"'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    truncate_utf8_bytes(&cleaned, max_bytes).to_string()
}

fn session_hash(session_id: &str) -> String {
    blake3::hash(session_id.as_bytes()).to_hex().to_string()
}

fn topics_key(session_id: &str) -> String {
    format!("session/{}/topics", session_hash(session_id))
}

fn item_key(session_id: &str, item_id: &str) -> String {
    format!("item/{}/{}", session_hash(session_id), item_id)
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}
