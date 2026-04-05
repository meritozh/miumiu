import { mkdirSync } from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';
import type { MemoryAuditDetail, MemoryAuditType } from './audit.js';
import type { MemoryDreamRunRecord, MemoryEvolutionActionRecord } from './evolution-types.js';
import { initializeMemorySchema } from './schema.js';

const require = createRequire(import.meta.url);

interface Statement<TRow = unknown, TParams = Record<string, unknown>> {
  run(params: TParams): void;
  all(params?: TParams): TRow[];
}

interface DatabaseInstance {
  exec(sql: string): void;
  prepare<TRow = unknown, TParams = Record<string, unknown>>(sql: string): Statement<TRow, TParams>;
  transaction<TArgs extends unknown[], TResult>(fn: (...args: TArgs) => TResult): (...args: TArgs) => TResult;
}

type DatabaseConstructor = new (filename: string) => DatabaseInstance;

const Database = require('better-sqlite3') as DatabaseConstructor;

export interface MemoryEventRow {
  eventId: string;
  sessionId: string;
  taskId: string | null;
  agentId: string | null;
  eventType: string;
  sourceType: string;
  content: string;
  rawPayloadJson: string | null;
  createdAtTs: number;
  createdAtIso: string;
  eventDate: string;
  importanceHint: number | null;
  confidenceHint: number | null;
}

export interface MemoryRecordRow {
  memoryId: string;
  kind: string;
  content: string;
  summary: string | null;
  tier: 'short' | 'middle' | 'long';
  status: string;
  sourceType: string;
  importanceScore: number;
  coreIdentityScore: number;
  mentionCount: number;
  reuseCount: number;
  confidence: number;
  stabilityScore: number;
  contradictionRisk: number;
  firstSeenAtTs: number;
  lastSeenAtTs: number;
  lastUsedAtTs: number | null;
  originEventId: string | null;
}

export interface MemoryUsageRow {
  usageId: string;
  memoryId: string;
  sessionId: string;
  taskId: string | null;
  usedInTurn: number;
  retrievalReason: string;
  outcome: string;
  createdAtTs: number;
}

export interface MemoryLinkRow {
  linkId: string;
  fromMemoryId: string;
  toMemoryId: string;
  linkType: string;
  strength: number;
  createdAtTs: number;
}

export interface MemoryAuditRow {
  auditId: string;
  sessionId: string;
  turnId: string | null;
  auditType: MemoryAuditType;
  memoryId: string | null;
  detail: MemoryAuditDetail;
  createdAtTs: number;
}

export type MemoryEvolutionActionRow = MemoryEvolutionActionRecord;

export type MemoryDreamRunRow = MemoryDreamRunRecord;

interface StoredMemoryAuditRow {
  auditId: string;
  sessionId: string;
  turnId: string | null;
  auditType: MemoryAuditType;
  memoryId: string | null;
  detailJson: string;
  createdAtTs: number;
}

interface StoredMemoryAuditInsert {
  auditId: string;
  sessionId: string;
  turnId: string | null;
  auditType: MemoryAuditType;
  memoryId: string | null;
  detailJson: string;
  createdAtTs: number;
}

const DEFAULT_RECENT_EVOLUTION_ACTION_LIMIT = 100;

export interface MemoryStore {
  transaction<T>(callback: () => T): T;
  events: {
    append(row: MemoryEventRow): void;
    listByDate(eventDate: string): MemoryEventRow[];
  };
  records: {
    upsert(row: MemoryRecordRow): void;
    listActive(): MemoryRecordRow[];
  };
  usage: {
    append(row: MemoryUsageRow): void;
    listForMemory(memoryId: string): MemoryUsageRow[];
  };
  links: {
    append(row: MemoryLinkRow): void;
    listForMemory(memoryId: string): MemoryLinkRow[];
  };
  audit: {
    append(row: MemoryAuditRow): void;
    listForTurn(turnId: string): MemoryAuditRow[];
  };
  evolution: {
    appendAction(row: MemoryEvolutionActionRow): void;
    listAllActions(): MemoryEvolutionActionRow[];
    listDreamBacklogActions(): MemoryEvolutionActionRow[];
    listRecentActions(limit?: number): MemoryEvolutionActionRow[];
    appendDreamRun(row: MemoryDreamRunRow): void;
    listRecentDreamRuns(): MemoryDreamRunRow[];
  };
}

export function createMemoryStore(dbPath: string): MemoryStore {
  mkdirSync(path.dirname(dbPath), { recursive: true });

  const db = new Database(dbPath);
  db.exec('PRAGMA foreign_keys = ON');

  initializeMemorySchema(db);

  const appendEventStatement = db.prepare<void, MemoryEventRow>(`
    INSERT INTO memory_events (
      event_id,
      session_id,
      task_id,
      agent_id,
      event_type,
      source_type,
      content,
      raw_payload_json,
      created_at_ts,
      created_at_iso,
      event_date,
      importance_hint,
      confidence_hint
    ) VALUES (
      @eventId,
      @sessionId,
      @taskId,
      @agentId,
      @eventType,
      @sourceType,
      @content,
      @rawPayloadJson,
      @createdAtTs,
      @createdAtIso,
      @eventDate,
      @importanceHint,
      @confidenceHint
    )
  `);
  const listEventsByDateStatement = db.prepare<MemoryEventRow, { eventDate: string }>(`
    SELECT
      event_id AS eventId,
      session_id AS sessionId,
      task_id AS taskId,
      agent_id AS agentId,
      event_type AS eventType,
      source_type AS sourceType,
      content AS content,
      raw_payload_json AS rawPayloadJson,
      created_at_ts AS createdAtTs,
      created_at_iso AS createdAtIso,
      event_date AS eventDate,
      importance_hint AS importanceHint,
      confidence_hint AS confidenceHint
    FROM memory_events
    WHERE event_date = @eventDate
    ORDER BY created_at_ts ASC, event_id ASC
  `);

  const upsertRecordStatement = db.prepare<void, MemoryRecordRow>(`
    INSERT INTO memory_records (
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
    ) VALUES (
      @memoryId,
      @kind,
      @content,
      @summary,
      @tier,
      @status,
      @sourceType,
      @importanceScore,
      @coreIdentityScore,
      @mentionCount,
      @reuseCount,
      @confidence,
      @stabilityScore,
      @contradictionRisk,
      @firstSeenAtTs,
      @lastSeenAtTs,
      @lastUsedAtTs,
      @originEventId
    )
    ON CONFLICT(memory_id) DO UPDATE SET
      kind = excluded.kind,
      content = excluded.content,
      summary = excluded.summary,
      tier = excluded.tier,
      status = excluded.status,
      source_type = excluded.source_type,
      importance_score = excluded.importance_score,
      core_identity_score = excluded.core_identity_score,
      mention_count = excluded.mention_count,
      reuse_count = excluded.reuse_count,
      confidence = excluded.confidence,
      stability_score = excluded.stability_score,
      contradiction_risk = excluded.contradiction_risk,
      first_seen_at_ts = excluded.first_seen_at_ts,
      last_seen_at_ts = excluded.last_seen_at_ts,
      last_used_at_ts = excluded.last_used_at_ts,
      origin_event_id = excluded.origin_event_id
  `);
  const listActiveRecordsStatement = db.prepare<MemoryRecordRow>(`
    SELECT
      memory_id AS memoryId,
      kind AS kind,
      content AS content,
      summary AS summary,
      tier AS tier,
      status AS status,
      source_type AS sourceType,
      importance_score AS importanceScore,
      core_identity_score AS coreIdentityScore,
      mention_count AS mentionCount,
      reuse_count AS reuseCount,
      confidence AS confidence,
      stability_score AS stabilityScore,
      contradiction_risk AS contradictionRisk,
      first_seen_at_ts AS firstSeenAtTs,
      last_seen_at_ts AS lastSeenAtTs,
      last_used_at_ts AS lastUsedAtTs,
      origin_event_id AS originEventId
    FROM memory_records
    WHERE status = 'active'
    ORDER BY importance_score DESC, memory_id ASC
  `);

  const appendUsageStatement = db.prepare<void, MemoryUsageRow>(`
    INSERT INTO memory_usage (
      usage_id,
      memory_id,
      session_id,
      task_id,
      used_in_turn,
      retrieval_reason,
      outcome,
      created_at_ts
    ) VALUES (
      @usageId,
      @memoryId,
      @sessionId,
      @taskId,
      @usedInTurn,
      @retrievalReason,
      @outcome,
      @createdAtTs
    )
  `);
  const listUsageForMemoryStatement = db.prepare<MemoryUsageRow, { memoryId: string }>(`
    SELECT
      usage_id AS usageId,
      memory_id AS memoryId,
      session_id AS sessionId,
      task_id AS taskId,
      used_in_turn AS usedInTurn,
      retrieval_reason AS retrievalReason,
      outcome AS outcome,
      created_at_ts AS createdAtTs
    FROM memory_usage
    WHERE memory_id = @memoryId
    ORDER BY created_at_ts ASC, usage_id ASC
  `);

  const appendLinkStatement = db.prepare<void, MemoryLinkRow>(`
    INSERT INTO memory_links (
      link_id,
      from_memory_id,
      to_memory_id,
      link_type,
      strength,
      created_at_ts
    ) VALUES (
      @linkId,
      @fromMemoryId,
      @toMemoryId,
      @linkType,
      @strength,
      @createdAtTs
    )
  `);
  const listLinksForMemoryStatement = db.prepare<MemoryLinkRow, { memoryId: string }>(`
    SELECT
      link_id AS linkId,
      from_memory_id AS fromMemoryId,
      to_memory_id AS toMemoryId,
      link_type AS linkType,
      strength AS strength,
      created_at_ts AS createdAtTs
    FROM memory_links
    WHERE from_memory_id = @memoryId OR to_memory_id = @memoryId
    ORDER BY created_at_ts ASC, link_id ASC
  `);

  const appendAuditStatement = db.prepare<void, StoredMemoryAuditInsert>(`
    INSERT INTO memory_audit (
      audit_id,
      session_id,
      turn_id,
      audit_type,
      memory_id,
      detail_json,
      created_at_ts
    ) VALUES (
      @auditId,
      @sessionId,
      @turnId,
      @auditType,
      @memoryId,
      @detailJson,
      @createdAtTs
    )
  `);
  const listAuditForTurnStatement = db.prepare<StoredMemoryAuditRow, { turnId: string }>(`
    SELECT
      audit_id AS auditId,
      session_id AS sessionId,
      turn_id AS turnId,
      audit_type AS auditType,
      memory_id AS memoryId,
      detail_json AS detailJson,
      created_at_ts AS createdAtTs
    FROM memory_audit
    WHERE turn_id = @turnId
    ORDER BY created_at_ts ASC, audit_id ASC
  `);
  const appendEvolutionActionStatement = db.prepare<void, MemoryEvolutionActionRow>(`
    INSERT INTO memory_evolution_actions (
      action_id,
      action_type,
      memory_id,
      session_id,
      detail_json,
      created_at_ts
    ) VALUES (
      @actionId,
      @actionType,
      @memoryId,
      @sessionId,
      @detailJson,
      @createdAtTs
    )
  `);
  const listRecentActionsStatement = db.prepare<MemoryEvolutionActionRow, { limit: number }>(`
    SELECT
      action_id AS actionId,
      action_type AS actionType,
      memory_id AS memoryId,
      session_id AS sessionId,
      detail_json AS detailJson,
      created_at_ts AS createdAtTs
    FROM memory_evolution_actions
    ORDER BY created_at_ts DESC, action_id DESC
    LIMIT @limit
  `);
  const listAllActionsStatement = db.prepare<MemoryEvolutionActionRow>(`
    SELECT
      action_id AS actionId,
      action_type AS actionType,
      memory_id AS memoryId,
      session_id AS sessionId,
      detail_json AS detailJson,
      created_at_ts AS createdAtTs
    FROM memory_evolution_actions
    ORDER BY created_at_ts DESC, action_id DESC
  `);
  const listDreamBacklogActionsStatement = db.prepare<MemoryEvolutionActionRow>(`
    SELECT
      action_id AS actionId,
      action_type AS actionType,
      memory_id AS memoryId,
      session_id AS sessionId,
      detail_json AS detailJson,
      created_at_ts AS createdAtTs
    FROM memory_evolution_actions
    WHERE action_type IN ('candidate_created', 'dream_completed', 'dream_failed')
    ORDER BY created_at_ts DESC, action_id DESC
  `);
  const appendDreamRunStatement = db.prepare<void, MemoryDreamRunRow>(`
    INSERT INTO memory_dream_runs (
      dream_run_id,
      status,
      batch_size,
      started_at_ts,
      completed_at_ts
    ) VALUES (
      @dreamRunId,
      @status,
      @batchSize,
      @startedAtTs,
      @completedAtTs
    )
    ON CONFLICT(dream_run_id) DO UPDATE SET
      status = excluded.status,
      batch_size = excluded.batch_size,
      started_at_ts = excluded.started_at_ts,
      completed_at_ts = excluded.completed_at_ts
  `);
  const listRecentDreamRunsStatement = db.prepare<MemoryDreamRunRow>(`
    SELECT
      dream_run_id AS dreamRunId,
      status AS status,
      batch_size AS batchSize,
      started_at_ts AS startedAtTs,
      completed_at_ts AS completedAtTs
    FROM memory_dream_runs
    ORDER BY started_at_ts DESC, dream_run_id DESC
  `);
  const runTransaction = db.transaction(<T>(callback: () => T): T => callback());

  return {
    transaction<T>(callback: () => T): T {
      return runTransaction(callback);
    },
    events: {
      append(row: MemoryEventRow): void {
        appendEventStatement.run(row);
      },
      listByDate(eventDate: string): MemoryEventRow[] {
        return listEventsByDateStatement.all({ eventDate });
      }
    },
    records: {
      upsert(row: MemoryRecordRow): void {
        upsertRecordStatement.run(row);
      },
      listActive(): MemoryRecordRow[] {
        return listActiveRecordsStatement.all();
      }
    },
    usage: {
      append(row: MemoryUsageRow): void {
        appendUsageStatement.run(row);
      },
      listForMemory(memoryId: string): MemoryUsageRow[] {
        return listUsageForMemoryStatement.all({ memoryId });
      }
    },
    links: {
      append(row: MemoryLinkRow): void {
        appendLinkStatement.run(row);
      },
      listForMemory(memoryId: string): MemoryLinkRow[] {
        return listLinksForMemoryStatement.all({ memoryId });
      }
    },
    audit: {
      append(row: MemoryAuditRow): void {
        appendAuditStatement.run({
          ...row,
          detailJson: JSON.stringify(row.detail)
        });
      },
      listForTurn(turnId: string): MemoryAuditRow[] {
        return listAuditForTurnStatement.all({ turnId }).map((row) => ({
          auditId: row.auditId,
          sessionId: row.sessionId,
          turnId: row.turnId,
          auditType: row.auditType,
          memoryId: row.memoryId,
          detail: JSON.parse(row.detailJson) as MemoryAuditDetail,
          createdAtTs: row.createdAtTs,
        }));
      }
    },
    evolution: {
      appendAction(row: MemoryEvolutionActionRow): void {
        appendEvolutionActionStatement.run(row);
      },
      listAllActions(): MemoryEvolutionActionRow[] {
        return listAllActionsStatement.all();
      },
      listDreamBacklogActions(): MemoryEvolutionActionRow[] {
        return listDreamBacklogActionsStatement.all();
      },
      listRecentActions(limit = DEFAULT_RECENT_EVOLUTION_ACTION_LIMIT): MemoryEvolutionActionRow[] {
        const normalizedLimit = Number.isFinite(limit) && limit > 0
          ? Math.floor(limit)
          : DEFAULT_RECENT_EVOLUTION_ACTION_LIMIT;

        return listRecentActionsStatement.all({ limit: normalizedLimit });
      },
      appendDreamRun(row: MemoryDreamRunRow): void {
        appendDreamRunStatement.run(row);
      },
      listRecentDreamRuns(): MemoryDreamRunRow[] {
        return listRecentDreamRunsStatement.all();
      }
    }
  };
}
