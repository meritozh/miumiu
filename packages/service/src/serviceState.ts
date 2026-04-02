import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';

export interface ServiceState {
  pid: number;
  status: 'running' | 'stopped';
  startedAt: string;
}

function isServiceState(value: unknown): value is ServiceState {
  if (typeof value !== 'object' || value === null) {
    return false;
  }

  const candidate = value as Record<string, unknown>;

  return (
    typeof candidate.pid === 'number' &&
    (candidate.status === 'running' || candidate.status === 'stopped') &&
    typeof candidate.startedAt === 'string'
  );
}

export function writeServiceState(pidPath: string, state: ServiceState): void {
  mkdirSync(path.dirname(pidPath), { recursive: true });
  writeFileSync(pidPath, JSON.stringify(state, null, 2));
}

export function readServiceState(pidPath: string): ServiceState | null {
  try {
    const parsed = JSON.parse(readFileSync(pidPath, 'utf8')) as unknown;

    if (isServiceState(parsed)) {
      return parsed;
    }

    return null;
  } catch {
    return null;
  }
}

export function readLiveServiceState(pidPath: string): ServiceState | null {
  const state = readServiceState(pidPath);

  if (state === null) {
    return null;
  }

  if (state.status === 'stopped') {
    return state;
  }

  return isProcessAlive(state.pid) ? state : null;
}

function isProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    const code = typeof error === 'object' && error !== null && 'code' in error ? error.code : undefined;

    if (code === 'EPERM') {
      return true;
    }

    return false;
  }
}
