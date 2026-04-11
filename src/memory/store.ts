import type { DatabaseSync } from "node:sqlite";
import type {
  EvolutionAction,
  EvolutionActionType,
  MemoryRecord,
  MemoryStatus,
  MemoryTier,
} from "./types.ts";

export interface MemoryStore {
  upsertRecord(record: MemoryRecord): void;
  getRecord(memoryId: string): MemoryRecord | null;
  listRecords(filter?: {
    tier?: MemoryTier;
    status?: MemoryStatus;
  }): MemoryRecord[];
  listAllActive(): MemoryRecord[];
  updateStatus(memoryId: string, status: MemoryStatus): void;
  ftsSearch(query: string, limit?: number): MemoryRecord[];
  recordEvolutionAction(action: EvolutionAction): void;
  getRecentEvolutionActions(limit: number): EvolutionAction[];
  createDreamRun(runId: string, startedAtTs: number): void;
  completeDreamRun(input: {
    runId: string;
    status: "completed" | "failed";
    completedAtTs: number;
    batchSize: number;
  }): void;
  getLastCompletedDreamRunTs(): number | null;
  getEvolutionActionsByTypeSince(
    actionType: EvolutionActionType,
    sinceTs: number,
  ): EvolutionAction[];
}

export function createMemoryStore(db: DatabaseSync): MemoryStore {
  const upsertStmt = db.prepare(`
    INSERT INTO memory_records (
      memory_id, kind, content, summary, tier, status, source_type,
      importance_score, core_identity_score, mention_count, reuse_count,
      confidence, stability_score, contradiction_risk,
      first_seen_at_ts, last_seen_at_ts, last_used_at_ts, origin_event_id
    ) VALUES (
      :memoryId, :kind, :content, :summary, :tier, :status, :sourceType,
      :importanceScore, :coreIdentityScore, :mentionCount, :reuseCount,
      :confidence, :stabilityScore, :contradictionRisk,
      :firstSeenAtTs, :lastSeenAtTs, :lastUsedAtTs, :originEventId
    ) ON CONFLICT(memory_id) DO UPDATE SET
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
      last_used_at_ts = excluded.last_used_at_ts
  `);

  const getStmt = db.prepare(
    "SELECT * FROM memory_records WHERE memory_id = ?",
  );

  const updateStatusStmt = db.prepare(
    "UPDATE memory_records SET status = ? WHERE memory_id = ?",
  );

  const insertActionStmt = db.prepare(`
    INSERT INTO memory_evolution_actions (
      action_id, action_type, memory_id, session_id, detail_json, created_at_ts
    ) VALUES (?, ?, ?, ?, ?, ?)
  `);

  const recentActionsStmt = db.prepare(
    "SELECT * FROM memory_evolution_actions ORDER BY created_at_ts DESC LIMIT ?",
  );

  const createDreamRunStmt = db.prepare(`
    INSERT INTO memory_dream_runs (
      dream_run_id, status, batch_size, started_at_ts, completed_at_ts
    ) VALUES (?, 'started', 0, ?, NULL)
  `);

  const completeDreamRunStmt = db.prepare(`
    UPDATE memory_dream_runs
    SET status = ?, completed_at_ts = ?, batch_size = ?
    WHERE dream_run_id = ?
  `);

  const lastCompletedDreamRunStmt = db.prepare(`
    SELECT MAX(completed_at_ts) AS ts
    FROM memory_dream_runs
    WHERE status = 'completed'
  `);

  const actionsByTypeSinceStmt = db.prepare(`
    SELECT * FROM memory_evolution_actions
    WHERE action_type = ? AND created_at_ts > ?
    ORDER BY created_at_ts ASC
  `);

  function rowToRecord(row: Record<string, unknown>): MemoryRecord {
    return {
      memoryId: row.memory_id as string,
      kind: row.kind as MemoryRecord["kind"],
      content: row.content as string,
      summary: row.summary as string | null,
      tier: row.tier as MemoryRecord["tier"],
      status: row.status as MemoryRecord["status"],
      sourceType: row.source_type as string,
      importanceScore: row.importance_score as number,
      coreIdentityScore: row.core_identity_score as number,
      mentionCount: row.mention_count as number,
      reuseCount: row.reuse_count as number,
      confidence: row.confidence as number,
      stabilityScore: row.stability_score as number,
      contradictionRisk: row.contradiction_risk as number,
      firstSeenAtTs: row.first_seen_at_ts as number,
      lastSeenAtTs: row.last_seen_at_ts as number,
      lastUsedAtTs: row.last_used_at_ts as number | null,
      originEventId: row.origin_event_id as string | null,
    };
  }

  function rowToAction(row: Record<string, unknown>): EvolutionAction {
    return {
      actionId: row.action_id as string,
      actionType: row.action_type as EvolutionAction["actionType"],
      memoryId: row.memory_id as string | null,
      sessionId: row.session_id as string | null,
      detailJson: row.detail_json as string,
      createdAtTs: row.created_at_ts as number,
    };
  }

  return {
    upsertRecord(record: MemoryRecord): void {
      upsertStmt.run({
        memoryId: record.memoryId,
        kind: record.kind,
        content: record.content,
        summary: record.summary,
        tier: record.tier,
        status: record.status,
        sourceType: record.sourceType,
        importanceScore: record.importanceScore,
        coreIdentityScore: record.coreIdentityScore,
        mentionCount: record.mentionCount,
        reuseCount: record.reuseCount,
        confidence: record.confidence,
        stabilityScore: record.stabilityScore,
        contradictionRisk: record.contradictionRisk,
        firstSeenAtTs: record.firstSeenAtTs,
        lastSeenAtTs: record.lastSeenAtTs,
        lastUsedAtTs: record.lastUsedAtTs,
        originEventId: record.originEventId,
      });
    },

    getRecord(memoryId: string): MemoryRecord | null {
      const row = getStmt.get(memoryId) as Record<string, unknown> | undefined;
      return row ? rowToRecord(row) : null;
    },

    listRecords(filter?: {
      tier?: MemoryTier;
      status?: MemoryStatus;
    }): MemoryRecord[] {
      const conditions: string[] = [];
      const params: Array<string | number | null> = [];

      if (filter?.tier) {
        conditions.push("tier = ?");
        params.push(filter.tier);
      }
      if (filter?.status) {
        conditions.push("status = ?");
        params.push(filter.status);
      }

      const where = conditions.length > 0
        ? `WHERE ${conditions.join(" AND ")}`
        : "";
      const rows = db
        .prepare(`SELECT * FROM memory_records ${where}`)
        .all(...params) as Array<Record<string, unknown>>;
      return rows.map(rowToRecord);
    },

    listAllActive(): MemoryRecord[] {
      const rows = db
        .prepare("SELECT * FROM memory_records WHERE status = 'active'")
        .all() as Array<Record<string, unknown>>;
      return rows.map(rowToRecord);
    },

    updateStatus(memoryId: string, status: MemoryStatus): void {
      updateStatusStmt.run(status, memoryId);
    },

    ftsSearch(query: string, limit = 25): MemoryRecord[] {
      const tokens = query
        .toLowerCase()
        .match(/[a-z0-9]+/g)
        ?.filter((t) => t.length > 1);
      if (!tokens || tokens.length === 0) return [];

      const ftsQuery = tokens.map((t) => `${t}*`).join(" OR ");
      const rows = db
        .prepare(
          `SELECT r.* FROM memory_records_fts f
         JOIN memory_records r ON r.rowid = f.rowid
         WHERE memory_records_fts MATCH ?
         AND r.status = 'active'
         ORDER BY rank
         LIMIT ?`,
        )
        .all(ftsQuery, limit) as Array<Record<string, unknown>>;
      return rows.map(rowToRecord);
    },

    recordEvolutionAction(action: EvolutionAction): void {
      insertActionStmt.run(
        action.actionId,
        action.actionType,
        action.memoryId,
        action.sessionId,
        action.detailJson,
        action.createdAtTs,
      );
    },

    getRecentEvolutionActions(limit: number): EvolutionAction[] {
      const rows = recentActionsStmt.all(limit) as Array<
        Record<string, unknown>
      >;
      return rows.map(rowToAction);
    },

    createDreamRun(runId: string, startedAtTs: number): void {
      createDreamRunStmt.run(runId, startedAtTs);
    },

    completeDreamRun(input): void {
      completeDreamRunStmt.run(
        input.status,
        input.completedAtTs,
        input.batchSize,
        input.runId,
      );
    },

    getLastCompletedDreamRunTs(): number | null {
      const row = lastCompletedDreamRunStmt.get() as
        | { ts: number | null }
        | undefined;
      return row?.ts ?? null;
    },

    getEvolutionActionsByTypeSince(
      actionType: EvolutionActionType,
      sinceTs: number,
    ): EvolutionAction[] {
      const rows = actionsByTypeSinceStmt.all(actionType, sinceTs) as Array<
        Record<string, unknown>
      >;
      return rows.map(rowToAction);
    },
  };
}
