import { randomUUID } from 'node:crypto';
import os from 'node:os';

import { createMemoryStore, type MemoryStore } from '@miumiu/memory';
import { decideForegroundEvolutionAction } from '@miumiu/memory/evolution-policy';
import { computeEvolutionSignals } from '@miumiu/memory/evolution-scoring';
import { extractMemoryCandidate } from '@miumiu/memory/extractor';
import { stubMemoryJudge } from '@miumiu/memory/judge';

import type { NormalizedInput } from './slashCommandRouter.js';
import { buildRuntimeProfile } from './runtimeProfile.js';

export interface ForegroundEvolutionEvent {
  sourceType: string;
  content: string;
}

type ForegroundEvolutionMemoryStore = Pick<MemoryStore, 'events' | 'transaction' | 'records' | 'evolution'>;
type ForegroundEvolutionStore = Pick<MemoryStore['evolution'], 'appendAction'>;

export interface SessionEvolutionDeps {
  appendForegroundEvent?: (event: ForegroundEvolutionEvent) => void;
  memoryStore?: ForegroundEvolutionMemoryStore;
  evolutionStore?: ForegroundEvolutionStore;
  now?: () => number;
  createActionId?: () => string;
  createMemoryId?: () => string;
}

let defaultForegroundMemoryStore: ForegroundEvolutionMemoryStore | null = null;

export function createForegroundEvolutionAppender({
  memoryStore,
  evolutionStore,
  now = Date.now,
  createActionId = randomUUID,
  createMemoryId = randomUUID
}: Omit<SessionEvolutionDeps, 'appendForegroundEvent'> = {}): (event: ForegroundEvolutionEvent) => void {
  const store = memoryStore ?? (evolutionStore ? null : getDefaultForegroundMemoryStore());

  return (event: ForegroundEvolutionEvent): void => {
    if (!store) {
      evolutionStore?.appendAction({
        actionId: createActionId(),
        actionType: 'candidate_created',
        memoryId: null,
        sessionId: null,
        detailJson: JSON.stringify({
          sourceType: event.sourceType,
          content: event.content
        }),
        createdAtTs: now()
      });

      return;
    }

    const nowTs = now();
    const activeRecord = store.records.listActive().find((record) => record.content === event.content);

    if (activeRecord) {
      const updatedMentionCount = activeRecord.mentionCount + 1;
      const signals = computeEvolutionSignals({
        mentionCount: updatedMentionCount,
        reuseCount: activeRecord.reuseCount,
        correctedCount: 0,
        contradictionCount: activeRecord.contradictionRisk >= 0.5 ? 1 : 0,
        lastUsedAtTs: activeRecord.lastUsedAtTs,
        nowTs
      });
      const decision = decideForegroundEvolutionAction({
        isIdentityCritical: activeRecord.coreIdentityScore >= 0.8,
        correctionPressure: signals.correctionPressure,
        contradictionPressure: signals.contradictionPressure,
        mentionStrength: signals.mentionStrength
      });

      const updatedRecord = {
        ...activeRecord,
        mentionCount: updatedMentionCount,
        tier: decision.type === 'memory_promoted' && activeRecord.tier === 'short' ? 'middle' : activeRecord.tier,
        stabilityScore: Math.max(activeRecord.stabilityScore, Math.min(1, updatedMentionCount / 10)),
        lastSeenAtTs: nowTs
      };
      const action = {
        actionId: createActionId(),
        actionType: decision.type,
        memoryId: activeRecord.memoryId,
        sessionId: null,
        detailJson: JSON.stringify({
          sourceType: event.sourceType,
          content: event.content,
          reason: decision.reason,
          signals
        }),
        createdAtTs: nowTs
      };

      store.transaction(() => {
        store.records.upsert(updatedRecord);
        store.evolution.appendAction(action);
      });

      return;
    }

    const candidate = extractMemoryCandidate(event.content);
    const judgment = stubMemoryJudge({ content: candidate.content });
    const memoryId = createMemoryId();
    const signals = computeEvolutionSignals({
      mentionCount: candidate.mentionCount,
      reuseCount: candidate.reuseCount,
      correctedCount: 0,
      contradictionCount: judgment.contradictionRisk >= 0.5 ? 1 : 0,
      lastUsedAtTs: null,
      nowTs
    });
    const decision = decideForegroundEvolutionAction({
      isIdentityCritical: judgment.coreIdentityScore >= 0.8,
      correctionPressure: signals.correctionPressure,
      contradictionPressure: signals.contradictionPressure,
      mentionStrength: signals.mentionStrength
    });
    const nextTier = decision.type === 'memory_promoted' ? 'middle' as const : 'short' as const;

    const record = {
      memoryId,
      kind: candidate.kind,
      content: candidate.content,
      summary: null,
      tier: nextTier,
      status: 'active',
      sourceType: event.sourceType,
      importanceScore: judgment.importanceScore,
      coreIdentityScore: judgment.coreIdentityScore,
      mentionCount: candidate.mentionCount,
      reuseCount: candidate.reuseCount,
      confidence: Math.max(judgment.coreIdentityScore, 0.5),
      stabilityScore: Math.max(judgment.coreIdentityScore, Math.min(1, signals.mentionStrength / 10)),
      contradictionRisk: judgment.contradictionRisk,
      firstSeenAtTs: nowTs,
      lastSeenAtTs: nowTs,
      lastUsedAtTs: null,
      originEventId: null
    };
    const action = {
      actionId: createActionId(),
      actionType: decision.type,
      memoryId,
      sessionId: null,
      detailJson: JSON.stringify({
        sourceType: event.sourceType,
        content: event.content,
          reason: decision.reason,
          signals
        }),
        createdAtTs: nowTs
    };

    store.transaction(() => {
      store.records.upsert(record);
      store.evolution.appendAction(action);
    });
  };
}

export function createSessionEvolutionHooks({
  appendForegroundEvent,
  memoryStore,
  evolutionStore,
  now,
  createActionId,
  createMemoryId
}: SessionEvolutionDeps = {}): {
  onTurnCompleted(request: NormalizedInput): void;
} {
  let persistForegroundEvent = appendForegroundEvent;

  return {
    onTurnCompleted(request: NormalizedInput): void {
      const content = getEvolutionContent(request);

      if (!content.trim()) {
        return;
      }

      persistForegroundEvent ??= createForegroundEvolutionAppender({
        memoryStore,
        evolutionStore,
        now,
        createActionId,
        createMemoryId
      });

      persistForegroundEvent({
        sourceType: 'conversation',
        content
      });
    }
  };
}

function getEvolutionContent(request: NormalizedInput): string {
  if (request.kind === 'skill') {
    return [request.name, ...request.args].join(' ');
  }

  return request.text;
}

function getDefaultForegroundMemoryStore(): ForegroundEvolutionMemoryStore {
  if (defaultForegroundMemoryStore) {
    return defaultForegroundMemoryStore;
  }

  defaultForegroundMemoryStore = createMemoryStore(buildRuntimeProfile(os.homedir()).sqlitePath);

  return defaultForegroundMemoryStore;
}
