import { assertEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import type { DatabaseSync } from "node:sqlite";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import { initSchema, SCHEMA_VERSION } from "../../src/memory/schema.ts";

describe("initSchema", () => {
  let db: DatabaseSync;

  beforeEach(() => {
    db = openDatabase(":memory:");
  });

  afterEach(() => {
    closeDatabase(db);
  });

  it("creates all expected tables", () => {
    initSchema(db);
    const tables = db
      .prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
      )
      .all() as Array<{ name: string }>;
    const names = tables.map((t) => t.name);
    assertEquals(names.includes("memory_records"), true);
    assertEquals(names.includes("memory_events"), true);
    assertEquals(names.includes("memory_links"), true);
    assertEquals(names.includes("memory_usage"), true);
    assertEquals(names.includes("memory_audit"), true);
    assertEquals(names.includes("memory_evolution_actions"), true);
    assertEquals(names.includes("memory_dream_runs"), true);
  });

  it("creates the FTS5 virtual table", () => {
    initSchema(db);
    const tables = db
      .prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name = 'memory_records_fts'",
      )
      .all() as Array<{ name: string }>;
    assertEquals(tables.length, 1);
  });

  it("stores schema version", () => {
    initSchema(db);
    const row = db.prepare("PRAGMA user_version").get() as {
      user_version: number;
    };
    assertEquals(row.user_version, SCHEMA_VERSION);
  });

  it("is idempotent", () => {
    initSchema(db);
    initSchema(db); // second call should not throw
  });
});
