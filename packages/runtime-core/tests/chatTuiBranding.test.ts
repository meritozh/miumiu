import os from 'node:os';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AgentTool } from '@mariozechner/pi-agent-core';
import type { AgentSession } from '@mariozechner/pi-coding-agent';

describe('chatTui branding', () => {
  afterEach(() => {
    vi.resetModules();
    vi.clearAllMocks();
  });

  it('uses miumiu runtime defaults including the footer hint seam', async () => {
    const session = {} as AgentSession;
    const createAgentSession = vi
      .fn<() => Promise<{ session: AgentSession }>>()
      .mockResolvedValue({ session });
    const run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const interactiveModeCalls: Array<{
      session: AgentSession;
      options?: { initialMessage?: string };
    }> = [];

    vi.doMock('@mariozechner/pi-coding-agent', async () => {
      const actual = await vi.importActual<typeof import('@mariozechner/pi-coding-agent')>(
        '@mariozechner/pi-coding-agent'
      );

      return {
        ...actual,
        createAgentSession,
        InteractiveMode: class FakeInteractiveMode {
          run = run;

          constructor(receivedSession: AgentSession, options?: { initialMessage?: string }) {
            interactiveModeCalls.push({ session: receivedSession, options });
          }
        }
      };
    });

    const { defaultChatTuiRuntimeDefaults, launchChatTui } = await import('../src/chatTui.js');
    const { buildRuntimeProfile } = await import('../src/runtimeProfile.js');

    expect(defaultChatTuiRuntimeDefaults).toEqual({
      appName: 'miumiu',
      runtimeRoot: buildRuntimeProfile(os.homedir()).runtimeRoot,
      initialMessage: undefined,
      footerHint: 'Memory audit coming soon'
    });

    await launchChatTui();

    expect(createAgentSession).toHaveBeenCalledWith({
      agentDir: buildRuntimeProfile(os.homedir()).runtimeRoot,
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

  it('passes the configured session name and initial message through the launcher seam while keeping runtime defaults', async () => {
    const session = {} as AgentSession;
    const resolvedTools = [{}] as AgentTool<any>[];
    const createAgentSession = vi
      .fn<() => Promise<{ session: AgentSession }>>()
      .mockResolvedValue({ session });
    const resolveConfiguredTools = vi.fn<(toolNames: string[]) => AgentTool<any>[]>().mockReturnValue(resolvedTools);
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

    const { createChatTuiLauncher } = await import('../src/chatTui.js');
    const { defaultChatTuiRuntimeDefaults } = await import('../src/chatTui.js');

    const launchChatTui = createChatTuiLauncher({
      agentConfig: {
        initialMessage: 'Audit this memory state',
        sessionName: 'memory-audit',
        tools: ['read']
      },
      createAgentSession,
      InteractiveMode: FakeInteractiveMode,
      resolveConfiguredTools,
      runtimeDefaults: {
        appName: 'miumiu',
        runtimeRoot: '/tmp/miumiu-runtime',
        initialMessage: 'Default runtime greeting',
        footerHint: 'Memory audit coming soon'
      }
    });

    await launchChatTui();

    expect(defaultChatTuiRuntimeDefaults).toMatchObject({
      appName: 'miumiu',
      footerHint: 'Memory audit coming soon'
    });
    expect(resolveConfiguredTools).toHaveBeenCalledWith(['read']);
    expect(createAgentSession).toHaveBeenCalledWith({
      agentDir: '/tmp/miumiu-runtime',
      cwd: process.cwd(),
      sessionName: 'memory-audit',
      tools: resolvedTools
    });
    expect(interactiveModeCalls).toEqual([
      {
        session,
        options: { initialMessage: 'Audit this memory state' }
      }
    ]);
    expect(run).toHaveBeenCalledTimes(1);
  });

  it('keeps configured fields while unconfigured launcher fields fall back to runtime defaults', async () => {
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

    const { createChatTuiLauncher } = await import('../src/chatTui.js');

    const launchChatTui = createChatTuiLauncher({
      agentConfig: {
        sessionName: 'memory-audit'
      },
      createAgentSession,
      InteractiveMode: FakeInteractiveMode,
      runtimeDefaults: {
        appName: 'miumiu',
        runtimeRoot: '/tmp/miumiu-runtime',
        initialMessage: 'Default runtime greeting',
        footerHint: 'Memory audit coming soon'
      }
    });

    await launchChatTui();

    expect(createAgentSession).toHaveBeenCalledWith({
      agentDir: '/tmp/miumiu-runtime',
      cwd: process.cwd(),
      sessionName: 'memory-audit',
      tools: []
    });
    expect(interactiveModeCalls).toEqual([
      {
        session,
        options: { initialMessage: 'Default runtime greeting' }
      }
    ]);
    expect(run).toHaveBeenCalledTimes(1);
  });
});
