import { afterEach, describe, expect, it, vi } from 'vitest';
import type { AgentTool } from '@mariozechner/pi-agent-core';
import type { AgentSession } from '@mariozechner/pi-coding-agent';
import { bashTool, readTool } from '@mariozechner/pi-coding-agent';
import type { Model } from '@mariozechner/pi-ai';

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

  it('passes resolved config session fields through to createAgentSession', async () => {
    const session = {} as AgentSession;
    const resolvedModel = {} as Model<any>;
    const resolvedTools = [{}, {}] as AgentTool<any>[];
    const createAgentSession = vi
      .fn<() => Promise<{ session: AgentSession }>>()
      .mockResolvedValue({ session });
    const resolveConfiguredModel = vi.fn<(provider: string, model: string) => Model<any>>().mockReturnValue(resolvedModel);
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

    const agentConfig = {
      initialMessage: 'Audit this memory state',
      model: 'claude-opus-4-5',
      provider: 'anthropic',
      runtimeRoot: '/tmp/configured-runtime',
      sessionName: 'memory-audit',
      tools: ['read', 'bash']
    } as NonNullable<Parameters<typeof createChatTuiLauncher>[0]['agentConfig']> & {
      runtimeRoot: string;
    };

    const launchChatTui = createChatTuiLauncher({
      agentConfig,
      createAgentSession,
      InteractiveMode: FakeInteractiveMode,
      resolveConfiguredModel,
      resolveConfiguredTools,
      runtimeDefaults: {
        appName: 'miumiu',
        runtimeRoot: '/tmp/miumiu-runtime',
        initialMessage: 'Hello from miumiu'
      }
    });

    await launchChatTui();

    expect(resolveConfiguredModel).toHaveBeenCalledWith('anthropic', 'claude-opus-4-5');
    expect(resolveConfiguredTools).toHaveBeenCalledWith(['read', 'bash']);
    expect(createAgentSession).toHaveBeenCalledWith({
      agentDir: '/tmp/miumiu-runtime',
      cwd: process.cwd(),
      model: resolvedModel,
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

  it('uses the production model and tool resolvers when config provides provider, model, and tool names', async () => {
    const session = {} as AgentSession;
    const resolvedModel = { id: 'resolved-production-model' } as Model<any>;
    const createAgentSession = vi
      .fn<() => Promise<{ session: AgentSession }>>()
      .mockResolvedValue({ session });
    const getModel = vi.fn<(provider: string, model: string) => Model<any>>().mockReturnValue(resolvedModel);
    const run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const interactiveModeCalls: Array<{
      session: AgentSession;
      options?: { initialMessage?: string };
    }> = [];

    vi.doMock('@mariozechner/pi-ai', async () => {
      const actual = await vi.importActual<typeof import('@mariozechner/pi-ai')>('@mariozechner/pi-ai');

      return {
        ...actual,
        getModel
      };
    });

    const { createChatTuiLauncher: createProductionBackedLauncher } = await import('../src/chatTui.js');

    class FakeInteractiveMode {
      run = run;

      constructor(receivedSession: AgentSession, options?: { initialMessage?: string }) {
        interactiveModeCalls.push({ session: receivedSession, options });
      }
    }

    const launchChatTui = createProductionBackedLauncher({
      agentConfig: {
        initialMessage: 'Configured greeting',
        model: 'claude-opus-4-5',
        provider: 'anthropic',
        sessionName: 'memory-audit',
        tools: ['read', 'bash']
      },
      createAgentSession,
      InteractiveMode: FakeInteractiveMode,
      runtimeDefaults: {
        appName: 'miumiu',
        runtimeRoot: '/tmp/miumiu-runtime',
        initialMessage: 'Default greeting'
      }
    });

    await launchChatTui();

    expect(getModel).toHaveBeenCalledWith('anthropic', 'claude-opus-4-5');
    expect(createAgentSession).toHaveBeenCalledWith({
      agentDir: '/tmp/miumiu-runtime',
      cwd: process.cwd(),
      model: resolvedModel,
      sessionName: 'memory-audit',
      tools: [readTool, bashTool]
    });
    expect(interactiveModeCalls).toEqual([
      {
        session,
        options: { initialMessage: 'Configured greeting' }
      }
    ]);
    expect(run).toHaveBeenCalledTimes(1);
  });

  it('throws a supported-tools error when production tool resolution receives an unknown tool name', async () => {
    const session = {} as AgentSession;
    const createAgentSession = vi
      .fn<() => Promise<{ session: AgentSession }>>()
      .mockResolvedValue({ session });
    const run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);

    const { createChatTuiLauncher: createProductionBackedLauncher } = await import('../src/chatTui.js');

    class FakeInteractiveMode {
      run = run;
    }

    const launchChatTui = createProductionBackedLauncher({
      agentConfig: {
        sessionName: 'memory-audit',
        tools: ['read', 'unsupported-tool']
      },
      createAgentSession,
      InteractiveMode: FakeInteractiveMode,
      runtimeDefaults: {
        appName: 'miumiu',
        runtimeRoot: '/tmp/miumiu-runtime',
        initialMessage: 'Default greeting'
      }
    });

    await expect(launchChatTui()).rejects.toThrow(
      'Unknown miumiu agent tool "unsupported-tool". Supported tools: bash, edit, find, grep, ls, read, write'
    );
    expect(createAgentSession).not.toHaveBeenCalled();
    expect(run).not.toHaveBeenCalled();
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
