import { existsSync } from 'node:fs';
import os from 'node:os';

import { createMemoryStore } from '@miumiu/memory';
import type { MemoryStore } from '@miumiu/memory';
import { buildRuntimeProfile } from '@miumiu/runtime-core';
import { writeServiceState } from '@miumiu/service';

import { isDaemonIdle, runDreamSchedulerTick } from './daemonLoop.js';

const DREAM_ACTIVITY_SNAPSHOT_LIMIT = 10_000;

const profile = buildRuntimeProfile(os.homedir());

writeServiceState(profile.pidPath, {
  pid: process.pid,
  status: 'running',
  startedAt: new Date().toISOString(),
});

console.log('daemon ready');

let dreamTickInFlight = false;
let daemonStore: MemoryStore | null = null;

const heartbeat = setInterval(() => {
  if (dreamTickInFlight) {
    return;
  }

  dreamTickInFlight = true;

  void runDreamSchedulerTick({
    homeDir: os.homedir(),
    memoryStore: getDaemonStore() ?? undefined,
    isIdle: () => isDaemonIdle({
      actions: buildDreamActivitySnapshot(),
      nowTs: Date.now(),
      idleWindowMs: 30_000
    }),
    batchSize: 5
  }).catch(() => {
    // Daemon background failures must stay non-blocking until richer diagnostics exist.
  }).finally(() => {
    dreamTickInFlight = false;
  });
}, 1_000);

function stopDaemon(signal: NodeJS.Signals): void {
  clearInterval(heartbeat);
  writeServiceState(profile.pidPath, {
    pid: process.pid,
    status: 'stopped',
    startedAt: new Date().toISOString(),
  });
  process.exit(signal === 'SIGTERM' ? 0 : 130);
}

process.on('SIGINT', () => {
  stopDaemon('SIGINT');
});

process.on('SIGTERM', () => {
  stopDaemon('SIGTERM');
});

function buildDreamActivitySnapshot(): Array<{ actionType: string; detailJson: string; createdAtTs: number }> {
  const store = getDaemonStore();

  if (!store) {
    return [];
  }

  return store.evolution.listRecentActions(DREAM_ACTIVITY_SNAPSHOT_LIMIT).map((action) => ({
    actionType: action.actionType,
    detailJson: action.detailJson,
    createdAtTs: action.createdAtTs
  }));
}

function getDaemonStore(): MemoryStore | null {
  if (daemonStore) {
    return daemonStore;
  }

  if (!existsSync(profile.sqlitePath)) {
    return null;
  }

  daemonStore = createMemoryStore(profile.sqlitePath);

  return daemonStore;
}
