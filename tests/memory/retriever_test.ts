import { assert, assertEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import type { DatabaseSync } from "node:sqlite";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import { initSchema } from "../../src/memory/schema.ts";
import { createMemoryStore } from "../../src/memory/store.ts";
import {
  getBaseRetrievalScore,
  retrieveMemories,
  STOP_WORDS,
  tokenize,
} from "../../src/memory/retriever.ts";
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

describe("tokenize", () => {
  it("lowercases and splits into tokens", () => {
    const tokens = tokenize("Hello World Test");
    assert(tokens.has("hello"));
    assert(tokens.has("world"));
    assert(tokens.has("test"));
  });

  it("filters stop words", () => {
    const tokens = tokenize("the user is a developer");
    assert(!tokens.has("the"));
    assert(!tokens.has("is"));
    assert(!tokens.has("a"));
    assert(tokens.has("user"));
    assert(tokens.has("developer"));
  });

  it("filters single-char tokens", () => {
    const tokens = tokenize("I am a b c developer");
    assert(!tokens.has("i"));
    assert(!tokens.has("b"));
    assert(!tokens.has("c"));
  });
});

describe("getBaseRetrievalScore", () => {
  it("computes weighted score from record attributes", () => {
    const score = getBaseRetrievalScore({
      importanceScore: 0.8,
      confidence: 0.9,
      mentionCount: 5,
      contradictionRisk: 0.1,
    });
    // 0.8*0.45 + 0.9*0.25 + min(5,10)*0.04 - 0.1*0.35
    // = 0.36 + 0.225 + 0.2 - 0.035 = 0.75
    assert(Math.abs(score - 0.75) < 0.001);
  });

  it("caps mention count at 10", () => {
    const score = getBaseRetrievalScore({
      importanceScore: 0.5,
      confidence: 0.5,
      mentionCount: 100,
      contradictionRisk: 0,
    });
    // 0.5*0.45 + 0.5*0.25 + 10*0.04 - 0 = 0.225 + 0.125 + 0.4 = 0.75
    assert(Math.abs(score - 0.75) < 0.001);
  });
});

describe("retrieveMemories", () => {
  let db: DatabaseSync;

  beforeEach(() => {
    db = openDatabase(":memory:");
    initSchema(db);
  });

  afterEach(() => {
    closeDatabase(db);
  });

  it("retrieves relevant memories via FTS", () => {
    const store = createMemoryStore(db);
    store.upsertRecord(
      makeRecord({
        content: "user prefers dark mode in all editors",
        importanceScore: 0.8,
      }),
    );
    store.upsertRecord(
      makeRecord({
        content: "user lives in San Francisco",
        importanceScore: 0.6,
      }),
    );

    const results = retrieveMemories(store, "dark mode preference");
    assertEquals(results.length, 1);
    assert(results[0]!.content.includes("dark mode"));
  });

  it("falls back to structural ranking when no FTS match", () => {
    const store = createMemoryStore(db);
    store.upsertRecord(
      makeRecord({ importanceScore: 0.9, content: "high importance" }),
    );
    store.upsertRecord(
      makeRecord({ importanceScore: 0.3, content: "low importance" }),
    );

    const results = retrieveMemories(store, "zzzznonexistent");
    // Falls back to all active records ranked by importance
    assertEquals(results.length, 2);
    assert(results[0]!.importanceScore >= results[1]!.importanceScore);
  });
});
