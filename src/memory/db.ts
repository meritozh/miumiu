import { DatabaseSync } from "node:sqlite";

/**
 * Opens a SQLite database with WAL mode enabled.
 * FTS5 is available by default in Deno's bundled SQLite.
 */
export function openDatabase(path: string): DatabaseSync {
  const db = new DatabaseSync(path);
  db.exec("PRAGMA journal_mode = WAL");
  db.exec("PRAGMA foreign_keys = ON");
  db.exec("PRAGMA busy_timeout = 5000");
  return db;
}

/**
 * Closes a database connection.
 */
export function closeDatabase(db: DatabaseSync): void {
  db.close();
}
