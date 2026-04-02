import type { NormalizedInput } from './slashCommandRouter.js';

import type { MemoryAuditEntry } from '@miumiu/memory/audit';
import { extractMemoryCandidate } from '@miumiu/memory/extractor';
import { stubMemoryJudge } from '@miumiu/memory/judge';
import { rankMemoriesForTurn } from '@miumiu/memory/retriever';

export type SessionRequest = NormalizedInput & {
  memoryAudit?: MemoryAuditEntry[];
};

export function runPiTurn(request: SessionRequest): { text: string; audit: MemoryAuditEntry[] } {
  const audit = request.memoryAudit ?? buildFallbackMemoryAudit(request);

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
  const ranked = rankMemoriesForTurn(requestText, [
    {
      memoryId: `request:${request.kind}`,
      content: candidate.content,
      tier: 'short',
      importanceScore: judgment.importanceScore,
      mentionCount: candidate.mentionCount,
      confidence: Math.max(judgment.coreIdentityScore, 0.5),
      contradictionRisk: judgment.contradictionRisk
    }
  ]);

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
