use crate::memory::db::Database;
use crate::memory::types::{
    CompleteDreamRunInput, EvolutionAction, EvolutionActionType, MemoryRecord,
    MemoryStatus, MemoryTier,
};

pub struct MemoryStore {
    db: Database,
}

impl MemoryStore {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    pub async fn upsert_record(&self, record: &MemoryRecord) -> anyhow::Result<()> {
        let conn = self.db.connection();
        let params: Vec<libsql::Value> = vec![
            record.memory_id.clone().into(),
            record.kind.to_string().into(),
            record.content.clone().into(),
            record.summary.clone().map(libsql::Value::from).unwrap_or(libsql::Value::Null),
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
            record.last_used_at_ts.map(libsql::Value::from).unwrap_or(libsql::Value::Null),
            record.origin_event_id.clone().map(libsql::Value::from).unwrap_or(libsql::Value::Null),
        ];
        conn
            .execute(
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

    pub async fn get_record(
        &self,
        memory_id: &str,
    ) -> anyhow::Result<Option<MemoryRecord>> {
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
        let mut params: Vec<libsql::Value> = Vec::new();

        if let Some(t) = tier {
            conditions.push("tier = ?");
            params.push(libsql::Value::from(t.to_string()));
        }
        if let Some(s) = status {
            conditions.push("status = ?");
            params.push(libsql::Value::from(s.to_string()));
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
            .query(
                "SELECT * FROM memory_records WHERE status = 'active'",
                (),
            )
            .await?;
        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(row_to_record(&row)?);
        }
        Ok(results)
    }

    pub async fn update_status(
        &self,
        memory_id: &str,
        status: MemoryStatus,
    ) -> anyhow::Result<()> {
        let conn = self.db.connection();
        conn.execute(
            "UPDATE memory_records SET status = ? WHERE memory_id = ?",
            (status.to_string(), memory_id),
        )
        .await?;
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
        let mut rows = conn
            .query(
                r#"SELECT r.* FROM memory_records_fts f
                   JOIN memory_records r ON r.rowid = f.rowid
                   WHERE memory_records_fts MATCH ?
                   AND r.status = 'active'
                   ORDER BY rank
                   LIMIT ?"#,
                (fts_query, limit_val),
            )
            .await?;

        let mut results = Vec::new();
        while let Some(row) = rows.next().await? {
            results.push(row_to_record(&row)?);
        }
        Ok(results)
    }

    pub async fn record_evolution_action(
        &self,
        action: &EvolutionAction,
    ) -> anyhow::Result<()> {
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

    pub async fn create_dream_run(
        &self,
        run_id: &str,
        started_at_ts: i64,
    ) -> anyhow::Result<()> {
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

    pub async fn complete_dream_run(
        &self,
        input: CompleteDreamRunInput,
    ) -> anyhow::Result<()> {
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
}

fn row_to_record(row: &libsql::Row) -> anyhow::Result<MemoryRecord> {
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

fn row_to_action(row: &libsql::Row) -> anyhow::Result<EvolutionAction> {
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
        let store = MemoryStore::new(db);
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

        let mut r1 = sample_record("fts-1");
        r1.content = "Rust programming language systems".to_string();
        r1.summary = Some("About Rust".to_string());
        store.upsert_record(&r1).await.unwrap();

        let mut r2 = sample_record("fts-2");
        r2.content = "Python machine learning data science".to_string();
        r2.summary = Some("About Python".to_string());
        store.upsert_record(&r2).await.unwrap();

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
}
