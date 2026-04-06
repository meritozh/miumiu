import os from 'node:os';

import { buildRuntimeProfile, launchChatTui, readRecentEvolutionHistory } from '@miumiu/runtime-core';
import { readLiveServiceState } from '@miumiu/service';

import { createProgram } from './createProgram.js';

const homeDir = os.homedir();
const runtimeProfile = buildRuntimeProfile(homeDir);

function readServiceStatus(): 'running' | 'stopped' {
  return readLiveServiceState(runtimeProfile.pidPath)?.status ?? 'stopped';
}

const program = createProgram({
  launchChatTui,
  readServiceStatus,
  readEvolutionHistory: () => readRecentEvolutionHistory(homeDir)
});

void program.parseAsync(process.argv).catch((error: unknown) => {
  if (
    typeof error === 'object' &&
    error !== null &&
    'code' in error &&
    typeof error.code === 'string' &&
    error.code.startsWith('commander.')
  ) {
    process.exitCode = error.code === 'commander.helpDisplayed'
      ? 0
      : ('exitCode' in error && typeof error.exitCode === 'number' ? error.exitCode : 1);
    return;
  }

  const message = error instanceof Error ? error.message : String(error);

  if (message.length > 0) {
    process.stderr.write(`${message}\n`);
  }

  process.exitCode = 1;
  });
