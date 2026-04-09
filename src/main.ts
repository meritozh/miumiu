import { closeDatabase, openDatabase } from "./memory/mod.ts";

const db = openDatabase(":memory:");

// Verify FTS5
db.exec("CREATE VIRTUAL TABLE _compile_check USING fts5(content)");
db.exec("INSERT INTO _compile_check(content) VALUES ('miumiu works')");

const result = db.prepare(
  "SELECT content FROM _compile_check WHERE _compile_check MATCH ?",
).get("miumiu") as { content: string } | undefined;

if (result?.content === "miumiu works") {
  console.log("miumiu v4 scaffold OK — SQLite + FTS5 verified");
} else {
  console.error("FTS5 verification failed");
  Deno.exit(1);
}

closeDatabase(db);
