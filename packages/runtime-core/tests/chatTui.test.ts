import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AgentSession } from '@mariozechner/pi-coding-agent';

import { createChatTuiLauncher } from '../src/chatTui.js';

describe('createChatTuiLauncher', () => {
  afterEach(() => {
    vi.resetModules();
    vi.clearAllMocks();
  });

  it('creates a pi-mono session and runs InteractiveMode with the default initial message', async () => {
    const session = {} as AgentSession;
    const createAgentSession = vi
      .fn<() => Promise<{ session: AgentSession }>>()
      .mockResolvedValue({ session });
    const run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const interactiveModeCalls: Array<{
      session: AgentSession;
      options?: { initialMessage?: string };
    }> = [];

    class FakeInteractiveMode {
      run = run;

      constructor(receivedSession: AgentSession, options?: { initialMessage?: string }) {
        interactiveModeCalls.push({ session: receivedSession, options });
      }
    }

    const launchChatTui = createChatTuiLauncher({
      createAgentSession,
      InteractiveMode: FakeInteractiveMode,
      runtimeDefaults: {
        appName: 'miumiu',
        runtimeRoot: '/tmp/miumiu-runtime',
        initialMessage: 'Hello from miumiu'
      }
    });

    await launchChatTui();

    expect(createAgentSession).toHaveBeenCalledWith({
      agentDir: '/tmp/miumiu-runtime',
      cwd: process.cwd(),
      sessionName: 'miumiu',
      tools: []
    });
    expect(interactiveModeCalls).toEqual([
      {
        session,
        options: { initialMessage: 'Hello from miumiu' }
      }
    ]);
    expect(run).toHaveBeenCalledTimes(1);
  });

  it('wires launchChatTui through pi-mono createAgentSession by default', async () => {
    const session = {} as AgentSession;
    const createAgentSession = vi
      .fn<() => Promise<{ session: AgentSession }>>()
      .mockResolvedValue({ session });
    const run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const interactiveModeCalls: Array<{
      session: AgentSession;
      options?: { initialMessage?: string };
    }> = [];

    vi.doMock('@mariozechner/pi-coding-agent', () => ({
      createAgentSession,
      InteractiveMode: class FakeInteractiveMode {
        run = run;

        constructor(receivedSession: AgentSession, options?: { initialMessage?: string }) {
          interactiveModeCalls.push({ session: receivedSession, options });
        }
      }
    }));

    vi.doMock('../src/runtimeProfile.js', () => ({
      buildRuntimeProfile: vi.fn(() => ({
        productName: 'miumiu' as const,
        runtimeRoot: '/tmp/pi-mono-runtime',
        sqlitePath: '/tmp/pi-mono-runtime/state/memory.db',
        pidPath: '/tmp/pi-mono-runtime/run/miumiu.pid',
        auditPath: '/tmp/pi-mono-runtime/state/memory-audit.jsonl'
      }))
    }));

    const { launchChatTui } = await import('../src/chatTui.js');

    await launchChatTui();

    expect(createAgentSession).toHaveBeenCalledWith({
      agentDir: '/tmp/pi-mono-runtime',
      cwd: process.cwd(),
      sessionName: 'miumiu',
      tools: []
    });
    expect(interactiveModeCalls).toEqual([
      {
        session,
        options: { initialMessage: undefined }
      }
    ]);
    expect(run).toHaveBeenCalledTimes(1);
  });
});
