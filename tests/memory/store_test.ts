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
});
