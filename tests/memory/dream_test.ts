import { assert, assertEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import type { DatabaseSync } from "node:sqlite";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import { initSchema } from "../../src/memory/schema.ts";
import { createMemoryStore } from "../../src/memory/store.ts";
import {
  computeTokenOverlap,
  detectPreferenceDirection,
  normalizeForComparison,
  runDreamBatch,
  selectCanonical,
} from "../../src/memory/dream.ts";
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

describe("normalizeForComparison", () => {
  it("lowercases, strips punctuation, collapses whitespace", () => {
    assertEquals(normalizeForComparison("Hello, World!"), "hello world");
  });

  it("normalizes synonym variants", () => {
    const a = normalizeForComparison("User prefers coffee");
    const b = normalizeForComparison("User likes coffee");
    assertEquals(a, b); // both normalize "prefers"/"likes" to "prefer"
  });
});

describe("computeTokenOverlap", () => {
  it("returns 1.0 for identical content", () => {
    const result = computeTokenOverlap(
      "user prefer coffee",
      "user prefer coffee",
    );
    assertEquals(result.overlapScore, 1.0);
  });

  it("returns 0.0 for completely different content", () => {
    const result = computeTokenOverlap("aaa bbb ccc", "xxx yyy zzz");
    assertEquals(result.overlapScore, 0);
    assertEquals(result.sharedCount, 0);
  });

  it("computes partial overlap", () => {
    const result = computeTokenOverlap(
      "user prefer dark mode",
      "user prefer light mode",
    );
    assert(result.overlapScore > 0);
    assert(result.overlapScore < 1);
    assert(result.sharedCount >= 1);
  });
});

describe("detectPreferenceDirection", () => {
  it("detects positive preference", () => {
    assertEquals(detectPreferenceDirection("User prefers coffee"), "positive");
  });

  it("detects negative preference", () => {
    assertEquals(detectPreferenceDirection("User avoids coffee"), "negative");
  });

  it("returns unknown for neutral content", () => {
    assertEquals(
      detectPreferenceDirection("User lives in NYC"),
      "unknown",
    );
  });
});

describe("selectCanonical", () => {
  it("prefers higher tier", () => {
    const a = makeRecord({ tier: "short" });
    const b = makeRecord({ tier: "middle" });
    assertEquals(selectCanonical(a, b), b);
  });

  it("prefers higher importance at same tier", () => {
    const a = makeRecord({ tier: "short", importanceScore: 0.5 });
    const b = makeRecord({ tier: "short", importanceScore: 0.8 });
    assertEquals(selectCanonical(a, b), b);
  });
});

describe("runDreamBatch", () => {
  let db: DatabaseSync;

  beforeEach(() => {
    db = openDatabase(":memory:");
    initSchema(db);
  });

  afterEach(() => {
    closeDatabase(db);
  });

  it("merges exact duplicates", () => {
    const store = createMemoryStore(db);
    store.upsertRecord(
      makeRecord({ memoryId: "a", content: "User prefers dark mode" }),
    );
    store.upsertRecord(
      makeRecord({ memoryId: "b", content: "User prefers dark mode" }),
    );

    const result = runDreamBatch(store, ["a", "b"]);
    assert(result.mergedCount >= 1);

    const a = store.getRecord("a");
    const b = store.getRecord("b");
    // One should be active, the other merged
    const statuses = [a!.status, b!.status].sort();
    assert(statuses.includes("merged"));
    assert(statuses.includes("active"));
  });

  it("does not merge records with direction conflict", () => {
    const store = createMemoryStore(db);
    store.upsertRecord(
      makeRecord({ memoryId: "a", content: "User prefers coffee" }),
    );
    store.upsertRecord(
      makeRecord({ memoryId: "b", content: "User avoids coffee" }),
    );

    const result = runDreamBatch(store, ["a", "b"]);
    assertEquals(result.mergedCount, 0);

    assertEquals(store.getRecord("a")!.status, "active");
    assertEquals(store.getRecord("b")!.status, "active");
  });
});
