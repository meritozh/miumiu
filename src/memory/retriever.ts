import type { MemoryRecord } from "./types.ts";
import type { MemoryStore } from "./store.ts";

export const STOP_WORDS: Set<string> = new Set([
  "a",
  "an",
  "and",
  "for",
  "help",
  "i",
  "is",
  "me",
  "my",
  "of",
  "on",
  "please",
  "should",
  "the",
  "to",
  "what",
  "with",
]);

const IDENTITY_PATTERNS = [
  /\bcall (?:the )?user\b/,
  /\bname (?:the )?user\b/,
  /\buser(?:'s)? name\b/,
  /\bpreferred name\b/,
  /\bcall me\b/,
  /\bmy name is\b/,
  /\bi am\b/,
  /\bidentity\b/,
];

export function tokenize(text: string): Set<string> {
  const tokens = text.toLowerCase().match(/[a-z0-9]+/g) ?? [];
  return new Set(tokens.filter((t) => t.length > 1 && !STOP_WORDS.has(t)));
}

export function getBaseRetrievalScore(input: {
  importanceScore: number;
  confidence: number;
  mentionCount: number;
  contradictionRisk: number;
}): number {
  return (
    input.importanceScore * 0.45 +
    input.confidence * 0.25 +
    Math.min(input.mentionCount, 10) * 0.04 -
    input.contradictionRisk * 0.35
  );
}

function getLexicalOverlap(
  text: string | null,
  queryTokens: Set<string>,
): number {
  if (!text || queryTokens.size === 0) return 0;
  const textTokens = tokenize(text);
  let shared = 0;
  for (const t of queryTokens) {
    if (textTokens.has(t)) shared++;
  }
  return shared / queryTokens.size;
}

function getLexicalBoost(
  record: MemoryRecord,
  queryTokens: Set<string>,
): number {
  return (
    getLexicalOverlap(record.content, queryTokens) * 0.3 +
    getLexicalOverlap(record.summary, queryTokens) * 0.2
  );
}

function getDateBoost(record: MemoryRecord, queryDate?: string): number {
  if (!queryDate) return 0;
  const recordDate = new Date(record.lastSeenAtTs).toISOString().slice(0, 10);
  return recordDate === queryDate ? 0.35 : 0;
}

function _isIdentityRelated(text: string): boolean {
  const lower = text.toLowerCase();
  return IDENTITY_PATTERNS.some((p) => p.test(lower));
}

function scoreAndRank(
  records: MemoryRecord[],
  queryTokens: Set<string>,
  queryDate?: string,
): MemoryRecord[] {
  const scored = records.map((r) => ({
    record: r,
    score: getBaseRetrievalScore(r) +
      getLexicalBoost(r, queryTokens) +
      getDateBoost(r, queryDate),
  }));
  scored.sort((a, b) => b.score - a.score);
  return scored.map((s) => s.record);
}

export function retrieveMemories(
  store: MemoryStore,
  query: string,
  options?: { limit?: number; date?: string },
): MemoryRecord[] {
  const limit = options?.limit ?? 25;
  const queryTokens = tokenize(query);

  // Try FTS first
  const ftsResults = store.ftsSearch(query, limit);

  if (ftsResults.length > 0) {
    return scoreAndRank(ftsResults, queryTokens, options?.date).slice(
      0,
      limit,
    );
  }

  // Fallback: structural ranking
  const allActive = store.listAllActive();
  return scoreAndRank(allActive, queryTokens, options?.date).slice(0, limit);
}
