import { randomUUID } from 'node:crypto';
import os from 'node:os';

import { createMemoryStore, type MemoryStore } from '@miumiu/memory';

import type { NormalizedInput } from './slashCommandRouter.js';
import { buildRuntimeProfile } from './runtimeProfile.js';

export interface ForegroundEvolutionEvent {
  sourceType: string;
  content: string;
}

type ForegroundEvolutionStore = Pick<MemoryStore['evolution'], 'appendAction'>;

export interface SessionEvolutionDeps {
  appendForegroundEvent?: (event: ForegroundEvolutionEvent) => void;
  evolutionStore?: ForegroundEvolutionStore;
  now?: () => number;
  createActionId?: () => string;
}

let defaultForegroundEvolutionStore: ForegroundEvolutionStore | null = null;

export function createForegroundEvolutionAppender({
  evolutionStore,
  now = Date.now,
  createActionId = randomUUID
}: Omit<SessionEvolutionDeps, 'appendForegroundEvent'> = {}): (event: ForegroundEvolutionEvent) => void {
  const store = evolutionStore ?? getDefaultForegroundEvolutionStore();

  return (event: ForegroundEvolutionEvent): void => {
    store.appendAction({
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
  };
}

export function createSessionEvolutionHooks({
  appendForegroundEvent,
  evolutionStore,
  now,
  createActionId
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

      persistForegroundEvent ??= createForegroundEvolutionAppender({ evolutionStore, now, createActionId });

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

function getDefaultForegroundEvolutionStore(): ForegroundEvolutionStore {
  if (defaultForegroundEvolutionStore) {
    return defaultForegroundEvolutionStore;
  }

  defaultForegroundEvolutionStore = createMemoryStore(buildRuntimeProfile(os.homedir()).sqlitePath).evolution;

  return defaultForegroundEvolutionStore;
}
