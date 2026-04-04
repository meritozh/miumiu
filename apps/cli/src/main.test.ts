import { describe, expect, it, vi } from 'vitest';

import { createProgram } from './createProgram.js';

describe('createProgram', () => {
  it('launches the chat TUI once when the interactive chat command is invoked', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped'
    });

    await program.parseAsync(['node', 'miumiu', 'chat']);

    expect(launchChatTui).toHaveBeenCalledTimes(1);
  });

  it('rejects one-shot prompt arguments for interactive chat', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped'
    });
    const stderrWrite = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);

    await expect(program.parseAsync(['node', 'miumiu', 'chat', 'hello'])).rejects.toMatchObject({
      code: 'commander.excessArguments',
      exitCode: 1
    });

    expect(launchChatTui).not.toHaveBeenCalled();
    expect(stderrWrite).not.toHaveBeenCalled();

    stderrWrite.mockRestore();
  });

  it('describes chat as an interactive-only TUI command with no input arguments', () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped'
    });
    const chatCommand = program.commands.find((command) => command.name() === 'chat');

    expect(chatCommand).toBeDefined();
    expect(chatCommand?.helpInformation()).toContain('Enter the interactive miumiu chat TUI');
    expect(chatCommand?.helpInformation()).not.toContain('<input');

    expect(launchChatTui).not.toHaveBeenCalled();
  });

  it('wires the main entrypoint to runtime-core launchChatTui', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);

    vi.resetModules();
    vi.doMock('@miumiu/runtime-core', () => ({
      buildRuntimeProfile: () => ({ pidPath: '/tmp/miumiu.pid' }),
      launchChatTui
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', 'chat'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(launchChatTui).toHaveBeenCalledTimes(1);
    } finally {
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      vi.resetModules();
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
    }
  });
});
