import { existsSync } from 'node:fs';

import { createMemoryStore } from '@miumiu/memory';

import { buildRuntimeProfile } from './runtimeProfile.js';

export function readRecentEvolutionHistory(homeDir: string): string[] {
  const sqlitePath = buildRuntimeProfile(homeDir).sqlitePath;

  if (!existsSync(sqlitePath)) {
    return [];
  }

  const store = createMemoryStore(sqlitePath);

  return store.evolution.listRecentActions(100).map((action) => [
    action.createdAtTs,
    action.actionType,
    action.memoryId ?? '-',
    action.detailJson
  ].join(' '));
}
