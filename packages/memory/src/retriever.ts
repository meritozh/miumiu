import type { MemoryAuditEntry, MemoryTier } from './audit.js';
import { getLexicalOverlapScore, searchMemoryRecordsLexically } from './fts.js';

export interface RetrievalQuery {
  text: string;
  date?: string;
}

export interface RetrievableMemory {
  memoryId: string;
  kind: string;
  content: string;
  summary: string | null;
  tier: MemoryTier;
  status: string;
  sourceType: string;
  importanceScore: number;
  coreIdentityScore: number;
  mentionCount: number;
  reuseCount: number;
  confidence: number;
  stabilityScore: number;
  contradictionRisk: number;
  firstSeenAtTs: number;
  lastSeenAtTs: number;
  lastUsedAtTs: number | null;
  originEventId: string | null;
  eventDate?: string;
}

export interface RankedMemory extends RetrievableMemory, MemoryAuditEntry {
  retrievalScore: number;
}

export interface RetrieveMemoriesOptions {
  candidateLimit?: number;
  resultLimit?: number;
}

const identityPatterns = [
  /\bcall (?:the )?user\b/,
  /\bname (?:the )?user\b/,
  /\buser(?:'s)? name\b/,
  /\bpreferred name\b/,
  /\bcall me\b/,
  /\bmy name is\b/,
  /\bi am\b/,
  /\bidentity\b/
];

const stopWords = new Set([
  'a',
  'an',
  'and',
  'for',
  'help',
  'i',
  'is',
  'me',
  'my',
  'of',
  'on',
  'please',
  'should',
  'the',
  'to',
  'what',
  'with'
]);

export function rankMemoriesForTurn(query: RetrievalQuery, memories: RetrievableMemory[]): RankedMemory[] {
  const queryTokens = tokenize(query.text);

  return [...memories]
    .map((memory) => ({
      ...memory,
      retrievalReason: getRetrievalReason(memory.content),
      retrievalScore: getRetrievalScore(memory, query, queryTokens)
    }))
    .sort((left, right) => right.retrievalScore - left.retrievalScore);
}

export function retrieveMemoriesForTurn(
  dbPath: string,
  query: RetrievalQuery,
  options: RetrieveMemoriesOptions = {}
): RankedMemory[] {
  const candidates = searchMemoryRecordsLexically(dbPath, query.text, {
    date: query.date,
    limit: options.candidateLimit ?? 25
  });
  const ranked = rankMemoriesForTurn(
    query,
    candidates.map((candidate) => ({
      ...candidate,
      eventDate: candidate.eventDate ?? undefined
    }))
  );

  return ranked.slice(0, options.resultLimit ?? ranked.length);
}

function getRetrievalReason(content: string): MemoryAuditEntry['retrievalReason'] {
  if (looksIdentityLike(content)) {
    return 'high-importance identity memory';
  }

  return 'recent contextual memory';
}

function looksIdentityLike(value: string): boolean {
  const normalizedValue = normalizeText(value);

  return identityPatterns.some((pattern) => pattern.test(normalizedValue));
}

function getRetrievalScore(memory: RetrievableMemory, query: RetrievalQuery, queryTokens: Set<string>): number {
  return getBaseRetrievalScore(memory) + getLexicalBoost(memory, queryTokens) + getDateBoost(memory, query.date);
}

function getBaseRetrievalScore(memory: RetrievableMemory): number {
  return (
    memory.importanceScore * 0.45 +
    memory.confidence * 0.25 +
    Math.min(memory.mentionCount, 10) * 0.04 -
    memory.contradictionRisk * 0.35
  );
}

function getLexicalBoost(memory: RetrievableMemory, queryTokens: Set<string>): number {
  const contentScore = getLexicalOverlapScore(queryTokens, memory.content);
  const summaryScore = memory.summary ? getLexicalOverlapScore(queryTokens, memory.summary) : 0;

  return contentScore * 0.3 + summaryScore * 0.2;
}

function getDateBoost(memory: RetrievableMemory, queryDate?: string): number {
  if (!queryDate || !memory.eventDate) {
    return 0;
  }

  return memory.eventDate === queryDate ? 0.35 : 0;
}

function normalizeText(value: string): string {
  return value.toLowerCase();
}

function tokenize(value: string): Set<string> {
  const tokens = normalizeText(value).match(/[a-z0-9]+/g) ?? [];

  return new Set(tokens.filter((token) => token.length > 1 && !stopWords.has(token)));
}
