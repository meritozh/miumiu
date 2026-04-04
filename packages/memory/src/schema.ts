export interface SchemaDatabase {
  exec(sql: string): void;
  prepare(sql: string): {
    all(params?: Record<string, number | string | null>): Array<Record<string, number | string | null>>;
  };
}

const CURRENT_SCHEMA_VERSION = 3;

export const memorySchemaSql = `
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
    origin_event_id TEXT,
    FOREIGN KEY (origin_event_id) REFERENCES memory_events(event_id)
  );

  CREATE VIRTUAL TABLE IF NOT EXISTS memory_records_fts USING fts5(
    memory_id UNINDEXED,
    content,
    summary,
    content = 'memory_records',
    content_rowid = 'rowid'
  );

  CREATE TRIGGER IF NOT EXISTS memory_records_fts_after_insert
  AFTER INSERT ON memory_records BEGIN
    INSERT INTO memory_records_fts(rowid, memory_id, content, summary)
    VALUES (new.rowid, new.memory_id, new.content, new.summary);
  END;

  CREATE TRIGGER IF NOT EXISTS memory_records_fts_after_delete
  AFTER DELETE ON memory_records BEGIN
    INSERT INTO memory_records_fts(memory_records_fts, rowid, memory_id, content, summary)
    VALUES ('delete', old.rowid, old.memory_id, old.content, old.summary);
  END;

  CREATE TRIGGER IF NOT EXISTS memory_records_fts_after_update
  AFTER UPDATE ON memory_records BEGIN
    INSERT INTO memory_records_fts(memory_records_fts, rowid, memory_id, content, summary)
    VALUES ('delete', old.rowid, old.memory_id, old.content, old.summary);
    INSERT INTO memory_records_fts(rowid, memory_id, content, summary)
    VALUES (new.rowid, new.memory_id, new.content, new.summary);
  END;

  CREATE TABLE IF NOT EXISTS memory_links (
    link_id TEXT PRIMARY KEY,
    from_memory_id TEXT NOT NULL,
    to_memory_id TEXT NOT NULL,
    link_type TEXT NOT NULL,
    strength REAL NOT NULL,
    created_at_ts INTEGER NOT NULL,
    FOREIGN KEY (from_memory_id) REFERENCES memory_records(memory_id),
    FOREIGN KEY (to_memory_id) REFERENCES memory_records(memory_id)
  );

  CREATE TABLE IF NOT EXISTS memory_usage (
    usage_id TEXT PRIMARY KEY,
    memory_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    task_id TEXT,
    used_in_turn INTEGER NOT NULL,
    retrieval_reason TEXT NOT NULL,
    outcome TEXT NOT NULL,
    created_at_ts INTEGER NOT NULL,
    FOREIGN KEY (memory_id) REFERENCES memory_records(memory_id)
  );

  CREATE TABLE IF NOT EXISTS memory_audit (
    audit_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    turn_id TEXT,
    audit_type TEXT NOT NULL,
    memory_id TEXT,
    detail_json TEXT,
    created_at_ts INTEGER NOT NULL,
    FOREIGN KEY (memory_id) REFERENCES memory_records(memory_id)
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

  CREATE INDEX IF NOT EXISTS idx_memory_events_event_date
    ON memory_events(event_date);

  CREATE INDEX IF NOT EXISTS idx_memory_records_kind_tier_status
    ON memory_records(kind, tier, status);

  CREATE INDEX IF NOT EXISTS idx_memory_records_last_used
    ON memory_records(last_used_at_ts);

  CREATE INDEX IF NOT EXISTS idx_memory_usage_memory_created
    ON memory_usage(memory_id, created_at_ts);

  CREATE INDEX IF NOT EXISTS idx_memory_evolution_actions_created
    ON memory_evolution_actions(created_at_ts DESC);
`;

export function initializeMemorySchema(db: SchemaDatabase): void {
  db.exec(memorySchemaSql);
  const userVersion = getUserVersion(db);
  let shouldRebuildFts = false;

  if (userVersion < 2) {
    migrateLegacyMemoriesTable(db);
    shouldRebuildFts = hasUnindexedMemoryRecords(db);
  }

  if (userVersion < 3) {
    migrateMemoryEvolutionActionsTableToNullable(db);
  }

  if (userVersion < CURRENT_SCHEMA_VERSION) {
    db.exec(`PRAGMA user_version = ${CURRENT_SCHEMA_VERSION};`);
  }

  if (shouldRebuildFts) {
    db.exec("INSERT INTO memory_records_fts(memory_records_fts) VALUES('rebuild');");
  }
}

function getUserVersion(db: SchemaDatabase): number {
  const row = db.prepare('PRAGMA user_version;').all()[0] as { user_version?: number } | undefined;

  return row?.user_version ?? 0;
}

function migrateLegacyMemoriesTable(db: SchemaDatabase): void {
  const legacyTableExists = db.prepare(`
    SELECT name
    FROM sqlite_master
    WHERE type = 'table' AND name = 'memories'
  `).all().length > 0;

  if (!legacyTableExists) {
    return;
  }

  db.exec(`
    INSERT OR IGNORE INTO memory_records (
      memory_id,
      kind,
      content,
      summary,
      tier,
      status,
      source_type,
      importance_score,
      core_identity_score,
      mention_count,
      reuse_count,
      confidence,
      stability_score,
      contradiction_risk,
      first_seen_at_ts,
      last_seen_at_ts,
      last_used_at_ts,
      origin_event_id
    )
    SELECT
      memory_id,
      kind,
      content,
      NULL,
      CASE
        WHEN tier IN ('short', 'middle', 'long') THEN tier
        ELSE 'middle'
      END,
      status,
      'legacy',
      importance_score,
      0,
      mention_count,
      0,
      confidence,
      confidence,
      0,
      0,
      0,
      NULL,
      NULL
    FROM memories;
  `);
}

function hasUnindexedMemoryRecords(db: SchemaDatabase): boolean {
  return db.prepare(`
    SELECT memory_records.rowid
    FROM memory_records
    LEFT JOIN memory_records_fts ON memory_records_fts.rowid = memory_records.rowid
    WHERE memory_records_fts.rowid IS NULL
    LIMIT 1
  `).all().length > 0;
}

function migrateMemoryEvolutionActionsTableToNullable(db: SchemaDatabase): void {
  const tableInfo = db.prepare('PRAGMA table_info(memory_evolution_actions);').all() as Array<{
    name?: string;
    notnull?: number;
  }>;

  const requiresMigration = tableInfo.some((column) => {
    if (column.name !== 'memory_id' && column.name !== 'session_id') {
      return false;
    }

    return Number(column.notnull ?? 0) === 1;
  });

  if (!requiresMigration) {
    return;
  }

  db.exec(`
    DROP INDEX IF EXISTS idx_memory_evolution_actions_created;

    ALTER TABLE memory_evolution_actions RENAME TO memory_evolution_actions_legacy;

    CREATE TABLE memory_evolution_actions (
      action_id TEXT PRIMARY KEY,
      action_type TEXT NOT NULL,
      memory_id TEXT,
      session_id TEXT,
      detail_json TEXT NOT NULL,
      created_at_ts INTEGER NOT NULL
    );

    INSERT INTO memory_evolution_actions (
      action_id,
      action_type,
      memory_id,
      session_id,
      detail_json,
      created_at_ts
    )
    SELECT
      action_id,
      action_type,
      memory_id,
      session_id,
      detail_json,
      created_at_ts
    FROM memory_evolution_actions_legacy;

    DROP TABLE memory_evolution_actions_legacy;

    CREATE INDEX IF NOT EXISTS idx_memory_evolution_actions_created
      ON memory_evolution_actions(created_at_ts DESC);
  `);
}
