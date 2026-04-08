import os from 'node:os';

import { InteractiveMode, createAgentSession } from '@mariozechner/pi-coding-agent';
import {
  buildRuntimeProfile,
  createChatTuiLauncher,
  readRecentEvolutionHistory,
  resolveAgentConfig
} from '@miumiu/runtime-core';
import { readLiveServiceState } from '@miumiu/service';

import { createProgram } from './createProgram.js';

async function buildChatTuiLauncher(homeDir: string): Promise<() => Promise<void>> {
  const resolvedAgentConfig = await resolveAgentConfig({
    homeDir,
    cwd: process.cwd(),
    env: process.env
  });

  return createChatTuiLauncher({
    agentConfig: resolvedAgentConfig,
    createAgentSession,
    InteractiveMode,
    runtimeDefaults: {
      appName: 'miumiu',
      runtimeRoot: resolvedAgentConfig.runtimeRoot
    }
  });
}

function isChatInvocation(argv: readonly string[]): boolean {
  return argv[2] === 'chat';
}

function shouldResolveChatConfigAtStartup(argv: readonly string[]): boolean {
  if (!isChatInvocation(argv)) {
    return false;
  }

  return argv.length === 3;
}

function handleStartupError(error: unknown): void {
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
}

export async function main(argv = process.argv): Promise<void> {
  const homeDir = os.homedir();
  const runtimeProfile = buildRuntimeProfile(homeDir);
  const launchChatTuiPromise = shouldResolveChatConfigAtStartup(argv)
    ? buildChatTuiLauncher(homeDir)
    : undefined;

  async function launchChatTui(): Promise<void> {
    const chatTuiLauncher = await (launchChatTuiPromise ?? buildChatTuiLauncher(homeDir));

    await chatTuiLauncher();
  }

  function readServiceStatus(): 'running' | 'stopped' {
    return readLiveServiceState(runtimeProfile.pidPath)?.status ?? 'stopped';
  }

  const program = createProgram({
    launchChatTui,
    readServiceStatus,
    readEvolutionHistory: () => readRecentEvolutionHistory(homeDir)
  });

  await program.parseAsync(argv);
}

void main().catch(handleStartupError);
