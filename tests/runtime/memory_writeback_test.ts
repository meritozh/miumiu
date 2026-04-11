import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { runWriteback } from "../../src/runtime/memory_writeback.ts";
import { openDatabase } from "../../src/memory/db.ts";
import { initSchema } from "../../src/memory/schema.ts";
import { createMemoryStore } from "../../src/memory/store.ts";

function tempDb() {
  const path = `/tmp/miumiu-writeback-test-${crypto.randomUUID()}.db`;
  const db = openDatabase(path);
  initSchema(db);
  return { db, path };
}

describe("runWriteback", () => {
  it("upserts a memory record and writes an evolution action for the user message", async () => {
    const { db, path } = tempDb();
    try {
      const store = createMemoryStore(db);

      // null router → fallback extractor + heuristic judge
      await runWriteback(store, null, "My name is Alice", "session-1");

      const records = store.listAllActive();
      assertEquals(records.length, 1);
      assertEquals(records[0]!.content, "My name is Alice");
      assertEquals(records[0]!.kind, "user");
      assertEquals(records[0]!.tier, "short");
      assertEquals(records[0]!.status, "active");

      const actions = store.getRecentEvolutionActions(10);
      assertEquals(actions.length, 1);
      assertEquals(actions[0]!.sessionId, "session-1");
      assertEquals(actions[0]!.memoryId, records[0]!.memoryId);
    } finally {
      db.close();
      try {
        Deno.removeSync(path);
      } catch { /* ignore */ }
    }
  });

  it("does not throw when given empty user text", async () => {
    const { db, path } = tempDb();
    try {
      const store = createMemoryStore(db);
      await runWriteback(store, null, "", "session-1");
      // Fallback extractor returns the empty text as a single candidate; we
      // accept that — the test only asserts no exception escapes.
      assertEquals(store.listAllActive().length, 1);
    } finally {
      db.close();
      try {
        Deno.removeSync(path);
      } catch { /* ignore */ }
    }
  });
});
