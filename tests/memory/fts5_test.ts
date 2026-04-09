import { assertEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import { closeDatabase, openDatabase } from "../../src/memory/db.ts";
import type { DatabaseSync } from "node:sqlite";

describe("FTS5 integration", () => {
  let db: DatabaseSync;

  beforeEach(() => {
    db = openDatabase(":memory:");
    db.exec(`
      CREATE TABLE documents (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        title TEXT NOT NULL,
        body TEXT NOT NULL
      ) STRICT
    `);
    db.exec(`
      CREATE VIRTUAL TABLE documents_fts USING fts5(
        title,
        body,
        content=documents,
        content_rowid=id
      );
    `);
    db.exec(`
      CREATE TRIGGER documents_ai AFTER INSERT ON documents BEGIN
        INSERT INTO documents_fts(rowid, title, body)
        VALUES (new.id, new.title, new.body);
      END
    `);
    db.exec(`
      CREATE TRIGGER documents_ad AFTER DELETE ON documents BEGIN
        INSERT INTO documents_fts(documents_fts, rowid, title, body)
        VALUES ('delete', old.id, old.title, old.body);
      END
    `);
    db.exec(`
      CREATE TRIGGER documents_au AFTER UPDATE ON documents BEGIN
        INSERT INTO documents_fts(documents_fts, rowid, title, body)
        VALUES ('delete', old.id, old.title, old.body);
        INSERT INTO documents_fts(rowid, title, body)
        VALUES (new.id, new.title, new.body);
      END
    `);
  });

  afterEach(() => {
    closeDatabase(db);
  });

  it("indexes inserted rows automatically", () => {
    db.prepare("INSERT INTO documents (title, body) VALUES (?, ?)").run(
      "Deno Runtime",
      "Deno is a secure runtime for JavaScript and TypeScript",
    );
    db.prepare("INSERT INTO documents (title, body) VALUES (?, ?)").run(
      "Node.js Runtime",
      "Node.js is a JavaScript runtime built on V8",
    );

    const results = db.prepare(
      "SELECT d.id, d.title FROM documents_fts f JOIN documents d ON d.id = f.rowid WHERE documents_fts MATCH ? ORDER BY rank",
    ).all("deno") as Array<{ id: number; title: string }>;

    assertEquals(results.length, 1);
    assertEquals(results[0]!.title, "Deno Runtime");
  });

  it("returns BM25 ranked results", () => {
    db.prepare("INSERT INTO documents (title, body) VALUES (?, ?)").run(
      "SQLite Guide",
      "SQLite is an embedded SQL database engine",
    );
    db.prepare("INSERT INTO documents (title, body) VALUES (?, ?)").run(
      "Database Overview",
      "There are many database engines including SQLite and PostgreSQL",
    );

    const results = db.prepare(
      "SELECT d.title, rank FROM documents_fts f JOIN documents d ON d.id = f.rowid WHERE documents_fts MATCH ? ORDER BY rank",
    ).all("sqlite") as Array<{ title: string; rank: number }>;

    assertEquals(results.length, 2);
    // BM25 rank is negative; closer to 0 = better match
    // "SQLite Guide" should rank higher (more relevant)
    assertEquals(results[0]!.title, "SQLite Guide");
  });

  it("handles updates via triggers", () => {
    db.prepare("INSERT INTO documents (title, body) VALUES (?, ?)").run(
      "Old Title",
      "some content about dogs",
    );

    db.prepare("UPDATE documents SET title = ?, body = ? WHERE id = ?").run(
      "New Title",
      "some content about cats",
      1,
    );

    const oldResults = db.prepare(
      "SELECT rowid FROM documents_fts WHERE documents_fts MATCH ?",
    ).all("dogs") as Array<{ rowid: number }>;
    assertEquals(oldResults.length, 0);

    const newResults = db.prepare(
      "SELECT rowid FROM documents_fts WHERE documents_fts MATCH ?",
    ).all("cats") as Array<{ rowid: number }>;
    assertEquals(newResults.length, 1);
  });

  it("handles deletes via triggers", () => {
    db.prepare("INSERT INTO documents (title, body) VALUES (?, ?)").run(
      "Temporary",
      "this will be deleted",
    );

    db.prepare("DELETE FROM documents WHERE id = ?").run(1);

    const results = db.prepare(
      "SELECT rowid FROM documents_fts WHERE documents_fts MATCH ?",
    ).all("deleted") as Array<{ rowid: number }>;
    assertEquals(results.length, 0);
  });
});
