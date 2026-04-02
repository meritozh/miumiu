export const memoriesTableSql = `
  CREATE TABLE IF NOT EXISTS memories (
    memory_id TEXT PRIMARY KEY,
    content TEXT NOT NULL,
    tier TEXT NOT NULL,
    kind TEXT NOT NULL,
    importance_score REAL NOT NULL,
    mention_count INTEGER NOT NULL,
    confidence REAL NOT NULL,
    status TEXT NOT NULL
  );
`;
