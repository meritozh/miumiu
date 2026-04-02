import type { MemoryAuditEntry, MemoryTier } from './audit.js';

export interface RetrievableMemory {
  memoryId: string;
  content: string;
  tier: MemoryTier;
  importanceScore: number;
  mentionCount: number;
  confidence: number;
  contradictionRisk: number;
}

export interface RankedMemory extends RetrievableMemory, MemoryAuditEntry {}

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
  'please',
  'should',
  'the',
  'to',
  'what',
  'with'
]);

export function rankMemoriesForTurn(query: string, memories: RetrievableMemory[]): RankedMemory[] {
  const normalizedQuery = normalizeText(query);
  const queryTokens = tokenize(query);

  return [...memories]
    .map((memory) => ({
      ...memory,
      retrievalReason: getRetrievalReason(memory.content)
    }))
    .sort((left, right) => getRetrievalScore(right, normalizedQuery, queryTokens) - getRetrievalScore(left, normalizedQuery, queryTokens));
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

function getRetrievalScore(memory: RetrievableMemory, normalizedQuery: string, queryTokens: Set<string>): number {
  return getBaseRetrievalScore(memory) + getQueryAwarenessBoost(memory.content, normalizedQuery, queryTokens);
}

function getBaseRetrievalScore(memory: RetrievableMemory): number {
  return (
    memory.importanceScore * 0.5 +
    memory.mentionCount * 0.05 +
    memory.confidence * 0.3 -
    memory.contradictionRisk * 0.4
  );
}

function getQueryAwarenessBoost(content: string, normalizedQuery: string, queryTokens: Set<string>): number {
  if (queryTokens.size === 0 && !normalizedQuery) {
    return 0;
  }

  const contentTokens = tokenize(content);
  const overlappingTokens = [...queryTokens].filter((token) => contentTokens.has(token)).length;
  const lexicalOverlapBoost = queryTokens.size === 0 ? 0 : (overlappingTokens / queryTokens.size) * 0.35;
  const identityIntentBoost = looksIdentityLike(normalizedQuery) && looksIdentityLike(content) ? 0.2 : 0;

  return lexicalOverlapBoost + identityIntentBoost;
}

function normalizeText(value: string): string {
  return value.toLowerCase();
}

function tokenize(value: string): Set<string> {
  const tokens = normalizeText(value).match(/[a-z0-9]+/g) ?? [];

  return new Set(tokens.filter((token) => token.length > 2 && !stopWords.has(token)));
}
