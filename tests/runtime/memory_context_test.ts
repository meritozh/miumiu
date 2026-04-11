import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { buildMemoryPrefix } from "../../src/runtime/memory_context.ts";
import type { MemoryStore } from "../../src/memory/store.ts";
import type { MemoryRecord } from "../../src/memory/types.ts";

function makeRecord(
  id: string,
  content: string,
  summary: string | null = null,
): MemoryRecord {
  return {
    memoryId: id,
    kind: "user",
    content,
    summary,
    tier: "short",
    status: "active",
    sourceType: "chat",
    importanceScore: 0.7,
    coreIdentityScore: 0.3,
    mentionCount: 1,
    reuseCount: 0,
    confidence: 0.6,
    stabilityScore: 0.5,
    contradictionRisk: 0.1,
    firstSeenAtTs: Date.now(),
    lastSeenAtTs: Date.now(),
    lastUsedAtTs: null,
    originEventId: null,
  };
}

function fakeStore(records: MemoryRecord[]): MemoryStore {
  return {
    upsertRecord: () => {},
    getRecord: () => null,
    listRecords: () => records,
    listAllActive: () => records,
    updateStatus: () => {},
    ftsSearch: (_q, _limit) => records,
    recordEvolutionAction: () => {},
    getRecentEvolutionActions: () => [],
    createDreamRun: () => {},
    completeDreamRun: () => {},
    getLastCompletedDreamRunTs: () => null,
    getEvolutionActionsByTypeSince: () => [],
  };
}

function throwingStore(): MemoryStore {
  return {
    upsertRecord: () => {},
    getRecord: () => null,
    listRecords: () => [],
    listAllActive: () => {
      throw new Error("boom");
    },
    updateStatus: () => {},
    ftsSearch: () => {
      throw new Error("boom");
    },
    recordEvolutionAction: () => {},
    getRecentEvolutionActions: () => [],
    createDreamRun: () => {},
    completeDreamRun: () => {},
    getLastCompletedDreamRunTs: () => null,
    getEvolutionActionsByTypeSince: () => [],
  };
}

describe("buildMemoryPrefix", () => {
  it("returns empty string when store has no matching records", () => {
    const store = fakeStore([]);
    const prefix = buildMemoryPrefix(store, "any query");
    assertEquals(prefix, "");
  });

  it("formats top-N records as a bulleted block, capped at 5", () => {
    const records = Array.from(
      { length: 7 },
      (_, i) => makeRecord(`m${i}`, `Fact number ${i} about the user`),
    );
    const store = fakeStore(records);
    const prefix = buildMemoryPrefix(store, "user");
    // Header present
    assertEquals(
      prefix.startsWith("Relevant things you know about the user:"),
      true,
    );
    // At most 5 bullets
    const bulletCount = (prefix.match(/^- /gm) ?? []).length;
    assertEquals(bulletCount, 5);
  });

  it("returns empty string and never throws when the store throws", () => {
    const store = throwingStore();
    const prefix = buildMemoryPrefix(store, "any");
    assertEquals(prefix, "");
  });
});
