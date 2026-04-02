import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { describe, expect, it } from 'vitest';
import { readLiveServiceState, writeServiceState, readServiceState } from '@miumiu/service';

describe('serviceState', () => {
  it('writes and reloads the daemon pid/status file', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'miumiu-service-'));
    const pidPath = path.join(root, 'miumiu.pid');

    writeServiceState(pidPath, { pid: 4321, status: 'running', startedAt: '2026-03-31T00:00:00.000Z' });

    expect(readFileSync(pidPath, 'utf8')).toContain('4321');
    expect(readServiceState(pidPath)).toEqual({
      pid: 4321,
      status: 'running',
      startedAt: '2026-03-31T00:00:00.000Z'
    });
  });

  it('returns null when the state file cannot be parsed', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'miumiu-service-'));
    const pidPath = path.join(root, 'miumiu.pid');

    writeFileSync(pidPath, '{not-json');

    expect(readServiceState(pidPath)).toBeNull();
  });

  it('returns null when the state file contains parseable JSON with an invalid shape', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'miumiu-service-'));
    const pidPath = path.join(root, 'miumiu.pid');

    writeFileSync(
      pidPath,
      JSON.stringify({
        pid: '4321',
        status: 'paused',
        startedAt: 123
      })
    );

    expect(readServiceState(pidPath)).toBeNull();
  });

  it('returns null when the state path cannot be read', () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'miumiu-service-'));
    const pidPath = path.join(root, 'state-dir');

    mkdirSync(pidPath);

    expect(readServiceState(pidPath)).toBeNull();
  });

  it('returns null for a running state whose pid is no longer alive', async () => {
    const root = mkdtempSync(path.join(os.tmpdir(), 'miumiu-service-'));
    const pidPath = path.join(root, 'miumiu.pid');
    const child = spawn(process.execPath, ['-e', 'setTimeout(() => process.exit(0), 0)']);

    await once(child, 'close');

    writeServiceState(pidPath, {
      pid: child.pid!,
      status: 'running',
      startedAt: '2026-03-31T00:00:00.000Z'
    });

    expect(readLiveServiceState(pidPath)).toBeNull();
  });
});
