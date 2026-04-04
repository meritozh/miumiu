import os from 'node:os';
import path from 'node:path';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync } from 'node:fs';

import { describe, expect, it } from 'vitest';

const workspaceRoot = path.resolve(import.meta.dirname, '../..');
const daemonEntryPoint = path.join(workspaceRoot, 'apps/daemon/src/main.ts');
const cliEntryPoint = path.join(workspaceRoot, 'apps/cli/src/main.ts');
const daemonReadyTimeoutMs = 15_000;

describe('service and chat smoke flow', () => {
  it('reports service status and advertises chat as an interactive TUI', async () => {
    const homeDir = mkdtempSync(path.join(os.tmpdir(), 'miumiu-e2e-home-'));
    const commandEnv = { ...process.env, HOME: homeDir };
    const daemon = spawn('node', ['--import', 'tsx', daemonEntryPoint], {
      cwd: workspaceRoot,
      env: commandEnv,
      stdio: ['ignore', 'pipe', 'pipe']
    });

    try {
      await waitForDaemonReady(daemon);
      await expectDaemonToStayAlive(daemon, 200);

      const runningStatus = execFileSync('node', ['--import', 'tsx', cliEntryPoint, 'service', 'status'], {
        cwd: workspaceRoot,
        encoding: 'utf8',
        env: commandEnv,
      });

      expect(runningStatus).toContain('running');

      const chatHelp = execFileSync('node', ['--import', 'tsx', cliEntryPoint, 'chat', '--help'], {
        cwd: workspaceRoot,
        encoding: 'utf8',
        env: commandEnv,
      });

      expect(chatHelp).toContain('Enter the interactive miumiu chat TUI');
      expect(chatHelp).not.toContain('<input');

      daemon.kill('SIGTERM');
      await once(daemon, 'close');

      const stoppedStatus = execFileSync('node', ['--import', 'tsx', cliEntryPoint, 'service', 'status'], {
        cwd: workspaceRoot,
        encoding: 'utf8',
        env: commandEnv,
      });

      expect(stoppedStatus).toContain('stopped');
    } finally {
      if (daemon.exitCode === null && !daemon.killed) {
        daemon.kill('SIGTERM');
        await once(daemon, 'close');
      }
    }
  }, 60_000);
});

async function waitForDaemonReady(daemon: ReturnType<typeof spawn>): Promise<void> {
  let stdout = '';
  let stderr = '';

  const ready = new Promise<void>((resolve, reject) => {
    daemon.stdout?.on('data', (chunk: Buffer | string) => {
      stdout += chunk.toString();

      if (stdout.includes('daemon ready')) {
        resolve();
      }
    });

    daemon.stderr?.on('data', (chunk: Buffer | string) => {
      stderr += chunk.toString();
    });

    daemon.once('error', reject);
    daemon.once('close', (code) => {
      reject(new Error(`Daemon exited before becoming ready (code ${code}). stdout: ${stdout} stderr: ${stderr}`));
    });
  });

  await Promise.race([
    ready,
    new Promise<never>((_, reject) => {
      setTimeout(
        () => reject(new Error(`Timed out waiting for daemon readiness. stdout: ${stdout} stderr: ${stderr}`)),
        daemonReadyTimeoutMs
      );
    })
  ]);
}

async function expectDaemonToStayAlive(daemon: ReturnType<typeof spawn>, durationMs: number): Promise<void> {
  await Promise.race([
    new Promise<never>((_, reject) => {
      daemon.once('close', (code) => reject(new Error(`Daemon exited too early with code ${code}`)));
    }),
    new Promise<void>((resolve) => {
      setTimeout(resolve, durationMs);
    })
  ]);
}
