import type { NormalizedInput } from './slashCommandRouter.js';
import { createSessionEvolutionHooks, type SessionEvolutionDeps } from './evolutionRuntime.js';

import type { MemoryAuditEntry } from '@miumiu/memory/audit';
import { extractMemoryCandidate } from '@miumiu/memory/extractor';
import { stubMemoryJudge } from '@miumiu/memory/judge';
import type { RetrievableMemory } from '@miumiu/memory/retriever';
import { rankMemoriesForTurn } from '@miumiu/memory/retriever';

export type SessionRequest = NormalizedInput & {
  memoryAudit?: MemoryAuditEntry[];
  appendForegroundEvent?: SessionEvolutionDeps['appendForegroundEvent'];
  evolutionStore?: SessionEvolutionDeps['evolutionStore'];
  foregroundEvolutionNow?: SessionEvolutionDeps['now'];
  foregroundEvolutionActionId?: SessionEvolutionDeps['createActionId'];
};

export function runPiTurn(request: SessionRequest): { text: string; audit: MemoryAuditEntry[] } {
  const audit = request.memoryAudit ?? buildFallbackMemoryAudit(request);
  const evolutionHooks = createSessionEvolutionHooks({
    appendForegroundEvent: request.appendForegroundEvent,
    evolutionStore: request.evolutionStore,
    now: request.foregroundEvolutionNow,
    createActionId: request.foregroundEvolutionActionId
  });

  try {
    evolutionHooks.onTurnCompleted(request);
  } catch {
    // Foreground evolution should never block the live interaction path.
  }

  if (request.kind === 'skill') {
    const suffix = request.args.length > 0 ? ` ${request.args.join(' ')}` : '';

    return {
      text: `skill:${request.name}${suffix}`,
      audit,
    };
  }

  return {
    text: request.text,
    audit,
  };
}

function buildFallbackMemoryAudit(request: SessionRequest): MemoryAuditEntry[] {
  const requestText = getRequestText(request).trim();

  if (!requestText) {
    return [];
  }

  const candidate = extractMemoryCandidate(requestText);
  const judgment = stubMemoryJudge({ content: candidate.content });
  const now = Date.now();
  const fallbackMemory: RetrievableMemory = {
    memoryId: `request:${request.kind}`,
    kind: candidate.kind,
    content: candidate.content,
    summary: null,
    tier: 'short',
    status: 'active',
    sourceType: 'runtime-fallback',
    importanceScore: judgment.importanceScore,
    coreIdentityScore: judgment.coreIdentityScore,
    mentionCount: candidate.mentionCount,
    reuseCount: candidate.reuseCount,
    confidence: Math.max(judgment.coreIdentityScore, 0.5),
    stabilityScore: judgment.coreIdentityScore,
    contradictionRisk: judgment.contradictionRisk,
    firstSeenAtTs: now,
    lastSeenAtTs: now,
    lastUsedAtTs: null,
    originEventId: null
  };
  const ranked = rankMemoriesForTurn({ text: requestText }, [fallbackMemory]);

  return ranked.map(({ memoryId, retrievalReason, tier }) => ({
    memoryId,
    tier,
    retrievalReason
  }));
}

function getRequestText(request: SessionRequest): string {
  if (request.kind === 'skill') {
    return [request.name, ...request.args].join(' ');
  }

  return request.text;
}
