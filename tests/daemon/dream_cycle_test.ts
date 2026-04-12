import { assertEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import type { DatabaseSync } from "node:sqlite";
import { join } from "node:path";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import { initSchema } from "../../src/memory/schema.ts";
import { createMemoryStore, type MemoryStore } from "../../src/memory/store.ts";
import type { MemoryRecord } from "../../src/memory/types.ts";
import type { RuntimePaths } from "../../src/memory/paths.ts";
import { runDreamCycle } from "../../src/daemon/dream_cycle.ts";

function tempPaths(): { paths: RuntimePaths; cleanup: () => void } {
  const root = Deno.makeTempDirSync({ prefix: "miumiu-cycle-test-" });
  const knowledgeDir = join(root, "data/memory/knowledge");
  Deno.mkdirSync(knowledgeDir, { recursive: true });
  const paths = {
    root,
    config: join(root, "config.json"),
    stateDir: join(root, "state"),
    memoryDb: join(root, "state/memory.db"),
    dataDir: join(root, "data"),
    memoryDir: join(root, "data/memory"),
    knowledgeDir,
    agentsDir: join(root, "data/memory/agents"),
    conversationsDir: join(root, "data/memory/conversations"),
    profileMd: join(root, "data/memory/profile.md"),
    indexMd: join(root, "data/memory/index.md"),
    runDir: join(root, "run"),
    pidFile: join(root, "run/miumiu.pid"),
    daemonLog: join(root, "run/daemon.log"),
    skillsDir: join(root, "skills"),
    hooksDir: join(root, "hooks"),
  } satisfies RuntimePaths;
  return {
    paths,
    cleanup: () => {
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    },
  };
}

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

function fileExists(path: string): boolean {
  try {
    Deno.statSync(path);
    return true;
  } catch {
    return false;
  }
}

const STALENESS_MS = 24 * 60 * 60_000;

describe("runDreamCycle", () => {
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

  it("completes a no-op cycle when there are no candidates", () => {
    const { paths, cleanup } = tempPaths();
    try {
      const result = runDreamCycle(store, paths, 1000, {
        stalenessThresholdMs: STALENESS_MS,
      });
      assertEquals(result.selected, 0);
      assertEquals(result.merged, 0);
      assertEquals(result.promoted, 0);
      assertEquals(result.demoted, 0);
      assertEquals(result.pruned, 0);
      assertEquals(result.conflicted, 0);

      // DreamRun row should be completed with batch_size=0
      const row = db.prepare(
        "SELECT * FROM memory_dream_runs WHERE dream_run_id = ?",
      ).get(result.runId) as Record<string, unknown> | undefined;
      assertEquals(row?.status, "completed");
      assertEquals(row?.batch_size, 0);
    } finally {
      cleanup();
    }
  });

  it("merges exact duplicates and writes a DreamRun row", () => {
    const { paths, cleanup } = tempPaths();
    try {
      const a = makeRecord({
        memoryId: "dup-a",
        content: "user prefers dark mode",
      });
      const b = makeRecord({
        memoryId: "dup-b",
        content: "user prefers dark mode",
      });
      store.upsertRecord(a);
      store.upsertRecord(b);
      store.recordEvolutionAction({
        actionId: "act-a",
        actionType: "candidate_created",
        memoryId: "dup-a",
        sessionId: null,
        detailJson: "{}",
        createdAtTs: 500,
      });
      store.recordEvolutionAction({
        actionId: "act-b",
        actionType: "candidate_created",
        memoryId: "dup-b",
        sessionId: null,
        detailJson: "{}",
        createdAtTs: 500,
      });

      const result = runDreamCycle(store, paths, 1000, {
        stalenessThresholdMs: STALENESS_MS,
      });

      assertEquals(result.selected >= 2, true);
      assertEquals(result.merged >= 1, true);

      const aAfter = store.getRecord("dup-a")!;
      const bAfter = store.getRecord("dup-b")!;
      const statuses = [aAfter.status, bAfter.status].sort();
      assertEquals(statuses.includes("merged"), true);
      assertEquals(statuses.includes("active"), true);
    } finally {
      cleanup();
    }
  });

  it("promotes an identity-critical short-tier record to long and writes its knowledge file", () => {
    const { paths, cleanup } = tempPaths();
    try {
      const record = makeRecord({
        memoryId: "identity-1",
        content: "The user's name is Alice Rivera.",
        summary: "User name: Alice Rivera",
        tier: "short",
        importanceScore: 0.95,
        coreIdentityScore: 0.95,
        mentionCount: 5,
        reuseCount: 3,
      });
      store.upsertRecord(record);
      store.recordEvolutionAction({
        actionId: "act-identity",
        actionType: "candidate_created",
        memoryId: "identity-1",
        sessionId: null,
        detailJson: "{}",
        createdAtTs: 500,
      });

      const result = runDreamCycle(store, paths, 1000, {
        stalenessThresholdMs: STALENESS_MS,
      });

      assertEquals(result.promoted >= 1, true);
      const after = store.getRecord("identity-1")!;
      assertEquals(after.tier, "long");

      const filePath = join(paths.knowledgeDir, "identity-1.md");
      const exists = (() => {
        try {
          Deno.statSync(filePath);
          return true;
        } catch {
          return false;
        }
      })();
      assertEquals(exists, true);
    } finally {
      cleanup();
    }
  });

  it("prunes a stale short-tier record with no mentions or reuses", () => {
    const { paths, cleanup } = tempPaths();
    try {
      const nowTs = 100_000_000_000;
      const stale = makeRecord({
        memoryId: "stale-1",
        content: "unused fragment",
        tier: "short",
        mentionCount: 0,
        reuseCount: 0,
        lastSeenAtTs: nowTs - STALENESS_MS - 1000,
        firstSeenAtTs: nowTs - STALENESS_MS - 2000,
      });
      store.upsertRecord(stale);

      const result = runDreamCycle(store, paths, nowTs, {
        stalenessThresholdMs: STALENESS_MS,
      });

      assertEquals(result.pruned >= 1, true);
      const after = store.getRecord("stale-1")!;
      assertEquals(after.status, "pruned");
    } finally {
      cleanup();
    }
  });

  it("records evolution actions for each applied decision", () => {
    const { paths, cleanup } = tempPaths();
    try {
      const record = makeRecord({
        memoryId: "identity-2",
        content: "User is a senior staff engineer.",
        tier: "short",
        importanceScore: 0.92,
        coreIdentityScore: 0.9,
        mentionCount: 4,
        reuseCount: 2,
      });
      store.upsertRecord(record);
      store.recordEvolutionAction({
        actionId: "seed-act",
        actionType: "candidate_created",
        memoryId: "identity-2",
        sessionId: null,
        detailJson: "{}",
        createdAtTs: 500,
      });

      runDreamCycle(store, paths, 1000, {
        stalenessThresholdMs: STALENESS_MS,
      });

      const all = store.getRecentEvolutionActions(100);
      const promoted = all.filter((a) =>
        a.memoryId === "identity-2" && a.actionType === "memory_promoted"
      );
      assertEquals(promoted.length >= 1, true);
    } finally {
      cleanup();
    }
  });

  it("removes the knowledge file when a long-tier record is demoted", () => {
    const { paths, cleanup } = tempPaths();
    try {
      // Seed a long-tier record with low signals so decideDreamAction downgrades it
      const record = makeRecord({
        memoryId: "demote-1",
        content: "once-important but now quiet",
        tier: "long",
        importanceScore: 0.3,
        coreIdentityScore: 0.2,
        mentionCount: 0,
        reuseCount: 0,
      });
      store.upsertRecord(record);
      store.recordEvolutionAction({
        actionId: "seed-demote",
        actionType: "candidate_created",
        memoryId: "demote-1",
        sessionId: null,
        detailJson: "{}",
        createdAtTs: 500,
      });

      // Pre-create the knowledge file (simulating a prior promote cycle)
      const knowledgeFile = join(paths.knowledgeDir, "demote-1.md");
      Deno.writeTextFileSync(knowledgeFile, "# old knowledge\n");

      // Verify the file exists before the cycle
      assertEquals(fileExists(knowledgeFile), true);

      runDreamCycle(store, paths, 1000, {
        stalenessThresholdMs: STALENESS_MS,
      });

      // The record should be demoted and the knowledge file should be gone
      const after = store.getRecord("demote-1")!;
      assertEquals(after.tier !== "long", true);
      assertEquals(fileExists(knowledgeFile), false);
    } finally {
      cleanup();
    }
  });

  it("is idempotent across consecutive cycles on the same store", () => {
    const { paths, cleanup } = tempPaths();
    try {
      const record = makeRecord({
        memoryId: "quiet-1",
        content: "quiet record",
        tier: "short",
        importanceScore: 0.3,
        mentionCount: 1,
      });
      store.upsertRecord(record);
      store.recordEvolutionAction({
        actionId: "act-1",
        actionType: "candidate_created",
        memoryId: "quiet-1",
        sessionId: null,
        detailJson: "{}",
        createdAtTs: 500,
      });

      const first = runDreamCycle(store, paths, 1000, {
        stalenessThresholdMs: STALENESS_MS,
      });
      const second = runDreamCycle(store, paths, 1100, {
        stalenessThresholdMs: STALENESS_MS,
      });

      assertEquals(second.selected, 0);
      assertEquals(first.selected >= 1, true);
    } finally {
      cleanup();
    }
  });
});
