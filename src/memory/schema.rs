use crate::memory::db::Database;

pub const SCHEMA_VERSION: i64 = 3;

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

const EMBEDDINGS_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS memory_embeddings (
  memory_id TEXT PRIMARY KEY,
  vector_blob BLOB NOT NULL,
  dimensions INTEGER NOT NULL,
  model_id TEXT NOT NULL,
  created_at_ts INTEGER NOT NULL,
  FOREIGN KEY(memory_id) REFERENCES memory_records(memory_id) ON DELETE CASCADE
);
"#;

const FTS_DDL: &str = r#"
CREATE INDEX IF NOT EXISTS idx_memory_records_fts
ON memory_records USING fts (content, summary);
"#;

const RUNTIME_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS chat_sessions (
  session_id TEXT PRIMARY KEY,
  title TEXT,
  source TEXT NOT NULL,
  created_at_ts INTEGER NOT NULL,
  updated_at_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS chat_turns (
  turn_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  status TEXT NOT NULL,
  started_at_ts INTEGER NOT NULL,
  completed_at_ts INTEGER,
  error TEXT,
  FOREIGN KEY(session_id) REFERENCES chat_sessions(session_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS chat_messages (
  message_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  turn_id TEXT,
  message_index INTEGER NOT NULL,
  role TEXT NOT NULL,
  content_json TEXT NOT NULL,
  content_text TEXT NOT NULL,
  created_at_ts INTEGER NOT NULL,
  FOREIGN KEY(session_id) REFERENCES chat_sessions(session_id) ON DELETE CASCADE,
  FOREIGN KEY(turn_id) REFERENCES chat_turns(turn_id) ON DELETE SET NULL,
  UNIQUE(session_id, message_index)
);

CREATE TABLE IF NOT EXISTS chat_tool_calls (
  tool_call_id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  tool_name TEXT NOT NULL,
  arguments_json TEXT NOT NULL,
  result_json TEXT,
  status TEXT NOT NULL,
  error TEXT,
  started_at_ts INTEGER NOT NULL,
  completed_at_ts INTEGER,
  FOREIGN KEY(session_id) REFERENCES chat_sessions(session_id) ON DELETE CASCADE,
  FOREIGN KEY(turn_id) REFERENCES chat_turns(turn_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS mcp_servers (
  server_name TEXT PRIMARY KEY,
  command TEXT,
  args_json TEXT NOT NULL,
  status TEXT NOT NULL,
  error TEXT,
  tool_count INTEGER NOT NULL,
  updated_at_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS mcp_tools (
  qualified_name TEXT PRIMARY KEY,
  server_name TEXT NOT NULL,
  tool_name TEXT NOT NULL,
  description TEXT NOT NULL,
  input_schema_json TEXT NOT NULL,
  updated_at_ts INTEGER NOT NULL,
  FOREIGN KEY(server_name) REFERENCES mcp_servers(server_name) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS skills (
  skill_id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  description TEXT NOT NULL,
  root_path TEXT NOT NULL,
  skill_md_path TEXT NOT NULL,
  scripts_json TEXT NOT NULL,
  status TEXT NOT NULL,
  updated_at_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS workflows (
  workflow_id TEXT PRIMARY KEY,
  enabled INTEGER NOT NULL,
  definition_json TEXT NOT NULL,
  source_path TEXT,
  updated_at_ts INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS workflow_runs (
  run_id TEXT PRIMARY KEY,
  workflow_id TEXT NOT NULL,
  status TEXT NOT NULL,
  started_at_ts INTEGER NOT NULL,
  completed_at_ts INTEGER,
  output_json TEXT,
  error TEXT,
  FOREIGN KEY(workflow_id) REFERENCES workflows(workflow_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS workflow_step_runs (
  step_run_id TEXT PRIMARY KEY,
  run_id TEXT NOT NULL,
  workflow_id TEXT NOT NULL,
  step_id TEXT NOT NULL,
  step_index INTEGER NOT NULL,
  step_kind TEXT NOT NULL,
  status TEXT NOT NULL,
  started_at_ts INTEGER NOT NULL,
  completed_at_ts INTEGER,
  output_json TEXT,
  error TEXT,
  FOREIGN KEY(run_id) REFERENCES workflow_runs(run_id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS datasource_cursors (
  workflow_id TEXT NOT NULL,
  datasource_id TEXT NOT NULL,
  cursor_json TEXT NOT NULL,
  updated_at_ts INTEGER NOT NULL,
  PRIMARY KEY(workflow_id, datasource_id)
);

CREATE INDEX IF NOT EXISTS idx_chat_messages_session_index ON chat_messages(session_id, message_index);
CREATE INDEX IF NOT EXISTS idx_chat_turns_session_started ON chat_turns(session_id, started_at_ts DESC);
CREATE INDEX IF NOT EXISTS idx_chat_tool_calls_turn ON chat_tool_calls(turn_id, started_at_ts);
CREATE INDEX IF NOT EXISTS idx_workflow_runs_workflow_started ON workflow_runs(workflow_id, started_at_ts DESC);
CREATE INDEX IF NOT EXISTS idx_workflow_step_runs_run_index ON workflow_step_runs(run_id, step_index);
"#;

pub async fn init_schema(db: &Database) -> anyhow::Result<()> {
    let conn = db.connection();

    let mut rows = conn.query("PRAGMA user_version", ()).await?;
    let current_version = match rows.next().await? {
        Some(row) => row.get::<i64>(0)?,
        None => 0,
    };
    // Consume remaining rows and drop the handle so the prepared statement
    // is fully released before we run execute_batch below. Turso's
    // prepare_first (used by execute_batch) can silently return None when a
    // previously-prepared statement is still alive on the connection.
    while rows.next().await?.is_some() {}
    drop(rows);

    let had_existing_schema = existing_memory_schema(conn).await?;
    if current_version < SCHEMA_VERSION && had_existing_schema {
        create_turso_migration_backup(db.path())?;
    }

    if !had_existing_schema {
        execute_ddl(conn, TABLES_DDL).await?;
    }
    if current_version < 2 {
        match execute_ddl(conn, FTS_DDL).await {
            Ok(()) => {}
            Err(error) => {
                tracing::warn!("memory Tantivy FTS unavailable in current Turso build: {error}");
            }
        }
    }
    execute_ddl(conn, RUNTIME_DDL).await?;
    execute_ddl(conn, EMBEDDINGS_DDL).await?;

    if current_version < SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .await?;
    }

    Ok(())
}

async fn execute_ddl(conn: &turso::Connection, ddl: &str) -> anyhow::Result<()> {
    for statement in ddl.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if let Err(error) = conn.execute(statement, ()).await {
            // Legacy FTS schemas can make Turso ignore IF NOT EXISTS.
            if !error.to_string().contains("already exists") {
                return Err(error.into());
            }
        }
    }
    Ok(())
}

async fn existing_memory_schema(conn: &turso::Connection) -> anyhow::Result<bool> {
    let mut rows = conn
        .query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'memory_records'",
            (),
        )
        .await?;
    let exists = rows.next().await?.is_some();
    // Fully consume and drop the handle before any subsequent execute_batch.
    while rows.next().await?.is_some() {}
    drop(rows);
    Ok(exists)
}

fn create_turso_migration_backup(path: &str) -> anyhow::Result<()> {
    let db_path = std::path::Path::new(path);
    if !db_path.exists() {
        return Ok(());
    }

    let metadata = std::fs::metadata(db_path)?;
    if metadata.len() == 0 {
        return Ok(());
    }

    let stamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let file_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("miumiu.db");
    let backup_path = db_path.with_file_name(format!("{file_name}.turso-backup-{stamp}"));
    std::fs::copy(db_path, backup_path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::db::Database;

    #[tokio::test]
    async fn init_schema_creates_all_runtime_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let db = Database::open(path.to_str().unwrap()).await.unwrap();

        // init_schema must work as the first operation on a fresh database.
        // Previously, unconsumed query results (Rows) held prepared statements
        // alive, causing Turso's execute_batch/prepare_first to silently skip
        // all DDL statements.
        init_schema(&db).await.unwrap();

        let conn = db.connection();
        let mut rows = conn
            .query(
                "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
                (),
            )
            .await
            .unwrap();
        let mut tables = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            tables.push(row.get::<String>(0).unwrap());
        }
        drop(rows);

        for expected in [
            "memory_records",
            "chat_sessions",
            "chat_turns",
            "chat_messages",
            "chat_tool_calls",
            "mcp_servers",
            "mcp_tools",
            "skills",
            "workflows",
            "workflow_runs",
            "workflow_step_runs",
            "datasource_cursors",
        ] {
            assert!(
                tables.contains(&expected.to_string()),
                "table '{expected}' missing! tables: {tables:?}"
            );
        }
    }

    #[tokio::test]
    async fn init_schema_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let db = Database::open(path.to_str().unwrap()).await.unwrap();

        init_schema(&db).await.unwrap();
        // Running init_schema again must not fail (IF NOT EXISTS everywhere).
        init_schema(&db).await.unwrap();

        let conn = db.connection();
        let mut rows = conn
            .query(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'chat_sessions'",
                (),
            )
            .await
            .unwrap();
        assert!(rows.next().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn init_schema_migrates_persisted_version_one_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let path = path.to_str().unwrap();

        let legacy = Database::open(path).await.unwrap();
        legacy.connection().execute_batch(TABLES_DDL).await.unwrap();
        legacy
            .connection()
            .execute_batch("PRAGMA user_version = 1")
            .await
            .unwrap();
        legacy.close().await.unwrap();

        let db = Database::open(path).await.unwrap();
        init_schema(&db).await.unwrap();

        let mut rows = db
            .connection()
            .query(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name IN ('chat_sessions', 'memory_embeddings')
                 ORDER BY name",
                (),
            )
            .await
            .unwrap();
        let mut tables = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            tables.push(row.get::<String>(0).unwrap());
        }
        assert_eq!(tables, ["chat_sessions", "memory_embeddings"]);
    }

    #[tokio::test]
    async fn init_schema_repairs_missing_tables_at_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let path = path.to_str().unwrap();

        let incomplete = Database::open(path).await.unwrap();
        incomplete
            .connection()
            .execute_batch(TABLES_DDL)
            .await
            .unwrap();
        incomplete
            .connection()
            .execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))
            .await
            .unwrap();
        incomplete.close().await.unwrap();

        let db = Database::open(path).await.unwrap();
        init_schema(&db).await.unwrap();

        let mut rows = db
            .connection()
            .query(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name IN ('chat_turns', 'memory_embeddings')
                 ORDER BY name",
                (),
            )
            .await
            .unwrap();
        let mut tables = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            tables.push(row.get::<String>(0).unwrap());
        }
        assert_eq!(tables, ["chat_turns", "memory_embeddings"]);
    }
}
