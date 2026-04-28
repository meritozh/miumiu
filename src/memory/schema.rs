use crate::memory::db::Database;

pub const SCHEMA_VERSION: i64 = 1;

const TABLES_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS memory_records (
  memory_id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  content TEXT NOT NULL,
  summary TEXT,
  tier TEXT NOT NULL,
  status TEXT NOT NULL,
  source_type TEXT NOT NULL,
  importance_score REAL NOT NULL,
  core_identity_score REAL NOT NULL,
  mention_count INTEGER NOT NULL,
  reuse_count INTEGER NOT NULL,
  confidence REAL NOT NULL,
  stability_score REAL NOT NULL,
  contradiction_risk REAL NOT NULL,
  first_seen_at_ts INTEGER NOT NULL,
  last_seen_at_ts INTEGER NOT NULL,
  last_used_at_ts INTEGER,
  origin_event_id TEXT
);

CREATE TABLE IF NOT EXISTS memory_events (
  event_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  task_id TEXT,
  agent_id TEXT,
  event_type TEXT NOT NULL,
  source_type TEXT NOT NULL,
  content TEXT NOT NULL,
  raw_payload_json TEXT,
  created_at_ts INTEGER NOT NULL,
  created_at_iso TEXT NOT NULL,
  event_date TEXT NOT NULL,
  importance_hint REAL,
  confidence_hint REAL
);

CREATE TABLE IF NOT EXISTS memory_usage (
  usage_id TEXT PRIMARY KEY,
  memory_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  task_id TEXT,
  used_in_turn INTEGER NOT NULL,
  retrieval_reason TEXT NOT NULL,
  outcome TEXT NOT NULL,
  created_at_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS memory_links (
  link_id TEXT PRIMARY KEY,
  from_memory_id TEXT NOT NULL,
  to_memory_id TEXT NOT NULL,
  link_type TEXT NOT NULL,
  strength REAL NOT NULL,
  created_at_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS memory_evolution_actions (
  action_id TEXT PRIMARY KEY,
  action_type TEXT NOT NULL,
  memory_id TEXT,
  session_id TEXT,
  detail_json TEXT NOT NULL,
  created_at_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS memory_dream_runs (
  dream_run_id TEXT PRIMARY KEY,
  status TEXT NOT NULL,
  batch_size INTEGER NOT NULL,
  started_at_ts INTEGER NOT NULL,
  completed_at_ts INTEGER
);

CREATE TABLE IF NOT EXISTS memory_audit (
  audit_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  turn_id TEXT,
  audit_type TEXT NOT NULL,
  memory_id TEXT,
  detail_json TEXT,
  created_at_ts INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_memory_events_event_date ON memory_events(event_date);
CREATE INDEX IF NOT EXISTS idx_memory_records_kind_tier_status ON memory_records(kind, tier, status);
CREATE INDEX IF NOT EXISTS idx_memory_records_last_used ON memory_records(last_used_at_ts);
CREATE INDEX IF NOT EXISTS idx_memory_usage_memory_created ON memory_usage(memory_id, created_at_ts);
CREATE INDEX IF NOT EXISTS idx_memory_evolution_actions_created ON memory_evolution_actions(created_at_ts DESC);
"#;

const FTS_DDL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS memory_records_fts USING fts5(
  memory_id UNINDEXED,
  content,
  summary,
  content='memory_records',
  content_rowid='rowid'
);
"#;

const TRIGGERS_DDL: &str = r#"
CREATE TRIGGER IF NOT EXISTS memory_records_fts_ai AFTER INSERT ON memory_records BEGIN
  INSERT INTO memory_records_fts(rowid, memory_id, content, summary)
  VALUES (new.rowid, new.memory_id, new.content, new.summary);
END;

CREATE TRIGGER IF NOT EXISTS memory_records_fts_ad AFTER DELETE ON memory_records BEGIN
  INSERT INTO memory_records_fts(memory_records_fts, rowid, memory_id, content, summary)
  VALUES ('delete', old.rowid, old.memory_id, old.content, old.summary);
END;

CREATE TRIGGER IF NOT EXISTS memory_records_fts_au AFTER UPDATE ON memory_records BEGIN
  INSERT INTO memory_records_fts(memory_records_fts, rowid, memory_id, content, summary)
  VALUES ('delete', old.rowid, old.memory_id, old.content, old.summary);
  INSERT INTO memory_records_fts(rowid, memory_id, content, summary)
  VALUES (new.rowid, new.memory_id, new.content, new.summary);
END;
"#;

pub async fn init_schema(db: &Database) -> anyhow::Result<()> {
    let conn = db.connection();

    let mut rows = conn.query("PRAGMA user_version", ()).await?;
    let current_version = match rows.next().await? {
        Some(row) => row.get::<i64>(0)?,
        None => 0,
    };

    if current_version >= SCHEMA_VERSION {
        return Ok(());
    }

    conn.execute_batch(TABLES_DDL).await?;
    conn.execute_batch(FTS_DDL).await?;
    conn.execute_batch(TRIGGERS_DDL).await?;
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
        .await?;

    Ok(())
}
