use crate::llm::types::ChatMessage;
use crate::mcp::client::{McpConnectionStatus, McpToolInfo};
use crate::memory::db::Database;
use crate::memory::types::{
    CompleteDreamRunInput, EvolutionAction, EvolutionActionType, MemoryRecord, MemoryStatus,
    MemoryTier,
};
use crate::skills::SkillPackage;
use serde::Serialize;
use std::sync::Arc;

/// A single chat turn record for audit log display.
#[derive(Debug, Clone, Serialize)]
pub struct ChatTurnEntry {
    pub turn_id: String,
    pub session_id: String,
    pub status: String,
    pub error: Option<String>,
    pub started_at_ts: u64,
    pub completed_at_ts: Option<u64>,
}

/// Conversation metadata used by interactive session pickers.
#[derive(Debug, Clone, Serialize)]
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

/// A single tool call record for audit log display.
#[derive(Debug, Clone, Serialize)]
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

pub struct MemoryStore {
    db: Arc<Database>,
}

impl MemoryStore {
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    pub(crate) fn connection(&self) -> &turso::Connection {
        self.db.connection()
    }

    pub async fn upsert_record(&self, record: &MemoryRecord) -> anyhow::Result<()> {
        let conn = self.db.connection();
        let params: Vec<turso::Value> = vec![
            record.memory_id.clone().into(),
            record.kind.to_string().into(),
            record.content.clone().into(),
            record
                .summary
                .clone()
                .map(turso::Value::from)
                .unwrap_or(turso::Value::Null),
            record.tier.to_string().into(),
            record.status.to_string().into(),
            record.source_type.clone().into(),
            record.importance_score.into(),
            record.core_identity_score.into(),
            record.mention_count.into(),
            record.reuse_count.into(),
            record.confidence.into(),
            record.stability_score.into(),
            record.contradiction_risk.into(),
            record.first_seen_at_ts.into(),
            record.last_seen_at_ts.into(),
            record
                .last_used_at_ts
                .map(turso::Value::from)
                .unwrap_or(turso::Value::Null),
            record
                .origin_event_id
                .clone()
                .map(turso::Value::from)
                .unwrap_or(turso::Value::Null),
        ];
        conn.execute(
            r#"INSERT INTO memory_records (
                    memory_id, kind, content, summary, tier, status, source_type,
                    importance_score, core_identity_score, mention_count, reuse_count,
                    confidence, stability_score, contradiction_risk,
                    first_seen_at_ts, last_seen_at_ts, last_used_at_ts, origin_event_id
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(memory_id) DO UPDATE SET
                    content = excluded.content,
                    summary = excluded.summary,
                    tier = excluded.tier,
                    status = excluded.status,
                    importance_score = excluded.importance_score,
                    core_identity_score = excluded.core_identity_score,
                    mention_count = excluded.mention_count,
                    reuse_count = excluded.reuse_count,
                    confidence = excluded.confidence,
                    stability_score = excluded.stability_score,
                    contradiction_risk = excluded.contradiction_risk,
                    last_seen_at_ts = excluded.last_seen_at_ts,
                    last_used_at_ts = excluded.last_used_at_ts"#,
            params,
        )
        .await?;
        Ok(())
    }

    pub async fn get_record(&self, memory_id: &str) -> anyhow::Result<Option<MemoryRecord>> {
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                "SELECT * FROM memory_records WHERE memory_id = ?",
                [memory_id],
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok(Some(row_to_record(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn list_records(
        &self,
        tier: Option<MemoryTier>,
        status: Option<MemoryStatus>,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let mut sql = "SELECT * FROM memory_records".to_string();
        let mut conditions = Vec::new();
        let mut params: Vec<turso::Value> = Vec::new();

        if let Some(t) = tier {
            conditions.push("tier = ?");
            params.push(turso::Value::from(t.to_string()));
        }
        if let Some(s) = status {
            conditions.push("status = ?");
            params.push(turso::Value::from(s.to_string()));
        }

        if !conditions.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&conditions.join(" AND "));
        }

        let conn = self.db.connection();
        let mut rows = conn.query(&sql, params).await?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(row_to_record(&row)?);
        }
        Ok(results)
    }

    pub async fn list_all_active(&self) -> anyhow::Result<Vec<MemoryRecord>> {
        let conn = self.db.connection();
        let mut rows = conn
            .query("SELECT * FROM memory_records WHERE status = 'active'", ())
            .await?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(row_to_record(&row)?);
        }
        Ok(results)
    }

    pub async fn update_status(&self, memory_id: &str, status: MemoryStatus) -> anyhow::Result<()> {
        let conn = self.db.connection();
        conn.execute(
            "UPDATE memory_records SET status = ? WHERE memory_id = ?",
            (status.to_string(), memory_id),
        )
        .await?;

        self.record_audit(
            "system",
            None,
            "memory_status_changed",
            Some(memory_id),
            Some(serde_json::json!({ "new_status": status.to_string() })),
        )
        .await;

        Ok(())
    }

    pub async fn update_tier(&self, memory_id: &str, tier: MemoryTier) -> anyhow::Result<()> {
        let conn = self.db.connection();
        conn.execute(
            "UPDATE memory_records SET tier = ? WHERE memory_id = ?",
            (tier.to_string(), memory_id),
        )
        .await?;

        self.record_audit(
            "system",
            None,
            "memory_tier_changed",
            Some(memory_id),
            Some(serde_json::json!({ "new_tier": tier.to_string() })),
        )
        .await;

        Ok(())
    }

    pub async fn fts_search(
        &self,
        query: &str,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let lower = query.to_lowercase();
        let tokens: Vec<&str> = lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| t.len() > 1)
            .collect();

        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let fts_query = tokens
            .iter()
            .map(|t| format!("{t}*"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let limit_val = limit.unwrap_or(25) as i64;

        let conn = self.db.connection();
        if self.fts_available().await? {
            let fts_result = conn
                .query(
                    r#"SELECT * FROM memory_records
                       WHERE status = 'active'
                       AND (content MATCH ? OR summary MATCH ?)
                       LIMIT ?"#,
                    (fts_query.clone(), fts_query.clone(), limit_val),
                )
                .await;

            match fts_result {
                Ok(mut rows) => {
                    let mut results = Vec::new();
                    while let Some(row) = rows.next().await? {
                        results.push(row_to_record(&row)?);
                    }
                    return Ok(results);
                }
                Err(error) => {
                    tracing::warn!("Turso Tantivy FTS query failed; falling back to LIKE: {error}");
                }
            }
        }

        self.like_search(&tokens, limit_val).await
    }

    async fn fts_available(&self) -> anyhow::Result<bool> {
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_memory_records_fts'",
                (),
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    async fn like_search(
        &self,
        tokens: &[&str],
        limit_val: i64,
    ) -> anyhow::Result<Vec<MemoryRecord>> {
        let like_query = format!("%{}%", tokens.join("%"));
        let mut rows = self
            .db
            .connection()
            .query(
                r#"SELECT * FROM memory_records
                   WHERE status = 'active'
                   AND (lower(content) LIKE ? OR lower(coalesce(summary, '')) LIKE ?)
                   ORDER BY last_seen_at_ts DESC
                   LIMIT ?"#,
                (like_query.clone(), like_query, limit_val),
            )
            .await?;

        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(row_to_record(&row)?);
        }
        Ok(results)
    }

    pub async fn record_evolution_action(&self, action: &EvolutionAction) -> anyhow::Result<()> {
        let conn = self.db.connection();
        conn.execute(
            r#"INSERT INTO memory_evolution_actions (
                action_id, action_type, memory_id, session_id, detail_json, created_at_ts
            ) VALUES (?, ?, ?, ?, ?, ?)"#,
            (
                action.action_id.clone(),
                action.action_type.to_string(),
                action.memory_id.clone(),
                action.session_id.clone(),
                action.detail_json.clone(),
                action.created_at_ts,
            ),
        )
        .await?;

        // Also record in the audit table for a complete trail.
        self.record_audit(
            action.session_id.as_deref().unwrap_or("system"),
            None,
            "evolution_action",
            action.memory_id.as_deref(),
            Some(serde_json::json!({
                "action_type": action.action_type.to_string(),
                "action_id": action.action_id,
            })),
        )
        .await;

        Ok(())
    }

    /// Record an entry in the memory_audit table. Fire-and-forget: failures
    /// are logged but never propagated so audit logging never breaks the
    /// primary operation.
    pub async fn record_audit(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        audit_type: &str,
        memory_id: Option<&str>,
        detail: Option<serde_json::Value>,
    ) {
        let audit_id = uuid::Uuid::new_v4().to_string();
        let now_ts = chrono::Utc::now().timestamp_millis();
        let detail_json = detail.and_then(|v| serde_json::to_string(&v).ok());

        let result = self
            .db
            .connection()
            .execute(
                r#"INSERT INTO memory_audit (
                    audit_id, session_id, turn_id, audit_type, memory_id, detail_json, created_at_ts
                ) VALUES (?, ?, ?, ?, ?, ?, ?)"#,
                (
                    audit_id,
                    session_id,
                    turn_id,
                    audit_type,
                    memory_id,
                    detail_json,
                    now_ts,
                ),
            )
            .await;

        if let Err(e) = result {
            tracing::warn!("failed to write memory_audit entry: {e}");
        }
    }

    /// Convenience wrapper around [`Self::record_audit`] with a simpler
    /// signature suited for callers that don't have session/turn context.
    ///
    /// `agent_type` is folded into `detail_json` (the audit table has no
    /// dedicated agent_type column) so it is still queryable.
    ///
    /// Like `record_audit`, this is fire-and-forget: failures are logged but
    /// never propagated.
    pub async fn insert_audit_entry(
        &self,
        action: &str,
        memory_id: Option<&str>,
        details_json: Option<serde_json::Value>,
        agent_type: &str,
    ) {
        // Merge agent_type into the detail JSON so it survives in the audit trail.
        let detail = match details_json {
            Some(mut v) => {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert(
                        "agent_type".to_string(),
                        serde_json::Value::String(agent_type.to_string()),
                    );
                }
                Some(v)
            }
            None => Some(serde_json::json!({ "agent_type": agent_type })),
        };

        self.record_audit("system", None, action, memory_id, detail)
            .await;
    }

    /// Delete a memory record and write an audit entry for the deletion.
    pub async fn delete_record(&self, memory_id: &str) -> anyhow::Result<()> {
        let conn = self.db.connection();

        // Capture the record before deletion so we can log what was removed.
        let existing = self.get_record(memory_id).await?;
        let kind = existing.as_ref().map(|r| r.kind.to_string());
        let tier = existing.as_ref().map(|r| r.tier.to_string());

        conn.execute(
            "DELETE FROM memory_records WHERE memory_id = ?",
            [memory_id],
        )
        .await?;

        self.insert_audit_entry(
            "memory_deleted",
            Some(memory_id),
            Some(serde_json::json!({
                "kind": kind,
                "tier": tier,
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
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                "SELECT * FROM memory_evolution_actions ORDER BY created_at_ts DESC LIMIT ?",
                [limit as i64],
            )
            .await?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(row_to_action(&row)?);
        }
        Ok(results)
    }

    pub async fn create_dream_run(&self, run_id: &str, started_at_ts: i64) -> anyhow::Result<()> {
        let conn = self.db.connection();
        conn.execute(
            r#"INSERT INTO memory_dream_runs (
                dream_run_id, status, batch_size, started_at_ts, completed_at_ts
            ) VALUES (?, 'started', 0, ?, NULL)"#,
            (run_id, started_at_ts),
        )
        .await?;
        Ok(())
    }

    pub async fn complete_dream_run(&self, input: CompleteDreamRunInput) -> anyhow::Result<()> {
        let conn = self.db.connection();
        conn.execute(
            r#"UPDATE memory_dream_runs
               SET status = ?, completed_at_ts = ?, batch_size = ?
               WHERE dream_run_id = ?"#,
            (
                input.status.to_string(),
                input.completed_at_ts,
                input.batch_size,
                input.run_id,
            ),
        )
        .await?;
        Ok(())
    }

    pub async fn get_last_completed_dream_run_ts(&self) -> anyhow::Result<Option<i64>> {
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                r#"SELECT MAX(completed_at_ts) AS ts
                   FROM memory_dream_runs
                   WHERE status = 'completed'"#,
                (),
            )
            .await?;
        match rows.next().await? {
            Some(row) => {
                let ts: Option<i64> = row.get(0)?;
                Ok(ts)
            }
            None => Ok(None),
        }
    }

    pub async fn get_evolution_actions_by_type_since(
        &self,
        action_type: EvolutionActionType,
        since_ts: i64,
    ) -> anyhow::Result<Vec<EvolutionAction>> {
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                r#"SELECT * FROM memory_evolution_actions
                   WHERE action_type = ? AND created_at_ts > ?
                   ORDER BY created_at_ts ASC"#,
                (action_type.to_string(), since_ts),
            )
            .await?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(row_to_action(&row)?);
        }
        Ok(results)
    }

    pub async fn ensure_chat_session(&self, session_id: &str, source: &str) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        self.db
            .connection()
            .execute(
                r#"INSERT INTO chat_sessions (
                    session_id, title, source, created_at_ts, updated_at_ts
                ) VALUES (?, NULL, ?, ?, ?)
                ON CONFLICT(session_id) DO UPDATE SET
                    updated_at_ts = excluded.updated_at_ts"#,
                (session_id, source, now, now),
            )
            .await?;
        Ok(())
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
        self.db
            .connection()
            .execute(
                r#"UPDATE chat_sessions
                   SET title = CASE
                       WHEN title IS NULL OR trim(title) = '' THEN ?
                       ELSE title
                   END
                   WHERE session_id = ?"#,
                (title, session_id),
            )
            .await?;
        Ok(())
    }

    pub async fn start_chat_turn(&self, session_id: &str, turn_id: &str) -> anyhow::Result<()> {
        self.ensure_chat_session(session_id, "chat").await?;
        let now = chrono::Utc::now().timestamp_millis();
        self.db
            .connection()
            .execute(
                r#"INSERT INTO chat_turns (
                    turn_id, session_id, status, started_at_ts, completed_at_ts, error
                ) VALUES (?, ?, 'running', ?, NULL, NULL)
                ON CONFLICT(turn_id) DO UPDATE SET
                    status = 'running',
                    error = NULL"#,
                (turn_id, session_id, now),
            )
            .await?;
        Ok(())
    }

    pub async fn finish_chat_turn(
        &self,
        turn_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        self.db
            .connection()
            .execute(
                r#"UPDATE chat_turns
                   SET status = ?, completed_at_ts = ?, error = ?
                   WHERE turn_id = ?"#,
                (
                    status,
                    now,
                    error.map(turso::Value::from).unwrap_or(turso::Value::Null),
                    turn_id,
                ),
            )
            .await?;
        Ok(())
    }

    pub async fn persist_session_messages(
        &self,
        session_id: &str,
        turn_id: &str,
        messages: &[ChatMessage],
    ) -> anyhow::Result<()> {
        let conn = self.db.connection();

        // Use an explicit transaction so the DELETE + all INSERTs are atomic:
        // a crash mid-write won't leave the session with partial or missing history.
        conn.execute("BEGIN IMMEDIATE", ()).await?;

        let result: anyhow::Result<()> = async {
            conn.execute(
                "DELETE FROM chat_messages WHERE session_id = ?",
                [session_id],
            )
            .await?;

            let now = chrono::Utc::now().timestamp_millis();
            for (idx, message) in messages.iter().enumerate() {
                conn.execute(
                    r#"INSERT INTO chat_messages (
                        message_id, session_id, turn_id, message_index, role,
                        content_json, content_text, created_at_ts
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)"#,
                    (
                        format!("{session_id}:{idx}"),
                        session_id,
                        turn_id,
                        idx as i64,
                        message.role(),
                        serde_json::to_string(message)?,
                        message.text_for_storage(),
                        now + idx as i64,
                    ),
                )
                .await?;
            }
            Ok(())
        }
        .await;

        match result {
            Ok(()) => {
                conn.execute("COMMIT", ()).await?;
                Ok(())
            }
            Err(e) => {
                // Best-effort rollback; if it fails, the connection-level error
                // is the one we care about.
                let _ = conn.execute("ROLLBACK", ()).await;
                Err(e)
            }
        }
    }

    pub async fn record_tool_call_start(
        &self,
        session_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &serde_json::Value,
    ) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        self.db
            .connection()
            .execute(
                r#"INSERT INTO chat_tool_calls (
                    tool_call_id, session_id, turn_id, tool_name, arguments_json,
                    result_json, status, error, started_at_ts, completed_at_ts
                ) VALUES (?, ?, ?, ?, ?, NULL, 'running', NULL, ?, NULL)
                ON CONFLICT(tool_call_id) DO UPDATE SET
                    tool_name = excluded.tool_name,
                    arguments_json = excluded.arguments_json,
                    status = 'running',
                    error = NULL"#,
                (
                    tool_call_id,
                    session_id,
                    turn_id,
                    tool_name,
                    serde_json::to_string(arguments)?,
                    now,
                ),
            )
            .await?;
        Ok(())
    }

    pub async fn record_tool_call_end(
        &self,
        tool_call_id: &str,
        result: &str,
        success: bool,
        error: Option<&str>,
    ) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        self.db
            .connection()
            .execute(
                r#"UPDATE chat_tool_calls
                   SET result_json = ?, status = ?, error = ?, completed_at_ts = ?
                   WHERE tool_call_id = ?"#,
                (
                    result,
                    if success { "completed" } else { "failed" },
                    error.map(turso::Value::from).unwrap_or(turso::Value::Null),
                    now,
                    tool_call_id,
                ),
            )
            .await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // audit log queries
    // -----------------------------------------------------------------------

    /// List recent chat turns, most recent first.
    pub async fn list_recent_turns(&self, limit: usize) -> anyhow::Result<Vec<ChatTurnEntry>> {
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                r#"SELECT turn_id, session_id, status, error, started_at_ts, completed_at_ts
                   FROM chat_turns ORDER BY started_at_ts DESC LIMIT ?"#,
                (limit as i64,),
            )
            .await?;

        let mut entries = Vec::new();
        while let Some(row) = rows.next().await? {
            let started: i64 = row.get(4)?;
            let completed: Option<i64> = row.get(5)?;
            entries.push(ChatTurnEntry {
                turn_id: row.get(0)?,
                session_id: row.get(1)?,
                status: row.get(2)?,
                error: row.get(3)?,
                started_at_ts: started as u64,
                completed_at_ts: completed.map(|v| v as u64),
            });
        }
        Ok(entries)
    }

    /// List persisted conversations, most recently active first.
    pub async fn list_chat_sessions(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<ChatSessionSummary>> {
        let mut rows = self
            .db
            .connection()
            .query(
                r#"SELECT
                       s.session_id,
                       s.title,
                       s.source,
                       s.created_at_ts,
                       s.updated_at_ts,
                       COUNT(t.turn_id),
                       COALESCE((
                           SELECT content_text
                           FROM chat_messages first_message
                           WHERE first_message.session_id = s.session_id
                             AND first_message.role = 'user'
                           ORDER BY first_message.message_index ASC
                           LIMIT 1
                       ), ''),
                       COALESCE((
                           SELECT content_text
                           FROM chat_messages last_message
                           WHERE last_message.session_id = s.session_id
                             AND last_message.role = 'assistant'
                             AND last_message.content_text NOT LIKE '[tool call:%'
                           ORDER BY last_message.message_index DESC
                           LIMIT 1
                       ), ''),
                       COALESCE((
                           SELECT status
                           FROM chat_turns last_turn
                           WHERE last_turn.session_id = s.session_id
                           ORDER BY last_turn.started_at_ts DESC
                           LIMIT 1
                       ), 'idle')
                   FROM chat_sessions s
                   LEFT JOIN chat_turns t ON t.session_id = s.session_id
                   GROUP BY s.session_id, s.title, s.source, s.created_at_ts, s.updated_at_ts
                   ORDER BY s.updated_at_ts DESC
                   LIMIT ?"#,
                (limit as i64,),
            )
            .await?;

        let mut entries = Vec::new();
        while let Some(row) = rows.next().await? {
            let session_id: String = row.get(0)?;
            let stored_title: Option<String> = row.get(1)?;
            let first_user: String = row.get(6)?;
            let last_assistant: String = row.get(7)?;
            let fallback_title = strip_dynamic_context(&first_user);
            let title = stored_title
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| {
                    if fallback_title.is_empty() {
                        session_id.clone()
                    } else {
                        fallback_title.to_string()
                    }
                });
            let preview = if last_assistant.trim().is_empty() {
                fallback_title.to_string()
            } else {
                last_assistant
            };
            let turn_count: i64 = row.get(5)?;
            let created_at_ts: i64 = row.get(3)?;
            let updated_at_ts: i64 = row.get(4)?;
            entries.push(ChatSessionSummary {
                session_id,
                title,
                preview,
                source: row.get(2)?,
                status: row.get(8)?,
                turn_count: turn_count.max(0) as usize,
                created_at_ts: created_at_ts.max(0) as u64,
                updated_at_ts: updated_at_ts.max(0) as u64,
            });
        }
        Ok(entries)
    }

    pub async fn load_chat_messages(&self, session_id: &str) -> anyhow::Result<Vec<ChatMessage>> {
        let mut rows = self
            .db
            .connection()
            .query(
                r#"SELECT content_json
                   FROM chat_messages
                   WHERE session_id = ?
                   ORDER BY message_index ASC"#,
                [session_id],
            )
            .await?;
        let mut messages = Vec::new();
        while let Some(row) = rows.next().await? {
            let content_json: String = row.get(0)?;
            messages.push(serde_json::from_str(&content_json)?);
        }
        Ok(messages)
    }

    /// List recent tool calls, most recent first.
    pub async fn list_recent_tool_calls(&self, limit: usize) -> anyhow::Result<Vec<ToolCallEntry>> {
        let conn = self.db.connection();
        let mut rows = conn
            .query(
                r#"SELECT tool_call_id, session_id, turn_id, tool_name, arguments_json,
                          result_json, status, error, started_at_ts, completed_at_ts
                   FROM chat_tool_calls ORDER BY started_at_ts DESC LIMIT ?"#,
                (limit as i64,),
            )
            .await?;

        let mut entries = Vec::new();
        while let Some(row) = rows.next().await? {
            let started: i64 = row.get(8)?;
            let completed: Option<i64> = row.get(9)?;
            entries.push(ToolCallEntry {
                tool_call_id: row.get(0)?,
                session_id: row.get(1)?,
                turn_id: row.get(2)?,
                tool_name: row.get(3)?,
                arguments_json: row.get(4)?,
                result_json: row.get(5)?,
                status: row.get(6)?,
                error: row.get(7)?,
                started_at_ts: started as u64,
                completed_at_ts: completed.map(|v| v as u64),
            });
        }
        Ok(entries)
    }

    pub async fn upsert_mcp_statuses(
        &self,
        statuses: &[McpConnectionStatus],
    ) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        for status in statuses {
            self.db
                .connection()
                .execute(
                    r#"INSERT INTO mcp_servers (
                        server_name, command, args_json, status, error, tool_count, updated_at_ts
                    ) VALUES (?, NULL, '[]', ?, ?, ?, ?)
                    ON CONFLICT(server_name) DO UPDATE SET
                        status = excluded.status,
                        error = excluded.error,
                        tool_count = excluded.tool_count,
                        updated_at_ts = excluded.updated_at_ts"#,
                    (
                        status.server_name.as_str(),
                        if status.connected {
                            "connected"
                        } else {
                            "failed"
                        },
                        status
                            .error
                            .clone()
                            .map(turso::Value::from)
                            .unwrap_or(turso::Value::Null),
                        status.tool_count as i64,
                        now,
                    ),
                )
                .await?;
        }
        Ok(())
    }

    pub async fn upsert_mcp_tools(&self, tools: &[McpToolInfo]) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        for tool in tools {
            self.db
                .connection()
                .execute(
                    r#"INSERT INTO mcp_tools (
                        qualified_name, server_name, tool_name, description,
                        input_schema_json, updated_at_ts
                    ) VALUES (?, ?, ?, ?, ?, ?)
                    ON CONFLICT(qualified_name) DO UPDATE SET
                        description = excluded.description,
                        input_schema_json = excluded.input_schema_json,
                        updated_at_ts = excluded.updated_at_ts"#,
                    (
                        tool.qualified_name.as_str(),
                        tool.server_name.as_str(),
                        tool.tool_name.as_str(),
                        tool.description.as_str(),
                        serde_json::to_string(&tool.input_schema)?,
                        now,
                    ),
                )
                .await?;
        }
        Ok(())
    }

    pub async fn upsert_skill_packages(&self, packages: &[SkillPackage]) -> anyhow::Result<()> {
        let now = chrono::Utc::now().timestamp_millis();
        for package in packages {
            self.db
                .connection()
                .execute(
                    r#"INSERT INTO skills (
                        skill_id, name, description, root_path, skill_md_path,
                        scripts_json, status, updated_at_ts
                    ) VALUES (?, ?, ?, ?, ?, ?, 'loaded', ?)
                    ON CONFLICT(skill_id) DO UPDATE SET
                        name = excluded.name,
                        description = excluded.description,
                        root_path = excluded.root_path,
                        skill_md_path = excluded.skill_md_path,
                        scripts_json = excluded.scripts_json,
                        status = excluded.status,
                        updated_at_ts = excluded.updated_at_ts"#,
                    (
                        package.id.as_str(),
                        package.name.as_str(),
                        package.description.as_str(),
                        package.root_path.as_str(),
                        package.skill_md_path.as_str(),
                        serde_json::to_string(&package.scripts)?,
                        now,
                    ),
                )
                .await?;
        }
        Ok(())
    }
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

fn row_to_record(row: &turso::Row) -> anyhow::Result<MemoryRecord> {
    Ok(MemoryRecord {
        memory_id: row.get(0)?,
        kind: row.get::<String>(1)?.parse()?,
        content: row.get(2)?,
        summary: row.get(3)?,
        tier: row.get::<String>(4)?.parse()?,
        status: row.get::<String>(5)?.parse()?,
        source_type: row.get(6)?,
        importance_score: row.get(7)?,
        core_identity_score: row.get(8)?,
        mention_count: row.get(9)?,
        reuse_count: row.get(10)?,
        confidence: row.get(11)?,
        stability_score: row.get(12)?,
        contradiction_risk: row.get(13)?,
        first_seen_at_ts: row.get(14)?,
        last_seen_at_ts: row.get(15)?,
        last_used_at_ts: row.get(16)?,
        origin_event_id: row.get(17)?,
    })
}

fn row_to_action(row: &turso::Row) -> anyhow::Result<EvolutionAction> {
    Ok(EvolutionAction {
        action_id: row.get(0)?,
        action_type: row.get::<String>(1)?.parse()?,
        memory_id: row.get(2)?,
        session_id: row.get(3)?,
        detail_json: row.get(4)?,
        created_at_ts: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::schema;
    use crate::memory::types::MemoryKind;

    async fn setup() -> (tempfile::TempDir, MemoryStore) {
        let tmp = tempfile::TempDir::new().unwrap();
        let db_path = tmp.path().join("test.db");
        let db = Database::open(db_path.to_str().unwrap()).await.unwrap();
        schema::init_schema(&db).await.unwrap();
        let store = MemoryStore::new(Arc::new(db));
        (tmp, store)
    }

    fn sample_record(id: &str) -> MemoryRecord {
        MemoryRecord {
            memory_id: id.to_string(),
            kind: MemoryKind::User,
            content: "test content for memory".to_string(),
            summary: Some("test summary".to_string()),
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
    async fn test_upsert_and_get() {
        let (_tmp, store) = setup().await;
        let record = sample_record("mem-1");

        store.upsert_record(&record).await.unwrap();
        let fetched = store.get_record("mem-1").await.unwrap().unwrap();
        assert_eq!(fetched.memory_id, "mem-1");
        assert_eq!(fetched.content, "test content for memory");
        assert_eq!(fetched.kind, MemoryKind::User);
        assert_eq!(fetched.tier, MemoryTier::Short);
        assert_eq!(fetched.status, MemoryStatus::Active);

        let missing = store.get_record("nonexistent").await.unwrap();
        assert!(missing.is_none());
    }

    #[tokio::test]
    async fn test_upsert_updates_existing() {
        let (_tmp, store) = setup().await;
        let mut record = sample_record("mem-2");
        store.upsert_record(&record).await.unwrap();

        record.content = "updated content".to_string();
        record.importance_score = 0.9;
        store.upsert_record(&record).await.unwrap();

        let fetched = store.get_record("mem-2").await.unwrap().unwrap();
        assert_eq!(fetched.content, "updated content");
        assert!((fetched.importance_score - 0.9).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn test_list_records_with_filter() {
        let (_tmp, store) = setup().await;

        let mut r1 = sample_record("mem-a");
        r1.tier = MemoryTier::Short;
        r1.status = MemoryStatus::Active;
        store.upsert_record(&r1).await.unwrap();

        let mut r2 = sample_record("mem-b");
        r2.tier = MemoryTier::Long;
        r2.status = MemoryStatus::Pruned;
        store.upsert_record(&r2).await.unwrap();

        let all = store.list_records(None, None).await.unwrap();
        assert_eq!(all.len(), 2);

        let short = store
            .list_records(Some(MemoryTier::Short), None)
            .await
            .unwrap();
        assert_eq!(short.len(), 1);
        assert_eq!(short[0].memory_id, "mem-a");

        let active = store
            .list_records(None, Some(MemoryStatus::Active))
            .await
            .unwrap();
        assert_eq!(active.len(), 1);

        let long_pruned = store
            .list_records(Some(MemoryTier::Long), Some(MemoryStatus::Pruned))
            .await
            .unwrap();
        assert_eq!(long_pruned.len(), 1);
        assert_eq!(long_pruned[0].memory_id, "mem-b");
    }

    #[tokio::test]
    async fn test_list_all_active() {
        let (_tmp, store) = setup().await;

        let mut r1 = sample_record("mem-x");
        r1.status = MemoryStatus::Active;
        store.upsert_record(&r1).await.unwrap();

        let mut r2 = sample_record("mem-y");
        r2.status = MemoryStatus::Pruned;
        store.upsert_record(&r2).await.unwrap();

        let active = store.list_all_active().await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].memory_id, "mem-x");
    }

    #[tokio::test]
    async fn test_update_status() {
        let (_tmp, store) = setup().await;
        let record = sample_record("mem-s");
        store.upsert_record(&record).await.unwrap();

        store
            .update_status("mem-s", MemoryStatus::Merged)
            .await
            .unwrap();

        let fetched = store.get_record("mem-s").await.unwrap().unwrap();
        assert_eq!(fetched.status, MemoryStatus::Merged);
    }

    #[tokio::test]
    async fn test_fts_search() {
        let (_tmp, store) = setup().await;
        assert!(store.fts_available().await.unwrap());

        let mut r1 = sample_record("fts-1");
        r1.content = "Rust programming language systems".to_string();
        r1.summary = Some("About Rust".to_string());
        store.upsert_record(&r1).await.unwrap();

        let mut r2 = sample_record("fts-2");
        r2.content = "Python machine learning data science".to_string();
        r2.summary = Some("About Python".to_string());
        store.upsert_record(&r2).await.unwrap();

        let mut direct_rows = store
            .connection()
            .query(
                "SELECT memory_id FROM memory_records WHERE content MATCH ? LIMIT 1",
                ["rust"],
            )
            .await
            .unwrap();
        assert!(direct_rows.next().await.unwrap().is_some());

        let results = store.fts_search("rust", None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory_id, "fts-1");

        let results = store.fts_search("python", None).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].memory_id, "fts-2");

        let empty = store.fts_search("x", None).await.unwrap();
        assert!(empty.is_empty());

        let mut r3 = sample_record("fts-3");
        r3.content = "more rust content here".to_string();
        r3.status = MemoryStatus::Pruned;
        store.upsert_record(&r3).await.unwrap();

        let results = store.fts_search("rust", None).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn test_evolution_actions() {
        let (_tmp, store) = setup().await;

        let action = EvolutionAction {
            action_id: "act-1".to_string(),
            action_type: EvolutionActionType::MemoryPromoted,
            memory_id: Some("mem-1".to_string()),
            session_id: Some("sess-1".to_string()),
            detail_json: r#"{"from":"short","to":"middle"}"#.to_string(),
            created_at_ts: 5000,
        };
        store.record_evolution_action(&action).await.unwrap();

        let recent = store.get_recent_evolution_actions(10).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].action_id, "act-1");
        assert_eq!(recent[0].action_type, EvolutionActionType::MemoryPromoted);
        assert_eq!(recent[0].detail_json, r#"{"from":"short","to":"middle"}"#);

        let action2 = EvolutionAction {
            action_id: "act-2".to_string(),
            action_type: EvolutionActionType::MemoryPruned,
            memory_id: None,
            session_id: None,
            detail_json: "{}".to_string(),
            created_at_ts: 6000,
        };
        store.record_evolution_action(&action2).await.unwrap();

        let by_type = store
            .get_evolution_actions_by_type_since(EvolutionActionType::MemoryPruned, 0)
            .await
            .unwrap();
        assert_eq!(by_type.len(), 1);
        assert_eq!(by_type[0].action_id, "act-2");

        let empty = store
            .get_evolution_actions_by_type_since(EvolutionActionType::DreamCompleted, 0)
            .await
            .unwrap();
        assert!(empty.is_empty());
    }

    #[tokio::test]
    async fn test_dream_runs() {
        let (_tmp, store) = setup().await;

        assert!(store
            .get_last_completed_dream_run_ts()
            .await
            .unwrap()
            .is_none());

        store.create_dream_run("run-1", 10000).await.unwrap();

        assert!(store
            .get_last_completed_dream_run_ts()
            .await
            .unwrap()
            .is_none());

        store
            .complete_dream_run(CompleteDreamRunInput {
                run_id: "run-1".to_string(),
                status: crate::memory::types::DreamRunStatus::Completed,
                completed_at_ts: 10500,
                batch_size: 5,
            })
            .await
            .unwrap();

        let ts = store.get_last_completed_dream_run_ts().await.unwrap();
        assert_eq!(ts, Some(10500));

        store.create_dream_run("run-2", 11000).await.unwrap();
        store
            .complete_dream_run(CompleteDreamRunInput {
                run_id: "run-2".to_string(),
                status: crate::memory::types::DreamRunStatus::Failed,
                completed_at_ts: 11200,
                batch_size: 0,
            })
            .await
            .unwrap();

        let ts = store.get_last_completed_dream_run_ts().await.unwrap();
        assert_eq!(ts, Some(10500));
    }

    #[tokio::test]
    async fn test_nullable_fields() {
        let (_tmp, store) = setup().await;
        let mut record = sample_record("null-fields");
        record.summary = None;
        record.last_used_at_ts = None;
        record.origin_event_id = None;
        store.upsert_record(&record).await.unwrap();

        let fetched = store.get_record("null-fields").await.unwrap().unwrap();
        assert!(fetched.summary.is_none());
        assert!(fetched.last_used_at_ts.is_none());
        assert!(fetched.origin_event_id.is_none());
    }

    #[tokio::test]
    async fn test_chat_turn_persistence() {
        let (_tmp, store) = setup().await;

        store.start_chat_turn("sess-1", "turn-1").await.unwrap();
        store
            .record_tool_call_start(
                "sess-1",
                "turn-1",
                "call-1",
                "echo",
                &serde_json::json!({"text": "hi"}),
            )
            .await
            .unwrap();
        store
            .record_tool_call_end("call-1", r#"{"text":"hi"}"#, true, None)
            .await
            .unwrap();
        store
            .persist_session_messages(
                "sess-1",
                "turn-1",
                &[
                    crate::llm::types::ChatMessage::UserParts(vec![
                        crate::llm::types::ChatContentPart::text("Context:\n- Workspace: /tmp\n"),
                        crate::llm::types::ChatContentPart::text("hi"),
                    ]),
                    crate::llm::types::ChatMessage::Assistant("hello".to_string()),
                    crate::llm::types::ChatMessage::Assistant(
                        r#"[tool call: shell({"command":"pwd"})]"#.to_string(),
                    ),
                ],
            )
            .await
            .unwrap();
        store
            .set_chat_session_title_if_empty("sess-1", "  First   conversation  ")
            .await
            .unwrap();
        store
            .finish_chat_turn("turn-1", "completed", None)
            .await
            .unwrap();

        let mut rows = store
            .connection()
            .query(
                "SELECT COUNT(*) FROM chat_messages WHERE session_id = ?",
                ["sess-1"],
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let count: i64 = row.get(0).unwrap();
        assert_eq!(count, 3);

        let mut rows = store
            .connection()
            .query(
                "SELECT status FROM chat_tool_calls WHERE tool_call_id = ?",
                ["call-1"],
            )
            .await
            .unwrap();
        let row = rows.next().await.unwrap().unwrap();
        let status: String = row.get(0).unwrap();
        assert_eq!(status, "completed");

        let sessions = store.list_chat_sessions(10).await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "sess-1");
        assert_eq!(sessions[0].title, "First conversation");
        assert_eq!(sessions[0].preview, "hello");
        assert_eq!(sessions[0].turn_count, 1);
        assert_eq!(sessions[0].status, "completed");

        let messages = store.load_chat_messages("sess-1").await.unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[0].text_for_storage(),
            "Context:\n- Workspace: /tmp\n\nhi"
        );
    }
}
