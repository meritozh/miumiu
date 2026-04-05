import { randomUUID } from 'node:crypto';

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
  memoryStore?: SessionEvolutionDeps['memoryStore'];
  evolutionStore?: SessionEvolutionDeps['evolutionStore'];
  foregroundEvolutionNow?: SessionEvolutionDeps['now'];
  foregroundEvolutionActionId?: SessionEvolutionDeps['createActionId'];
  foregroundEvolutionMemoryId?: SessionEvolutionDeps['createMemoryId'];
};

export function runPiTurn(request: SessionRequest): { text: string; audit: MemoryAuditEntry[] } {
  const audit = request.memoryAudit ?? buildFallbackMemoryAudit(request);
  const evolutionHooks = createSessionEvolutionHooks({
    appendForegroundEvent: request.appendForegroundEvent,
    memoryStore: request.memoryStore,
    evolutionStore: request.evolutionStore,
    now: request.foregroundEvolutionNow,
    createActionId: request.foregroundEvolutionActionId,
    createMemoryId: request.foregroundEvolutionMemoryId
  });

  try {
    evolutionHooks.onTurnCompleted(request);
  } catch (error) {
    appendForegroundFailure(request, error);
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

function appendForegroundFailure(request: SessionRequest, error: unknown): void {
  const evolutionStore = request.memoryStore?.evolution ?? request.evolutionStore;
  const createdAtTs = request.foregroundEvolutionNow?.() ?? Date.now();
  const createdAtIso = new Date(createdAtTs).toISOString();
  const actionId = request.foregroundEvolutionActionId?.() ?? randomUUID();
  const content = getRequestText(request);

  if (!evolutionStore) {
    appendForegroundFailureEvent(request, actionId, content, createdAtTs, createdAtIso, error);
    return;
  }

  try {
    evolutionStore.appendAction({
      actionId,
      actionType: 'foreground_failed',
      memoryId: null,
      sessionId: null,
      detailJson: JSON.stringify({
        sourceType: 'conversation',
        content,
        message: error instanceof Error ? error.message : String(error)
      }),
      createdAtTs
    });
  } catch {
    appendForegroundFailureEvent(request, actionId, content, createdAtTs, createdAtIso, error);
  }
}

function appendForegroundFailureEvent(
  request: SessionRequest,
  actionId: string,
  content: string,
  createdAtTs: number,
  createdAtIso: string,
  error: unknown
): void {
  if (!request.memoryStore) {
    return;
  }

  try {
    request.memoryStore.events.append({
      eventId: `foreground-failure:${actionId}`,
      sessionId: 'foreground-evolution',
      taskId: null,
      agentId: null,
      eventType: 'evolution_error',
      sourceType: 'foreground-evolution',
      content,
      rawPayloadJson: JSON.stringify({
        message: error instanceof Error ? error.message : String(error)
      }),
      createdAtTs,
      createdAtIso,
      eventDate: createdAtIso.slice(0, 10),
      importanceHint: null,
      confidenceHint: null
    });
  } catch {
    // Diagnostic logging must also stay non-blocking.
  }
}
