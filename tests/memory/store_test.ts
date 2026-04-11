import { assertEquals, assertNotEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import type { DatabaseSync } from "node:sqlite";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import { initSchema } from "../../src/memory/schema.ts";
import { createMemoryStore, type MemoryStore } from "../../src/memory/store.ts";
import type { MemoryRecord } from "../../src/memory/types.ts";

function makeRecord(overrides: Partial<MemoryRecord> = {}): MemoryRecord {
  return {
    memoryId: crypto.randomUUID(),
    kind: "user",
    content: "test content",
    summary: null,
    tier: "short",
    status: "active",
    sourceType: "chat",
    importanceScore: 0.5,
    coreIdentityScore: 0.3,
    mentionCount: 0,
    reuseCount: 0,
    confidence: 0.7,
    stabilityScore: 0.5,
    contradictionRisk: 0.1,
    firstSeenAtTs: Date.now(),
    lastSeenAtTs: Date.now(),
    lastUsedAtTs: null,
    originEventId: null,
    ...overrides,
  };
}

describe("MemoryStore", () => {
  let db: DatabaseSync;
  let store: MemoryStore;

  beforeEach(() => {
    db = openDatabase(":memory:");
    initSchema(db);
    store = createMemoryStore(db);
  });

  afterEach(() => {
    closeDatabase(db);
  });

  it("inserts and retrieves a memory record", () => {
    const record = makeRecord({ content: "user prefers dark mode" });
    store.upsertRecord(record);
    const retrieved = store.getRecord(record.memoryId);
    assertNotEquals(retrieved, null);
    assertEquals(retrieved!.content, "user prefers dark mode");
    assertEquals(retrieved!.tier, "short");
  });

  it("updates an existing record on upsert", () => {
    const record = makeRecord();
    store.upsertRecord(record);
    store.upsertRecord({ ...record, tier: "middle", mentionCount: 3 });
    const retrieved = store.getRecord(record.memoryId);
    assertEquals(retrieved!.tier, "middle");
    assertEquals(retrieved!.mentionCount, 3);
  });

  it("lists active records by tier", () => {
    store.upsertRecord(makeRecord({ tier: "short", status: "active" }));
    store.upsertRecord(makeRecord({ tier: "middle", status: "active" }));
    store.upsertRecord(makeRecord({ tier: "short", status: "pruned" }));

    const shorts = store.listRecords({ tier: "short", status: "active" });
    assertEquals(shorts.length, 1);
  });

  it("updates record status", () => {
    const record = makeRecord();
    store.upsertRecord(record);
    store.updateStatus(record.memoryId, "merged");
    const retrieved = store.getRecord(record.memoryId);
    assertEquals(retrieved!.status, "merged");
  });

  it("FTS indexes records automatically", () => {
    store.upsertRecord(
      makeRecord({ content: "user loves TypeScript programming" }),
    );
    store.upsertRecord(makeRecord({ content: "user prefers dark mode" }));
    const results = store.ftsSearch("typescript");
    assertEquals(results.length, 1);
    assertEquals(results[0]!.content, "user loves TypeScript programming");
  });

  it("records evolution actions", () => {
    store.recordEvolutionAction({
      actionId: crypto.randomUUID(),
      actionType: "candidate_created",
      memoryId: "mem-1",
      sessionId: "sess-1",
      detailJson: "{}",
      createdAtTs: Date.now(),
    });

    const actions = store.getRecentEvolutionActions(10);
    assertEquals(actions.length, 1);
    assertEquals(actions[0]!.actionType, "candidate_created");
  });

  it("createDreamRun inserts a row with status=started", () => {
    store.createDreamRun("run-1", 1000);
    // Query the row directly to verify insertion
    const row = db.prepare(
      "SELECT * FROM memory_dream_runs WHERE dream_run_id = ?",
    ).get("run-1") as Record<string, unknown> | undefined;
    assertEquals(row?.status, "started");
    assertEquals(row?.batch_size, 0);
    assertEquals(row?.started_at_ts, 1000);
    assertEquals(row?.completed_at_ts, null);
  });

  it("completeDreamRun updates the row to completed with batch_size", () => {
    store.createDreamRun("run-2", 2000);
    store.completeDreamRun({
      runId: "run-2",
      status: "completed",
      completedAtTs: 3000,
      batchSize: 42,
    });
    const row = db.prepare(
      "SELECT * FROM memory_dream_runs WHERE dream_run_id = ?",
    ).get("run-2") as Record<string, unknown> | undefined;
    assertEquals(row?.status, "completed");
    assertEquals(row?.batch_size, 42);
    assertEquals(row?.completed_at_ts, 3000);
  });

  it("completeDreamRun supports status=failed", () => {
    store.createDreamRun("run-3", 4000);
    store.completeDreamRun({
      runId: "run-3",
      status: "failed",
      completedAtTs: 5000,
      batchSize: 0,
    });
    const row = db.prepare(
      "SELECT * FROM memory_dream_runs WHERE dream_run_id = ?",
    ).get("run-3") as Record<string, unknown> | undefined;
    assertEquals(row?.status, "failed");
    assertEquals(row?.batch_size, 0);
    assertEquals(row?.completed_at_ts, 5000);
  });

  it("getLastCompletedDreamRunTs returns null when no completed run exists", () => {
    assertEquals(store.getLastCompletedDreamRunTs(), null);
  });

  it("getLastCompletedDreamRunTs returns the max completed_at_ts of completed runs only", () => {
    store.createDreamRun("run-a", 1000);
    store.completeDreamRun({
      runId: "run-a",
      status: "completed",
      completedAtTs: 1500,
      batchSize: 1,
    });
    store.createDreamRun("run-b", 2000);
    store.completeDreamRun({
      runId: "run-b",
      status: "failed",
      completedAtTs: 2500,
      batchSize: 0,
    });
    store.createDreamRun("run-c", 3000);
    store.completeDreamRun({
      runId: "run-c",
      status: "completed",
      completedAtTs: 3500,
      batchSize: 2,
    });
    // failed runs must NOT count
    assertEquals(store.getLastCompletedDreamRunTs(), 3500);
  });

  it("getEvolutionActionsByTypeSince filters by action_type and created_at_ts", () => {
    store.recordEvolutionAction({
      actionId: "a1",
      actionType: "candidate_created",
      memoryId: "m1",
      sessionId: "s1",
      detailJson: "{}",
      createdAtTs: 100,
    });
    store.recordEvolutionAction({
      actionId: "a2",
      actionType: "candidate_created",
      memoryId: "m2",
      sessionId: "s1",
      detailJson: "{}",
      createdAtTs: 200,
    });
    store.recordEvolutionAction({
      actionId: "a3",
      actionType: "memory_promoted",
      memoryId: "m3",
      sessionId: "s1",
      detailJson: "{}",
      createdAtTs: 300,
    });
    const results = store.getEvolutionActionsByTypeSince(
      "candidate_created",
      150,
    );
    assertEquals(results.length, 1);
    assertEquals(results[0]!.actionId, "a2");
    assertEquals(results[0]!.memoryId, "m2");
  });

  it("getEvolutionActionsByTypeSince with sinceTs=0 returns all actions of that type", () => {
    store.recordEvolutionAction({
      actionId: "a1",
      actionType: "candidate_created",
      memoryId: "m1",
      sessionId: null,
      detailJson: "{}",
      createdAtTs: 100,
    });
    store.recordEvolutionAction({
      actionId: "a2",
      actionType: "candidate_created",
      memoryId: "m2",
      sessionId: null,
      detailJson: "{}",
      createdAtTs: 200,
    });
    const results = store.getEvolutionActionsByTypeSince(
      "candidate_created",
      0,
    );
    assertEquals(results.length, 2);
  });
});
