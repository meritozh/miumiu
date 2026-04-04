import { randomUUID } from 'node:crypto';

import type { MemoryStore } from './store.js';

export interface DreamBatchInput {
  isIdle: boolean;
  batchSize: number;
  candidates: string[];
  dreamRunId?: string;
  sessionId?: string | null;
  evolutionStore?: Pick<MemoryStore['evolution'], 'appendAction' | 'appendDreamRun'>;
  lifecycle?: DreamLifecycleCallbacks;
  now?: () => number;
  createActionId?: () => string;
}

export interface DreamBatchResult {
  started: boolean;
  processed: string[];
  cancelled: boolean;
}

export interface DreamLifecycleEvent {
  dreamRunId: string;
  sessionId: string | null;
  batchSize: number;
  candidateCount: number;
  processed: string[];
  startedAtTs: number;
  completedAtTs: number | null;
}

export interface DreamLifecycleCallbacks {
  onStarted?: (event: DreamLifecycleEvent) => void | Promise<void>;
  onCompleted?: (event: DreamLifecycleEvent) => void | Promise<void>;
  onCancelled?: (event: DreamLifecycleEvent) => void | Promise<void>;
}

export async function runDreamBatch(input: DreamBatchInput): Promise<DreamBatchResult> {
  const now = input.now ?? Date.now;
  const createActionId = input.createActionId ?? randomUUID;
  const dreamRunId = input.dreamRunId ?? randomUUID();
  const sessionId = input.sessionId ?? null;
  const batchSize = Number.isFinite(input.batchSize) && input.batchSize > 0 ? input.batchSize : 0;

  if (!input.isIdle) {
    const cancelledAtTs = now();
    const cancelledEvent: DreamLifecycleEvent = {
      dreamRunId,
      sessionId,
      batchSize,
      candidateCount: input.candidates.length,
      processed: [],
      startedAtTs: cancelledAtTs,
      completedAtTs: cancelledAtTs
    };

    await persistDreamLifecycle({
      input,
      actionId: createActionId(),
      actionType: 'dream_cancelled',
      dreamStatus: 'cancelled',
      event: cancelledEvent,
      callback: input.lifecycle?.onCancelled
    });

    return {
      started: false,
      processed: [],
      cancelled: true
    };
  }

  const startedAtTs = now();
  const startedEvent: DreamLifecycleEvent = {
    dreamRunId,
    sessionId,
    batchSize,
    candidateCount: input.candidates.length,
    processed: [],
    startedAtTs,
    completedAtTs: null
  };

  await persistDreamLifecycle({
    input,
    actionId: createActionId(),
    actionType: 'dream_started',
    dreamStatus: 'started',
    event: startedEvent,
    callback: input.lifecycle?.onStarted
  });

  const processed = input.candidates.slice(0, batchSize);
  const completedAtTs = now();
  const completedEvent: DreamLifecycleEvent = {
    ...startedEvent,
    processed,
    completedAtTs
  };

  await persistDreamLifecycle({
    input,
    actionId: createActionId(),
    actionType: 'dream_completed',
    dreamStatus: 'completed',
    event: completedEvent,
    callback: input.lifecycle?.onCompleted
  });

  return {
    started: true,
    processed,
    cancelled: false
  };
}

async function persistDreamLifecycle({
  input,
  actionId,
  actionType,
  dreamStatus,
  event,
  callback
}: {
  input: DreamBatchInput;
  actionId: string;
  actionType: 'dream_started' | 'dream_completed' | 'dream_cancelled';
  dreamStatus: 'started' | 'completed' | 'cancelled';
  event: DreamLifecycleEvent;
  callback?: (event: DreamLifecycleEvent) => void | Promise<void>;
}): Promise<void> {
  input.evolutionStore?.appendAction({
    actionId,
    actionType,
    memoryId: null,
    sessionId: event.sessionId,
    detailJson: JSON.stringify({
      dreamRunId: event.dreamRunId,
      batchSize: event.batchSize,
      candidateCount: event.candidateCount,
      processed: event.processed,
      startedAtTs: event.startedAtTs,
      completedAtTs: event.completedAtTs
    }),
    createdAtTs: event.completedAtTs ?? event.startedAtTs
  });
  input.evolutionStore?.appendDreamRun({
    dreamRunId: event.dreamRunId,
    status: dreamStatus,
    batchSize: event.batchSize,
    startedAtTs: event.startedAtTs,
    completedAtTs: event.completedAtTs
  });

  await callback?.(event);
}
