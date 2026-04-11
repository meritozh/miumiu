import { assertEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import type { DatabaseSync } from "node:sqlite";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import { initSchema } from "../../src/memory/schema.ts";
import { createMemoryStore, type MemoryStore } from "../../src/memory/store.ts";
import type { MemoryRecord } from "../../src/memory/types.ts";
import { selectCandidates } from "../../src/daemon/candidate_selector.ts";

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
    firstSeenAtTs: 1000,
    lastSeenAtTs: 1000,
    lastUsedAtTs: null,
    originEventId: null,
    ...overrides,
  };
}

const STALENESS_MS = 24 * 60 * 60_000; // 24 hours

describe("selectCandidates", () => {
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

  it("returns empty array when store is empty", () => {
    const result = selectCandidates(store, Date.now(), STALENESS_MS);
    assertEquals(result, []);
  });

  it("returns memoryId from a single candidate_created action", () => {
    store.recordEvolutionAction({
      actionId: "a1",
      actionType: "candidate_created",
      memoryId: "m1",
      sessionId: "s1",
      detailJson: "{}",
      createdAtTs: 100,
    });
    const result = selectCandidates(store, 200, STALENESS_MS);
    assertEquals(result.includes("m1"), true);
    assertEquals(result.length, 1);
  });

  it("dedupes duplicate candidate_created actions for the same memoryId", () => {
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
      memoryId: "m1",
      sessionId: null,
      detailJson: "{}",
      createdAtTs: 200,
    });
    const result = selectCandidates(store, 300, STALENESS_MS);
    assertEquals(result.length, 1);
    assertEquals(result[0], "m1");
  });

  it("filters out candidate_created actions with null memoryId", () => {
    store.recordEvolutionAction({
      actionId: "a1",
      actionType: "candidate_created",
      memoryId: null,
      sessionId: null,
      detailJson: "{}",
      createdAtTs: 100,
    });
    const result = selectCandidates(store, 200, STALENESS_MS);
    assertEquals(result, []);
  });

  it("uses cursor from last completed DreamRun", () => {
    // A completed DreamRun at T=500
    store.createDreamRun("run-1", 400);
    store.completeDreamRun({
      runId: "run-1",
      status: "completed",
      completedAtTs: 500,
      batchSize: 0,
    });
    // Candidate action BEFORE the cursor (should be ignored)
    store.recordEvolutionAction({
      actionId: "a-old",
      actionType: "candidate_created",
      memoryId: "m-old",
      sessionId: null,
      detailJson: "{}",
      createdAtTs: 450,
    });
    // Candidate action AFTER the cursor (should be included)
    store.recordEvolutionAction({
      actionId: "a-new",
      actionType: "candidate_created",
      memoryId: "m-new",
      sessionId: null,
      detailJson: "{}",
      createdAtTs: 600,
    });
    const result = selectCandidates(store, 700, STALENESS_MS);
    assertEquals(result.includes("m-new"), true);
    assertEquals(result.includes("m-old"), false);
  });

  it("ignores failed DreamRuns when computing the cursor", () => {
    // Failed run at T=500 should NOT update the cursor
    store.createDreamRun("run-fail", 400);
    store.completeDreamRun({
      runId: "run-fail",
      status: "failed",
      completedAtTs: 500,
      batchSize: 0,
    });
    // Candidate action at T=450 — should be INCLUDED because cursor is still 0
    store.recordEvolutionAction({
      actionId: "a1",
      actionType: "candidate_created",
      memoryId: "m1",
      sessionId: null,
      detailJson: "{}",
      createdAtTs: 450,
    });
    const result = selectCandidates(store, 700, STALENESS_MS);
    assertEquals(result.includes("m1"), true);
  });

  it("includes stale short-tier active records", () => {
    const nowTs = 100_000_000;
    const staleRecord = makeRecord({
      memoryId: "stale-1",
      tier: "short",
      status: "active",
      lastSeenAtTs: nowTs - STALENESS_MS - 1000, // older than threshold
    });
    store.upsertRecord(staleRecord);
    const result = selectCandidates(store, nowTs, STALENESS_MS);
    assertEquals(result.includes("stale-1"), true);
  });

  it("excludes recent short-tier active records", () => {
    const nowTs = 100_000_000;
    const recentRecord = makeRecord({
      memoryId: "recent-1",
      tier: "short",
      status: "active",
      lastSeenAtTs: nowTs - 1000, // 1 second old — not stale
    });
    store.upsertRecord(recentRecord);
    const result = selectCandidates(store, nowTs, STALENESS_MS);
    assertEquals(result.includes("recent-1"), false);
  });

  it("excludes stale records in non-short tiers", () => {
    const nowTs = 100_000_000;
    const middleRecord = makeRecord({
      memoryId: "middle-stale",
      tier: "middle",
      status: "active",
      lastSeenAtTs: nowTs - STALENESS_MS - 1000,
    });
    const longRecord = makeRecord({
      memoryId: "long-stale",
      tier: "long",
      status: "active",
      lastSeenAtTs: nowTs - STALENESS_MS - 1000,
    });
    store.upsertRecord(middleRecord);
    store.upsertRecord(longRecord);
    const result = selectCandidates(store, nowTs, STALENESS_MS);
    assertEquals(result.includes("middle-stale"), false);
    assertEquals(result.includes("long-stale"), false);
  });

  it("excludes stale short-tier records with non-active status", () => {
    const nowTs = 100_000_000;
    const mergedRecord = makeRecord({
      memoryId: "merged-1",
      tier: "short",
      status: "merged",
      lastSeenAtTs: nowTs - STALENESS_MS - 1000,
    });
    store.upsertRecord(mergedRecord);
    const result = selectCandidates(store, nowTs, STALENESS_MS);
    assertEquals(result.includes("merged-1"), false);
  });

  it("dedupes union of recent candidates and stale records", () => {
    const nowTs = 100_000_000;
    const overlapRecord = makeRecord({
      memoryId: "overlap-1",
      tier: "short",
      status: "active",
      lastSeenAtTs: nowTs - STALENESS_MS - 1000, // stale
    });
    store.upsertRecord(overlapRecord);
    // ALSO has a candidate_created action
    store.recordEvolutionAction({
      actionId: "a1",
      actionType: "candidate_created",
      memoryId: "overlap-1",
      sessionId: null,
      detailJson: "{}",
      createdAtTs: nowTs - 100,
    });
    const result = selectCandidates(store, nowTs, STALENESS_MS);
    assertEquals(result.filter((id: string) => id === "overlap-1").length, 1);
  });
});
