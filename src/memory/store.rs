use crate::llm::types::ChatMessage;
use crate::mcp::client::{McpConnectionStatus, McpToolInfo};
use crate::memory::types::{
    CompleteDreamRunInput, DreamRun, DreamRunStatus, EvolutionAction, EvolutionActionType,
    JudgeScores, MemoryAudit, MemoryCandidate, MemoryKind, MemoryRecord, MemoryStatus, MemoryTier,
};
use crate::runtime::conversation::{
    ConversationDisposition, ConversationItemContent, ConversationStatus, ConversationTurnRecord,
};
use crate::skills::SkillPackage;
use mmdb::core::{Edge, MemoryState, NodeKind};
use mmdb::{Database, NodeBuilder, RecallRequest, StateMutation};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use ulid::Ulid;

const NS_EVOLUTION: &str = "memory.evolution";
const NS_DREAM_RUNS: &str = "memory.dream_runs";
const NS_AUDIT: &str = "memory.audit";
const NS_CHAT_SESSIONS: &str = "runtime.chat_sessions";
const NS_CHAT_TURNS: &str = "runtime.chat_turns";
const NS_CHAT_MESSAGES: &str = "runtime.chat_messages";
const NS_TOOL_CALLS: &str = "runtime.tool_calls";
const NS_CONVERSATION_TURNS: &str = "runtime.conversation_turns";
const NS_MCP_SERVERS: &str = "runtime.mcp_servers";
const NS_MCP_TOOLS: &str = "runtime.mcp_tools";
const NS_SKILLS: &str = "runtime.skills";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatTurnEntry {
    pub turn_id: String,
    pub session_id: String,
    pub status: String,
    pub error: Option<String>,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSessionSummary {
    pub session_id: String,
    pub title: String,
    pub preview: String,
    pub source: String,
    pub status: String,
    pub turn_count: usize,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallEntry {
    pub tool_call_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub tool_name: String,
    pub arguments_json: Option<String>,
    pub result_json: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChatSessionRecord {
    session_id: String,
    title: Option<String>,
    source: String,
    first_user: String,
    last_assistant: String,
    last_status: String,
    turn_count: usize,
    created_at_ts: u64,
    updated_at_ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredMessage {
    turn_id: String,
    message: ChatMessage,
}

pub struct MemoryStore {
    db: Arc<Database>,
    pub(crate) semantic_mutation_lock: tokio::sync::Mutex<()>,
    last_episode_at_ms: AtomicI64,
}

impl MemoryStore {
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            semantic_mutation_lock: tokio::sync::Mutex::new(()),
            last_episode_at_ms: AtomicI64::new(chrono::Utc::now().timestamp_millis()),
        }
    }

    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    pub async fn upsert_record(&self, record: &MemoryRecord) -> anyhow::Result<()> {
        let _guard = self.semantic_mutation_lock.lock().await;
        self.upsert_record_unlocked(record).await
    }

    pub(crate) async fn upsert_record_unlocked(&self, record: &MemoryRecord) -> anyhow::Result<()> {
        let mut node = NodeBuilder::new(NodeKind::Fact)
            .id(memory_node_id(&record.memory_id))
            .text(record.content.clone())
            .created_at(record.first_seen_at_ts)
            .metadata("miumiu_record", serde_json::to_value(record)?)
            .build();
        node.metadata.insert(
            crate::memory::semantic::META_SCOPE.to_string(),
            json!(crate::memory::semantic::SCOPE_USER_FACT),
        );
        node.metadata.insert(
            crate::memory::semantic::META_CONTENT_FINGERPRINT.to_string(),
            json!(record
                .content_fingerprint
                .clone()
                .unwrap_or_else(|| crate::memory::semantic::content_fingerprint(&record.content))),
        );
        if let Some(memory_key) = &record.memory_key {
            node.metadata.insert(
                crate::memory::semantic::META_MEMORY_KEY.to_string(),
                json!(memory_key),
            );
        }
        node.metadata.insert(
            crate::memory::semantic::META_TIER.to_string(),
            json!(record.tier.to_string()),
        );
        node.metadata.insert(
            crate::memory::semantic::META_STATUS.to_string(),
            json!(record.status.to_string()),
        );
        node.updated_at_ms = record.last_seen_at_ts;
        node.state = memory_state(record.status);
        node.valid_to_ms = if node.state == MemoryState::Active {
            None
        } else {
            Some(record.last_seen_at_ts)
        };
        let report = self.db.ingest(node).await?;
        let mut evidence_ids = record.evidence_event_ids.clone();
        if let Some(origin) = &record.origin_event_id {
            evidence_ids.push(origin.clone());
        }
        evidence_ids.sort();
        evidence_ids.dedup();
        let existing_evidence = self
            .db
            .neighbours_out(report.node_id, Some("derived_from"))?
            .into_iter()
            .map(|edge| edge.dst)
            .collect::<std::collections::BTreeSet<_>>();
        for source_id in evidence_ids
            .into_iter()
            .filter_map(|id| id.parse::<Ulid>().ok())
            .filter(|id| !existing_evidence.contains(id))
        {
            let Some(source) = self.db.get(source_id)? else {
                continue;
            };
            self.db.add_edge(Edge {
                src: report.node_id,
                dst: source_id,
                label: "derived_from".to_string(),
                weight: 1.0,
                created_at_ms: source.created_at_ms,
                metadata: BTreeMap::new(),
                revision: 1,
                valid_from_ms: Some(source.created_at_ms),
                valid_to_ms: None,
                evidence: vec![source_id],
            })?;
        }
        Ok(())
    }

    pub async fn get_record(&self, memory_id: &str) -> anyhow::Result<Option<MemoryRecord>> {
        self.db
            .get(memory_node_id(memory_id))?
            .map(node_record)
            .transpose()
    }

    pub async fn list_records(
        &self,
        tier: Option<MemoryTier>,
        status: Option<MemoryStatus>,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let mut records = self.all_records()?;
        records.retain(|record| {
            tier.is_none_or(|value| record.tier == value)
                && status.is_none_or(|value| record.status == value)
        });
        records.sort_by_key(|record| std::cmp::Reverse(record.last_seen_at_ts));
        Ok(records)
    }

    pub async fn list_all_active(&self) -> anyhow::Result<Vec<MemoryRecord>> {
        self.list_records(None, Some(MemoryStatus::Active)).await
    }

    pub async fn update_status(&self, memory_id: &str, status: MemoryStatus) -> anyhow::Result<()> {
        let _guard = self.semantic_mutation_lock.lock().await;
        if let Some(mut record) = self.get_record(memory_id).await? {
            record.status = status;
            record.last_seen_at_ts = chrono::Utc::now().timestamp_millis();
            self.upsert_record_unlocked(&record).await?;
        }
        Ok(())
    }

    pub async fn update_tier(&self, memory_id: &str, tier: MemoryTier) -> anyhow::Result<()> {
        let _guard = self.semantic_mutation_lock.lock().await;
        if let Some(mut record) = self.get_record(memory_id).await? {
            record.tier = tier;
            record.last_seen_at_ts = chrono::Utc::now().timestamp_millis();
            self.upsert_record_unlocked(&record).await?;
        }
        Ok(())
    }

    pub async fn fts_search(
        &self,
        query: &str,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let limit = limit.unwrap_or(20);
        let mut request = RecallRequest::new(query);
        request.limit = limit;
        request.candidate_limit = limit.saturating_mul(5).max(limit);
        request.filter.kinds = vec![NodeKind::Fact];
        let recall = self.db.recall(request).await?;
        Ok(recall
            .evidence
            .into_iter()
            .filter_map(|evidence| node_record(evidence.node).ok())
            .filter(|record| record.status == MemoryStatus::Active)
            .take(limit)
            .collect())
    }

    pub async fn write_memory(
        &self,
        content: impl Into<String>,
        source_type: impl Into<String>,
    ) -> anyhow::Result<String> {
        let content = content.into();
        let candidate = MemoryCandidate {
            metadata: crate::memory::extractor::infer_memory_key(&content)
                .map(|memory_key| {
                    std::iter::once(("memory_key".to_string(), json!(memory_key))).collect()
                })
                .unwrap_or_default(),
            content,
            summary: None,
            kind: MemoryKind::User,
            source_type: source_type.into(),
            source_session_id: None,
        };
        let outcome = self
            .remember_candidate(
                &candidate,
                &JudgeScores {
                    importance_score: 0.5,
                    core_identity_score: 0.0,
                    contradiction_risk: 0.0,
                    confidence: 0.8,
                },
                "direct",
                None,
            )
            .await?;
        Ok(outcome.memory_id)
    }

    pub async fn write_episode(
        &self,
        content: impl Into<String>,
        session_id: &str,
        turn_id: &str,
    ) -> anyhow::Result<String> {
        let id = Ulid::new();
        let created_at_ms = self.next_episode_timestamp();
        let node = NodeBuilder::new(NodeKind::Episode)
            .id(id)
            .text(content)
            .created_at(created_at_ms)
            .metadata("session_id", json!(session_id))
            .metadata("turn_id", json!(turn_id))
            .metadata("source", json!("chat"))
            .build();
        self.db.ingest(node).await?;
        Ok(id.to_string())
    }

    fn next_episode_timestamp(&self) -> i64 {
        let wall_clock = chrono::Utc::now().timestamp_millis();
        let mut current = self.last_episode_at_ms.load(Ordering::Relaxed);
        loop {
            let next = wall_clock.max(current.saturating_add(1));
            match self.last_episode_at_ms.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(observed) => current = observed,
            }
        }
    }

    pub async fn record_evolution_action(&self, action: &EvolutionAction) -> anyhow::Result<()> {
        self.put_state(NS_EVOLUTION, action.action_id.as_bytes(), action)?;
        self.record_audit(
            action.session_id.as_deref().unwrap_or("system"),
            None,
            "evolution_action",
            action.memory_id.as_deref(),
            Some(json!({
                "action_type": action.action_type.to_string(),
                "action_id": action.action_id,
            })),
        )
        .await;
        Ok(())
    }

    pub async fn record_audit(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        audit_type: &str,
        memory_id: Option<&str>,
        detail: Option<Value>,
    ) {
        let audit = MemoryAudit {
            audit_id: Ulid::new().to_string(),
            session_id: session_id.to_string(),
            turn_id: turn_id.map(str::to_string),
            audit_type: audit_type.to_string(),
            memory_id: memory_id.map(str::to_string),
            detail_json: detail.and_then(|value| serde_json::to_string(&value).ok()),
            created_at_ts: chrono::Utc::now().timestamp_millis(),
        };
        if let Err(error) = self.put_state(NS_AUDIT, audit.audit_id.as_bytes(), &audit) {
            tracing::warn!("failed to write memory audit entry: {error}");
        }
    }

    pub async fn insert_audit_entry(
        &self,
        action: &str,
        memory_id: Option<&str>,
        details_json: Option<Value>,
        agent_type: &str,
    ) {
        let mut detail = details_json.unwrap_or_else(|| json!({}));
        if let Some(object) = detail.as_object_mut() {
            object.insert("agent_type".into(), Value::String(agent_type.to_string()));
        }
        self.record_audit("system", None, action, memory_id, Some(detail))
            .await;
    }

    pub async fn delete_record(&self, memory_id: &str) -> anyhow::Result<()> {
        let _guard = self.semantic_mutation_lock.lock().await;
        let existing = self.get_record(memory_id).await?;
        self.db.delete(memory_node_id(memory_id))?;
        self.insert_audit_entry(
            "memory_deleted",
            Some(memory_id),
            Some(json!({
                "kind": existing.as_ref().map(|record| record.kind.to_string()),
                "tier": existing.as_ref().map(|record| record.tier.to_string()),
            })),
            "system",
        )
        .await;
        Ok(())
    }

    pub async fn get_recent_evolution_actions(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<EvolutionAction>> {
        let mut actions = self.scan_state(NS_EVOLUTION)?;
        actions.sort_by_key(|action: &EvolutionAction| std::cmp::Reverse(action.created_at_ts));
        actions.truncate(limit);
        Ok(actions)
    }

    pub async fn create_dream_run(&self, run_id: &str, started_at_ts: i64) -> anyhow::Result<()> {
        self.put_state(
            NS_DREAM_RUNS,
            run_id.as_bytes(),
            &DreamRun {
                dream_run_id: run_id.to_string(),
                status: DreamRunStatus::Started,
                batch_size: 0,
                started_at_ts,
                completed_at_ts: None,
            },
        )
    }

    pub async fn complete_dream_run(&self, input: CompleteDreamRunInput) -> anyhow::Result<()> {
        let Some(mut run): Option<DreamRun> =
            self.get_state(NS_DREAM_RUNS, input.run_id.as_bytes())?
        else {
            return Ok(());
        };
        run.status = input.status;
        run.completed_at_ts = Some(input.completed_at_ts);
        run.batch_size = input.batch_size;
        self.put_state(NS_DREAM_RUNS, input.run_id.as_bytes(), &run)
    }

    pub async fn get_last_completed_dream_run_ts(&self) -> anyhow::Result<Option<i64>> {
        Ok(self
            .scan_state::<DreamRun>(NS_DREAM_RUNS)?
            .into_iter()
            .filter(|run| run.status == DreamRunStatus::Completed)
            .filter_map(|run| run.completed_at_ts)
            .max())
    }

    pub async fn get_evolution_actions_by_type_since(
        &self,
        action_type: EvolutionActionType,
        since_ts: i64,
    ) -> anyhow::Result<Vec<EvolutionAction>> {
        let mut actions = self
            .scan_state::<EvolutionAction>(NS_EVOLUTION)?
            .into_iter()
            .filter(|action| action.action_type == action_type && action.created_at_ts > since_ts)
            .collect::<Vec<_>>();
        actions.sort_by_key(|action| action.created_at_ts);
        Ok(actions)
    }

    pub async fn ensure_chat_session(&self, session_id: &str, source: &str) -> anyhow::Result<()> {
        let now = now_u64();
        let mut session = self
            .get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
            .unwrap_or(ChatSessionRecord {
                session_id: session_id.to_string(),
                title: None,
                source: source.to_string(),
                first_user: String::new(),
                last_assistant: String::new(),
                last_status: "idle".to_string(),
                turn_count: 0,
                created_at_ts: now,
                updated_at_ts: now,
            });
        session.updated_at_ts = now;
        self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)
    }

    pub async fn set_chat_session_title_if_empty(
        &self,
        session_id: &str,
        title: &str,
    ) -> anyhow::Result<()> {
        let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() {
            return Ok(());
        }
        self.ensure_chat_session(session_id, "chat").await?;
        let Some(mut session): Option<ChatSessionRecord> =
            self.get_state(NS_CHAT_SESSIONS, session_id.as_bytes())?
        else {
            return Ok(());
        };
        if session.title.as_deref().is_none_or(str::is_empty) {
            session.title = Some(title);
            self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn start_chat_turn(&self, session_id: &str, turn_id: &str) -> anyhow::Result<()> {
        self.ensure_chat_session(session_id, "chat").await?;
        let existing: Option<ChatTurnEntry> = self.get_state(NS_CHAT_TURNS, turn_id.as_bytes())?;
        let now = now_u64();
        let turn = ChatTurnEntry {
            turn_id: turn_id.to_string(),
            session_id: session_id.to_string(),
            status: "running".to_string(),
            error: None,
            started_at_ts: existing.as_ref().map_or(now, |turn| turn.started_at_ts),
            completed_at_ts: None,
        };
        self.put_state(NS_CHAT_TURNS, turn_id.as_bytes(), &turn)?;

        if let Some(mut session) =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
        {
            if existing.is_none() {
                session.turn_count = session.turn_count.saturating_add(1);
            }
            session.last_status = "running".to_string();
            session.updated_at_ts = now;
            self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn finish_chat_turn(
        &self,
        turn_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(mut turn): Option<ChatTurnEntry> =
            self.get_state(NS_CHAT_TURNS, turn_id.as_bytes())?
        else {
            return Ok(());
        };
        let now = now_u64();
        turn.status = status.to_string();
        turn.error = error.map(str::to_string);
        turn.completed_at_ts = Some(now);
        self.put_state(NS_CHAT_TURNS, turn_id.as_bytes(), &turn)?;

        if let Some(mut session) =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, turn.session_id.as_bytes())?
        {
            session.last_status = status.to_string();
            session.updated_at_ts = now;
            self.put_state(NS_CHAT_SESSIONS, turn.session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn persist_session_messages(
        &self,
        session_id: &str,
        turn_id: &str,
        messages: &[ChatMessage],
    ) -> anyhow::Result<()> {
        let prefix = scoped_prefix(session_id);
        let entries = messages
            .iter()
            .enumerate()
            .map(|(index, message)| {
                let mut key = prefix.clone();
                key.extend_from_slice(&(index as u64).to_be_bytes());
                Ok((
                    key,
                    serde_json::to_value(StoredMessage {
                        turn_id: turn_id.to_string(),
                        message: message.clone(),
                    })?,
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        self.db
            .state()
            .replace_prefix(NS_CHAT_MESSAGES, &prefix, entries)?;

        self.ensure_chat_session(session_id, "chat").await?;
        if let Some(mut session) =
            self.get_state::<ChatSessionRecord>(NS_CHAT_SESSIONS, session_id.as_bytes())?
        {
            if let Some(first_user) = messages
                .iter()
                .find(|message| message.role() == "user")
                .map(ChatMessage::text_for_storage)
            {
                session.first_user = strip_dynamic_context(&first_user).to_string();
            }
            if let Some(last_assistant) = messages
                .iter()
                .rev()
                .filter(|message| message.role() == "assistant")
                .map(ChatMessage::text_for_storage)
                .find(|text| !text.starts_with("[tool call:"))
            {
                session.last_assistant = last_assistant;
            }
            session.updated_at_ts = now_u64();
            self.put_state(NS_CHAT_SESSIONS, session_id.as_bytes(), &session)?;
        }
        Ok(())
    }

    pub async fn record_tool_call_start(
        &self,
        session_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &Value,
    ) -> anyhow::Result<()> {
        let existing: Option<ToolCallEntry> =
            self.get_state(NS_TOOL_CALLS, tool_call_id.as_bytes())?;
        self.put_state(
            NS_TOOL_CALLS,
            tool_call_id.as_bytes(),
            &ToolCallEntry {
                tool_call_id: tool_call_id.to_string(),
                session_id: session_id.to_string(),
                turn_id: turn_id.to_string(),
                tool_name: tool_name.to_string(),
                arguments_json: Some(serde_json::to_string(arguments)?),
                result_json: None,
                status: "running".to_string(),
                error: None,
                started_at_ts: existing
                    .as_ref()
                    .map_or_else(now_u64, |call| call.started_at_ts),
                completed_at_ts: None,
            },
        )
    }

    pub async fn record_tool_call_end(
        &self,
        tool_call_id: &str,
        result: &str,
        success: bool,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let Some(mut call): Option<ToolCallEntry> =
            self.get_state(NS_TOOL_CALLS, tool_call_id.as_bytes())?
        else {
            return Ok(());
        };
        call.result_json = Some(result.to_string());
        call.status = if success { "completed" } else { "failed" }.to_string();
        call.error = error.map(str::to_string);
        call.completed_at_ts = Some(now_u64());
        self.put_state(NS_TOOL_CALLS, tool_call_id.as_bytes(), &call)
    }

    pub async fn list_recent_turns(&self, limit: usize) -> anyhow::Result<Vec<ChatTurnEntry>> {
        let mut turns = self.scan_state(NS_CHAT_TURNS)?;
        turns.sort_by_key(|turn: &ChatTurnEntry| std::cmp::Reverse(turn.started_at_ts));
        turns.truncate(limit);
        Ok(turns)
    }

    pub(crate) async fn interrupt_running_chat_turns(&self, error: &str) -> anyhow::Result<usize> {
        let running = self
            .scan_state::<ChatTurnEntry>(NS_CHAT_TURNS)?
            .into_iter()
            .filter(|turn| turn.status == "running")
            .map(|turn| turn.turn_id)
            .collect::<Vec<_>>();
        for turn_id in &running {
            self.finish_chat_turn(turn_id, "interrupted", Some(error))
                .await?;
        }
        Ok(running.len())
    }

    pub async fn list_chat_sessions(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<ChatSessionSummary>> {
        // ponytail: full scans fit a personal store; add secondary keys if session counts grow.
        let mut sessions = self
            .scan_state::<ChatSessionRecord>(NS_CHAT_SESSIONS)?
            .into_iter()
            .map(|session| {
                let session_id = session.session_id.clone();
                (
                    session_id,
                    ChatSessionSummary {
                        title: session
                            .title
                            .filter(|title| !title.trim().is_empty())
                            .unwrap_or_else(|| {
                                if session.first_user.is_empty() {
                                    session.session_id.clone()
                                } else {
                                    session.first_user.clone()
                                }
                            }),
                        preview: if session.last_assistant.trim().is_empty() {
                            session.first_user.clone()
                        } else {
                            session.last_assistant.clone()
                        },
                        session_id: session.session_id,
                        source: session.source,
                        status: session.last_status,
                        turn_count: session.turn_count,
                        created_at_ts: session.created_at_ts,
                        updated_at_ts: session.updated_at_ts,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();

        let mut typed_counts = BTreeMap::<String, usize>::new();
        let mut turns = self.scan_state::<ConversationTurnRecord>(NS_CONVERSATION_TURNS)?;
        turns.sort_by_key(|turn| turn.started_at_ts);
        for turn in turns {
            let session_id = turn.session_id.clone();
            let summary =
                sessions
                    .entry(session_id.clone())
                    .or_insert_with(|| ChatSessionSummary {
                        session_id: session_id.clone(),
                        title: session_id.clone(),
                        preview: String::new(),
                        source: "chat".to_string(),
                        status: "idle".to_string(),
                        turn_count: 0,
                        created_at_ts: turn.started_at_ts,
                        updated_at_ts: turn.started_at_ts,
                    });
            summary.created_at_ts = summary.created_at_ts.min(turn.started_at_ts);
            summary.updated_at_ts = summary
                .updated_at_ts
                .max(turn.completed_at_ts.unwrap_or(turn.started_at_ts));
            summary.status = conversation_status_label(turn.status).to_string();
            let typed_count = typed_counts.entry(session_id).or_insert_with(|| {
                summary.turn_count = 0;
                summary.preview.clear();
                0
            });

            if turn.disposition != ConversationDisposition::Visible {
                continue;
            }
            if let Some(user) = conversation_user_text(&turn) {
                *typed_count += 1;
                summary.turn_count = *typed_count;
                if summary.title == summary.session_id || summary.title.trim().is_empty() {
                    summary.title = strip_dynamic_context(user).to_string();
                }
            }
            if let Some(preview) = conversation_preview(&turn) {
                summary.preview = preview.to_string();
            }
        }

        let mut sessions = sessions.into_values().collect::<Vec<_>>();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at_ts));
        sessions.truncate(limit);
        Ok(sessions)
    }

    pub async fn load_chat_messages(&self, session_id: &str) -> anyhow::Result<Vec<ChatMessage>> {
        Ok(self
            .db
            .state()
            .scan_prefix(NS_CHAT_MESSAGES, scoped_prefix(session_id), usize::MAX)?
            .into_iter()
            .map(|entry| serde_json::from_value::<StoredMessage>(entry.value))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|stored| stored.message)
            .collect())
    }

    pub async fn list_recent_tool_calls(&self, limit: usize) -> anyhow::Result<Vec<ToolCallEntry>> {
        let mut calls = self.scan_state(NS_TOOL_CALLS)?;
        calls.sort_by_key(|call: &ToolCallEntry| std::cmp::Reverse(call.started_at_ts));
        calls.truncate(limit);
        Ok(calls)
    }

    pub async fn get_tool_call(&self, tool_call_id: &str) -> anyhow::Result<Option<ToolCallEntry>> {
        self.get_state(NS_TOOL_CALLS, tool_call_id.as_bytes())
    }

    pub async fn upsert_conversation_turn(
        &self,
        turn: &ConversationTurnRecord,
    ) -> anyhow::Result<()> {
        self.put_state(NS_CONVERSATION_TURNS, &conversation_turn_key(turn), turn)
    }

    pub async fn load_conversation_turns(
        &self,
        session_id: &str,
    ) -> anyhow::Result<Vec<ConversationTurnRecord>> {
        let mut turns = self.scan_state_prefix(NS_CONVERSATION_TURNS, scoped_prefix(session_id))?;
        turns.sort_by_key(|turn: &ConversationTurnRecord| turn.started_at_ts);
        Ok(turns)
    }

    pub async fn get_conversation_turn(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> anyhow::Result<Option<ConversationTurnRecord>> {
        Ok(self
            .load_conversation_turns(session_id)
            .await?
            .into_iter()
            .find(|turn| turn.run_id == run_id))
    }

    pub async fn set_conversation_disposition(
        &self,
        session_id: &str,
        run_id: &str,
        disposition: ConversationDisposition,
    ) -> anyhow::Result<bool> {
        let Some(mut turn) = self.get_conversation_turn(session_id, run_id).await? else {
            return Ok(false);
        };
        turn.disposition = disposition;
        self.upsert_conversation_turn(&turn).await?;
        Ok(true)
    }

    pub async fn clear_conversation_turns(&self, session_id: &str) -> anyhow::Result<()> {
        let prefix = scoped_prefix(session_id);
        self.db
            .state()
            .replace_prefix(NS_CONVERSATION_TURNS, &prefix, Vec::new())?;
        Ok(())
    }

    pub async fn clear_chat_session_data(&self, session_id: &str) -> anyhow::Result<()> {
        let prefix = scoped_prefix(session_id);
        self.db
            .state()
            .replace_prefix(NS_CHAT_MESSAGES, &prefix, Vec::new())?;
        self.db
            .state()
            .replace_prefix(NS_CONVERSATION_TURNS, &prefix, Vec::new())?;

        let chat_turns = self
            .scan_state::<ChatTurnEntry>(NS_CHAT_TURNS)?
            .into_iter()
            .filter(|turn| turn.session_id == session_id)
            .map(|turn| StateMutation::Delete {
                key: turn.turn_id.into_bytes(),
                expected_revision: None,
            })
            .collect();
        self.db.state().apply(NS_CHAT_TURNS, chat_turns)?;

        let tool_calls = self
            .scan_state::<ToolCallEntry>(NS_TOOL_CALLS)?
            .into_iter()
            .filter(|call| call.session_id == session_id)
            .map(|call| StateMutation::Delete {
                key: call.tool_call_id.into_bytes(),
                expected_revision: None,
            })
            .collect();
        self.db.state().apply(NS_TOOL_CALLS, tool_calls)?;

        self.put_state(
            NS_CHAT_SESSIONS,
            session_id.as_bytes(),
            &ChatSessionRecord {
                session_id: session_id.to_string(),
                title: None,
                source: "chat".to_string(),
                first_user: String::new(),
                last_assistant: String::new(),
                last_status: "idle".to_string(),
                turn_count: 0,
                created_at_ts: now_u64(),
                updated_at_ts: now_u64(),
            },
        )
    }

    pub(crate) async fn interrupt_running_conversation_turns(
        &self,
        error: &str,
    ) -> anyhow::Result<usize> {
        let mut interrupted = 0;
        for mut turn in self.scan_state::<ConversationTurnRecord>(NS_CONVERSATION_TURNS)? {
            if turn.status != ConversationStatus::Running {
                continue;
            }
            let now = now_u64();
            turn.status = ConversationStatus::Interrupted;
            turn.completed_at_ts = Some(now);
            turn.error = Some(error.to_string());
            for item in &mut turn.items {
                if item.status == ConversationStatus::Running {
                    item.status = ConversationStatus::Interrupted;
                    item.completed_at_ts = Some(now);
                    item.revision = item.revision.saturating_add(1);
                }
            }
            self.upsert_conversation_turn(&turn).await?;
            interrupted += 1;
        }
        Ok(interrupted)
    }

    pub async fn upsert_mcp_statuses(
        &self,
        statuses: &[McpConnectionStatus],
    ) -> anyhow::Result<()> {
        for status in statuses {
            self.db.state().put(
                NS_MCP_SERVERS,
                status.server_name.as_bytes(),
                json!({
                    "serverName": status.server_name,
                    "connected": status.connected,
                    "error": status.error,
                    "toolCount": status.tool_count,
                    "updatedAtTs": chrono::Utc::now().timestamp_millis(),
                }),
            )?;
        }
        Ok(())
    }

    pub async fn upsert_mcp_tools(&self, tools: &[McpToolInfo]) -> anyhow::Result<()> {
        for tool in tools {
            self.db.state().put(
                NS_MCP_TOOLS,
                tool.qualified_name.as_bytes(),
                json!({
                    "qualifiedName": tool.qualified_name,
                    "serverName": tool.server_name,
                    "toolName": tool.tool_name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                    "updatedAtTs": chrono::Utc::now().timestamp_millis(),
                }),
            )?;
        }
        Ok(())
    }

    pub async fn upsert_skill_packages(&self, packages: &[SkillPackage]) -> anyhow::Result<()> {
        for package in packages {
            self.put_state(NS_SKILLS, package.id.as_bytes(), package)?;
        }
        Ok(())
    }

    pub(crate) fn put_state<T: Serialize>(
        &self,
        namespace: &str,
        key: &[u8],
        value: &T,
    ) -> anyhow::Result<()> {
        self.db
            .state()
            .put(namespace, key, serde_json::to_value(value)?)?;
        Ok(())
    }

    pub(crate) fn get_state<T: DeserializeOwned>(
        &self,
        namespace: &str,
        key: &[u8],
    ) -> anyhow::Result<Option<T>> {
        self.db
            .state()
            .get(namespace, key)?
            .map(|entry| serde_json::from_value(entry.value))
            .transpose()
            .map_err(Into::into)
    }

    pub(crate) fn scan_state<T: DeserializeOwned>(
        &self,
        namespace: &str,
    ) -> anyhow::Result<Vec<T>> {
        self.scan_state_prefix(namespace, [])
    }

    pub(crate) fn scan_state_prefix<T: DeserializeOwned>(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
    ) -> anyhow::Result<Vec<T>> {
        self.scan_state_prefix_limit(namespace, prefix, usize::MAX)
    }

    pub(crate) fn scan_state_prefix_limit<T: DeserializeOwned>(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
        limit: usize,
    ) -> anyhow::Result<Vec<T>> {
        self.db
            .state()
            .scan_prefix(namespace, prefix, limit)?
            .into_iter()
            .map(|entry| serde_json::from_value(entry.value))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    fn all_records(&self) -> anyhow::Result<Vec<MemoryRecord>> {
        self.db
            .scan_by_time(0, i64::MAX, usize::MAX)?
            .into_iter()
            .filter(|node| node.metadata.contains_key("miumiu_record"))
            .map(node_record)
            .collect()
    }
}

pub(crate) fn memory_node_id(memory_id: &str) -> Ulid {
    if let Ok(id) = memory_id.parse() {
        return id;
    }
    let hash = blake3::hash(memory_id.as_bytes());
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    Ulid::from(u128::from_be_bytes(bytes))
}

fn memory_state(status: MemoryStatus) -> MemoryState {
    match status {
        MemoryStatus::Active | MemoryStatus::Split | MemoryStatus::Conflicted => {
            MemoryState::Active
        }
        MemoryStatus::Merged | MemoryStatus::Superseded => MemoryState::Superseded,
        MemoryStatus::Pruned => MemoryState::Retracted,
    }
}

fn node_record(node: mmdb::core::MemoryNode) -> anyhow::Result<MemoryRecord> {
    let value = node
        .metadata
        .get("miumiu_record")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("mmdb node {} is not a miumiu memory", node.id))?;
    let mut record: MemoryRecord = serde_json::from_value(value)?;
    record.status = match (node.state, record.status) {
        (MemoryState::Active | MemoryState::Pending, status) => status,
        (MemoryState::Superseded, MemoryStatus::Merged | MemoryStatus::Superseded) => record.status,
        (MemoryState::Superseded, _) => MemoryStatus::Superseded,
        (MemoryState::Retracted, _) => MemoryStatus::Pruned,
    };
    Ok(record)
}

fn scoped_prefix(scope: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(4 + scope.len());
    key.extend_from_slice(&(scope.len() as u32).to_be_bytes());
    key.extend_from_slice(scope.as_bytes());
    key
}

fn conversation_turn_key(turn: &ConversationTurnRecord) -> Vec<u8> {
    let mut key = scoped_prefix(&turn.session_id);
    key.extend_from_slice(&turn.started_at_ts.to_be_bytes());
    key.extend_from_slice(&(turn.run_id.len() as u32).to_be_bytes());
    key.extend_from_slice(turn.run_id.as_bytes());
    key
}

fn conversation_user_text(turn: &ConversationTurnRecord) -> Option<&str> {
    turn.items.iter().find_map(|item| match &item.content {
        ConversationItemContent::UserMessage { text } => Some(text.as_str()),
        _ => None,
    })
}

fn conversation_preview(turn: &ConversationTurnRecord) -> Option<&str> {
    turn.items
        .iter()
        .rev()
        .find_map(|item| match &item.content {
            ConversationItemContent::AssistantMessage { text }
            | ConversationItemContent::Command { output: text, .. }
                if !text.trim().is_empty() =>
            {
                Some(text.as_str())
            }
            ConversationItemContent::ToolCall { summary, .. } if !summary.trim().is_empty() => {
                Some(summary.as_str())
            }
            ConversationItemContent::Workflow { output, .. } => output.as_str(),
            ConversationItemContent::Notice { text, .. } if !text.trim().is_empty() => {
                Some(text.as_str())
            }
            _ => None,
        })
        .or_else(|| conversation_user_text(turn))
}

fn conversation_status_label(status: ConversationStatus) -> &'static str {
    match status {
        ConversationStatus::Running => "running",
        ConversationStatus::Completed => "completed",
        ConversationStatus::Failed => "failed",
        ConversationStatus::Interrupted => "interrupted",
    }
}

fn now_u64() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn strip_dynamic_context(text: &str) -> &str {
    if text.starts_with("Context:\n") {
        text.split_once("\n\n")
            .map(|(_, content)| content.trim())
            .unwrap_or(text.trim())
    } else {
        text.trim()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> (tempfile::TempDir, MemoryStore) {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = Database::open(tmp.path().join("store")).unwrap();
        (tmp, MemoryStore::new(Arc::new(db)))
    }

    fn sample_record(id: &str) -> MemoryRecord {
        MemoryRecord {
            memory_id: id.to_string(),
            kind: MemoryKind::User,
            content: "test content for memory".to_string(),
            summary: Some("test summary".to_string()),
            memory_key: None,
            content_fingerprint: None,
            evidence_event_ids: Vec::new(),
            merged_memory_ids: Vec::new(),
            tier: MemoryTier::Short,
            status: MemoryStatus::Active,
            source_type: "test".to_string(),
            importance_score: 0.5,
            core_identity_score: 0.3,
            mention_count: 1,
            reuse_count: 0,
            confidence: 0.8,
            stability_score: 0.9,
            contradiction_risk: 0.1,
            first_seen_at_ts: 1000,
            last_seen_at_ts: 1000,
            last_used_at_ts: None,
            origin_event_id: None,
        }
    }

    #[tokio::test]
    async fn semantic_records_use_mmdb_recall_and_state() {
        let (_tmp, store) = setup().await;
        let mut rust = sample_record("mem-rust");
        rust.content = "Rust programming language systems".to_string();
        store.upsert_record(&rust).await.unwrap();

        let mut python = sample_record("mem-python");
        python.content = "Python machine learning data science".to_string();
        store.upsert_record(&python).await.unwrap();

        assert_eq!(
            store.get_record("mem-rust").await.unwrap().unwrap().content,
            rust.content
        );
        let hits = store.fts_search("rust", Some(5)).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].memory_id, "mem-rust");

        store
            .update_status("mem-rust", MemoryStatus::Merged)
            .await
            .unwrap();
        assert!(store.fts_search("rust", Some(5)).await.unwrap().is_empty());
        assert_eq!(
            store.get_record("mem-rust").await.unwrap().unwrap().status,
            MemoryStatus::Merged
        );

        store
            .update_status("mem-python", MemoryStatus::Pruned)
            .await
            .unwrap();
        assert_eq!(
            store
                .get_record("mem-python")
                .await
                .unwrap()
                .unwrap()
                .status,
            MemoryStatus::Pruned
        );
    }

    #[tokio::test]
    async fn chat_history_and_tools_round_trip() {
        let (_tmp, store) = setup().await;
        store.start_chat_turn("sess-1", "turn-1").await.unwrap();
        store
            .record_tool_call_start("sess-1", "turn-1", "call-1", "echo", &json!({"text": "hi"}))
            .await
            .unwrap();
        store
            .record_tool_call_end("call-1", r#"{"text":"hi"}"#, true, None)
            .await
            .unwrap();
        let messages = vec![
            ChatMessage::User("hi".to_string()),
            ChatMessage::Assistant("hello".to_string()),
        ];
        store
            .persist_session_messages("sess-1", "turn-1", &messages)
            .await
            .unwrap();
        store
            .finish_chat_turn("turn-1", "completed", None)
            .await
            .unwrap();

        assert_eq!(store.load_chat_messages("sess-1").await.unwrap().len(), 2);
        assert_eq!(
            store.list_chat_sessions(10).await.unwrap()[0].preview,
            "hello"
        );
        assert_eq!(
            store.list_recent_tool_calls(10).await.unwrap()[0].status,
            "completed"
        );
        let detail = store.get_tool_call("call-1").await.unwrap().unwrap();
        assert_eq!(detail.arguments_json.as_deref(), Some(r#"{"text":"hi"}"#));
        assert_eq!(detail.result_json.as_deref(), Some(r#"{"text":"hi"}"#));
    }

    #[tokio::test]
    async fn conversation_turns_round_trip_and_recover() {
        let (_tmp, store) = setup().await;
        let turn = ConversationTurnRecord::new(
            "sess-1",
            "run-1",
            crate::runtime::run::RunKind::Chat,
            "hello",
        );
        store.upsert_conversation_turn(&turn).await.unwrap();

        let loaded = store.load_conversation_turns("sess-1").await.unwrap();
        assert_eq!(loaded, vec![turn]);
        assert_eq!(
            store
                .get_conversation_turn("sess-1", "run-1")
                .await
                .unwrap()
                .unwrap()
                .items
                .len(),
            1
        );

        assert_eq!(
            store
                .interrupt_running_conversation_turns("restart")
                .await
                .unwrap(),
            1
        );
        let recovered = store.load_conversation_turns("sess-1").await.unwrap();
        assert_eq!(recovered[0].status, ConversationStatus::Interrupted);
        assert_eq!(recovered[0].error.as_deref(), Some("restart"));

        assert!(store
            .set_conversation_disposition("sess-1", "run-1", ConversationDisposition::Undone)
            .await
            .unwrap());
        assert_eq!(
            store.load_conversation_turns("sess-1").await.unwrap()[0].disposition,
            ConversationDisposition::Undone
        );

        store.clear_conversation_turns("sess-1").await.unwrap();
        assert!(store
            .load_conversation_turns("sess-1")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn typed_command_turn_populates_session_summary() {
        let (_tmp, store) = setup().await;
        let mut turn = ConversationTurnRecord::new(
            "command-session",
            "command-run",
            crate::runtime::run::RunKind::Task,
            "!pwd",
        );
        turn.status = ConversationStatus::Completed;
        turn.completed_at_ts = Some(turn.started_at_ts + 1);
        turn.items
            .push(crate::runtime::conversation::ConversationItemRecord {
                item_id: "command-run:1".to_string(),
                sequence: 1,
                revision: 2,
                status: ConversationStatus::Completed,
                started_at_ts: turn.started_at_ts,
                completed_at_ts: turn.completed_at_ts,
                content: ConversationItemContent::Command {
                    command: "pwd".to_string(),
                    output: "/tmp".to_string(),
                    exit_code: Some(0),
                },
            });
        store.upsert_conversation_turn(&turn).await.unwrap();

        let summaries = store.list_chat_sessions(10).await.unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].session_id, "command-session");
        assert_eq!(summaries[0].title, "!pwd");
        assert_eq!(summaries[0].preview, "/tmp");
        assert_eq!(summaries[0].turn_count, 1);

        store
            .set_conversation_disposition(
                "command-session",
                "command-run",
                ConversationDisposition::Undone,
            )
            .await
            .unwrap();
        let summary = store.list_chat_sessions(10).await.unwrap().remove(0);
        assert_eq!(summary.turn_count, 0);
        assert!(summary.preview.is_empty());
    }

    #[tokio::test]
    async fn clear_chat_session_data_prevents_legacy_resurrection() {
        let (_tmp, store) = setup().await;
        store.start_chat_turn("sess-1", "turn-1").await.unwrap();
        store
            .persist_session_messages(
                "sess-1",
                "turn-1",
                &[
                    ChatMessage::User("hello".to_string()),
                    ChatMessage::Assistant("hi".to_string()),
                ],
            )
            .await
            .unwrap();
        store
            .record_tool_call_start("sess-1", "turn-1", "call-1", "read", &json!({"path":"a"}))
            .await
            .unwrap();
        store
            .upsert_conversation_turn(&ConversationTurnRecord::new(
                "sess-1",
                "turn-1",
                crate::runtime::run::RunKind::Chat,
                "hello",
            ))
            .await
            .unwrap();

        store.clear_chat_session_data("sess-1").await.unwrap();

        assert!(store.load_chat_messages("sess-1").await.unwrap().is_empty());
        assert!(store
            .load_conversation_turns("sess-1")
            .await
            .unwrap()
            .is_empty());
        assert!(store.get_tool_call("call-1").await.unwrap().is_none());
        assert!(store.list_recent_turns(10).await.unwrap().is_empty());
        let summary = store.list_chat_sessions(10).await.unwrap().remove(0);
        assert_eq!(summary.turn_count, 0);
        assert!(summary.preview.is_empty());
    }

    #[tokio::test]
    async fn evolution_and_dream_state_round_trip() {
        let (_tmp, store) = setup().await;
        let action = EvolutionAction {
            action_id: "act-1".to_string(),
            action_type: EvolutionActionType::MemoryPromoted,
            memory_id: Some("mem-1".to_string()),
            session_id: Some("sess-1".to_string()),
            detail_json: "{}".to_string(),
            created_at_ts: 5,
        };
        store.record_evolution_action(&action).await.unwrap();
        assert_eq!(
            store.get_recent_evolution_actions(1).await.unwrap()[0].action_id,
            "act-1"
        );

        store.create_dream_run("run-1", 10).await.unwrap();
        store
            .complete_dream_run(CompleteDreamRunInput {
                run_id: "run-1".to_string(),
                status: DreamRunStatus::Completed,
                completed_at_ts: 20,
                batch_size: 1,
            })
            .await
            .unwrap();
        assert_eq!(
            store.get_last_completed_dream_run_ts().await.unwrap(),
            Some(20)
        );
    }

    #[tokio::test]
    async fn mmdb_reopens_with_memory_and_chat_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("store");
        let mut expected_turn = ConversationTurnRecord::new(
            "sess-1",
            "turn-1",
            crate::runtime::run::RunKind::Chat,
            "remember cobalt",
        );
        expected_turn.status = ConversationStatus::Completed;
        expected_turn.completed_at_ts = Some(expected_turn.started_at_ts + 1);

        {
            let db = Database::open(&path).unwrap();
            let store = MemoryStore::new(Arc::new(db));
            store
                .write_memory("My integration color is cobalt", "test")
                .await
                .unwrap();
            store.start_chat_turn("sess-1", "turn-1").await.unwrap();
            store
                .persist_session_messages(
                    "sess-1",
                    "turn-1",
                    &[
                        ChatMessage::User("remember cobalt".to_string()),
                        ChatMessage::Assistant("remembered".to_string()),
                    ],
                )
                .await
                .unwrap();
            store
                .finish_chat_turn("turn-1", "completed", None)
                .await
                .unwrap();
            store
                .upsert_conversation_turn(&expected_turn)
                .await
                .unwrap();
        }

        let db = Database::open(&path).unwrap();
        let store = MemoryStore::new(Arc::new(db));
        let memories = store.fts_search("cobalt", Some(5)).await.unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].content, "My integration color is cobalt");
        let messages = store.load_chat_messages("sess-1").await.unwrap();
        assert!(matches!(
            messages.as_slice(),
            [ChatMessage::User(user), ChatMessage::Assistant(assistant)]
                if user == "remember cobalt" && assistant == "remembered"
        ));
        assert_eq!(
            store.load_conversation_turns("sess-1").await.unwrap(),
            vec![expected_turn]
        );
    }
}
