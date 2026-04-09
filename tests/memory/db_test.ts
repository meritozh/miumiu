import { assertEquals, assertNotEquals } from "jsr:@std/assert";
import { afterEach, describe, it } from "jsr:@std/testing/bdd";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import { join } from "node:path";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";

describe("openDatabase", () => {
  let db: ReturnType<typeof openDatabase> | null = null;

  afterEach(() => {
    if (db) {
      closeDatabase(db);
      db = null;
    }
  });

  it("opens an in-memory database", () => {
    db = openDatabase(":memory:");
    assertNotEquals(db, null);
  });

  it("enables WAL mode", () => {
    // WAL mode requires a file-based database; in-memory DBs always use
    // the "memory" journal mode and silently ignore the WAL pragma.
    const dir = mkdtempSync(join(tmpdir(), "miumiu-db-test-"));
    try {
      const fileDb = openDatabase(join(dir, "test.db"));
      try {
        const result = fileDb.prepare("PRAGMA journal_mode").get() as {
          journal_mode: string;
        };
        assertEquals(result.journal_mode, "wal");
      } finally {
        closeDatabase(fileDb);
      }
    } finally {
      rmSync(dir, { recursive: true });
    }
  });

  it("has FTS5 compiled in", () => {
    db = openDatabase(":memory:");
    // This will throw if FTS5 is not available
    db.exec("CREATE VIRTUAL TABLE _fts5_check USING fts5(content)");
    db.exec("DROP TABLE _fts5_check");
  });
});
