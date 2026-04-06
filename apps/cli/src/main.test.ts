import os from 'node:os';

import type { EvolutionHistoryRecord } from '@miumiu/runtime-core';
import { describe, expect, it, vi } from 'vitest';

import { createProgram } from './createProgram.js';

function buildHistoryRecord(overrides: Partial<EvolutionHistoryRecord> = {}): EvolutionHistoryRecord {
  return {
    createdAtTs: 100,
    actionType: 'candidate_created',
    memoryId: 'mem-1',
    detail: {
      kind: 'candidate_created',
      sourceType: 'conversation',
      content: 'Candidate 1',
      reason: 'foreground mention exceeded threshold'
    },
    rawDetailJson: '{"sourceType":"conversation","content":"Candidate 1","reason":"foreground mention exceeded threshold"}',
    ...overrides
  };
}

describe('createProgram', () => {
  it('launches the chat TUI once when the interactive chat command is invoked', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => []
    });

    await program.parseAsync(['node', 'miumiu', 'chat']);

    expect(launchChatTui).toHaveBeenCalledTimes(1);
  });

  it('rejects one-shot prompt arguments for interactive chat', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => []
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
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => []
    });
    const chatCommand = program.commands.find((command) => command.name() === 'chat');

    expect(chatCommand).toBeDefined();
    expect(chatCommand?.helpInformation()).toContain('Enter the interactive miumiu chat TUI');
    expect(chatCommand?.helpInformation()).not.toContain('<input');

    expect(launchChatTui).not.toHaveBeenCalled();
  });

  it('prints the latest evolution actions through the history command', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 200,
          actionType: 'memory_merged',
          memoryId: 'mem-2',
          detail: {
            kind: 'memory_merged',
            dreamRunId: 'dream-run-9',
            mergedIntoMemoryId: 'mem-9',
            mergedIntoSummary: 'Canonical profile',
            reason: 'batch finished',
            matchCategory: 'exact_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['duplicate_summary']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 100,
          actionType: 'custom_action',
          memoryId: null,
          detail: {
            kind: 'unknown_detail',
            reason: 'unsupported_action'
          },
          rawDetailJson: '{"reason":"collect more evidence before mutation"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history']);

    expect(consoleLog).toHaveBeenCalledWith(
      [
        '200 memory_merged mem-2 run=dream-run-9 -> mem-9 (Canonical profile) [exact_duplicate_merge] batch finished',
        '100 custom_action - {"reason":"collect more evidence before mutation"}'
      ].join('\n')
    );

    consoleLog.mockRestore();
  });

  it('omits merge summary parentheses when the merge summary is blank after trimming', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 250,
          actionType: 'memory_merged',
          memoryId: 'mem-3',
          detail: {
            kind: 'memory_merged',
            dreamRunId: 'dream-run-10',
            mergedIntoMemoryId: 'mem-10',
            mergedIntoSummary: '   ',
            reason: 'merged after review',
            matchCategory: 'near_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['subset_alignment']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history']);

    expect(consoleLog).toHaveBeenCalledWith('250 memory_merged mem-3 run=dream-run-10 -> mem-10 [near_duplicate_merge] merged after review');

    consoleLog.mockRestore();
  });

  it('formats candidate_created records in evolution history output', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 300,
          actionType: 'candidate_created',
          memoryId: 'mem-4',
          detail: {
            kind: 'candidate_created',
            sourceType: 'conversation',
            content: 'The user prefers concise updates.',
            reason: 'foreground mention exceeded threshold'
          },
          rawDetailJson: '{"sourceType":"conversation","content":"The user prefers concise updates.","reason":"foreground mention exceeded threshold"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history']);

    expect(consoleLog).toHaveBeenCalledWith(
      '300 candidate_created mem-4 conversation "The user prefers concise updates." reason=foreground mention exceeded threshold'
    );

    consoleLog.mockRestore();
  });

  it('formats dream lifecycle records in evolution history output', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 400,
          actionType: 'dream_completed',
          memoryId: 'mem-5',
          detail: {
            kind: 'dream_completed',
            dreamRunId: 'dream-run-11',
            batchSize: 12,
            candidateCount: 4,
            processed: ['mem-1', 'mem-2', 'mem-5'],
            startedAtTs: 390,
            completedAtTs: 400
          },
          rawDetailJson: '{"dreamRunId":"dream-run-11","batchSize":12,"candidateCount":4,"processed":["mem-1","mem-2","mem-5"],"startedAtTs":390,"completedAtTs":400}'
        }),
        buildHistoryRecord({
          createdAtTs: 350,
          actionType: 'dream_started',
          memoryId: null,
          detail: {
            kind: 'dream_started',
            dreamRunId: 'dream-run-12',
            batchSize: 5,
            candidateCount: 2,
            processed: [],
            startedAtTs: 350,
            completedAtTs: null
          },
          rawDetailJson: '{"dreamRunId":"dream-run-12","batchSize":5,"candidateCount":2,"processed":[],"startedAtTs":350,"completedAtTs":null}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history']);

    expect(consoleLog).toHaveBeenCalledWith(
      [
        '400 dream_completed mem-5 run=dream-run-11 batch=12 candidates=4 processed=mem-1,mem-2,mem-5 started=390 completed=400',
        '350 dream_started - run=dream-run-12 batch=5 candidates=2 processed=- started=350 completed=-'
      ].join('\n')
    );

    consoleLog.mockRestore();
  });

  it('formats dream mutation, superseded, and memory_split records in evolution history output', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 520,
          actionType: 'memory_promoted',
          memoryId: 'mem-7',
          detail: {
            kind: 'memory_promoted',
            dreamRunId: 'dream-run-13',
            reason: 'dream confirmed durable usefulness',
            fromTier: 'short',
            toTier: 'middle',
            nextStatus: 'active'
          },
          rawDetailJson: '{"dreamRunId":"dream-run-13","reason":"dream confirmed durable usefulness","fromTier":"short","toTier":"middle","nextStatus":"active"}'
        }),
        buildHistoryRecord({
          createdAtTs: 510,
          actionType: 'memory_superseded',
          memoryId: 'mem-6',
          detail: {
            kind: 'memory_superseded',
            dreamRunId: 'dream-run-13',
            supersededByMemoryId: 'mem-9',
            supersededBySummary: 'Canonical profile',
            reason: 'dream found a higher fidelity replacement'
          },
          rawDetailJson: '{"dreamRunId":"dream-run-13","supersededByMemoryId":"mem-9","supersededBySummary":"Canonical profile","reason":"dream found a higher fidelity replacement"}'
        }),
        buildHistoryRecord({
          createdAtTs: 500,
          actionType: 'memory_split',
          memoryId: 'mem-6',
          detail: {
            kind: 'memory_split',
            dreamRunId: 'dream-run-13',
            splitMemoryIds: ['mem-6a', 'mem-6b'],
            splitClauses: ['prefers concise summaries', 'prefers bullet updates'],
            retainedClauses: ['keeps historical context'],
            decision: 'split_partial',
            reason: 'separated unrelated concepts'
          },
          rawDetailJson: '{"decision":"split_partial"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history']);

    expect(consoleLog).toHaveBeenCalledWith(
      [
        '520 memory_promoted mem-7 run=dream-run-13 short->middle status=active dream confirmed durable usefulness',
        '510 memory_superseded mem-6 run=dream-run-13 -> mem-9 (Canonical profile) dream found a higher fidelity replacement',
        '500 memory_split mem-6 run=dream-run-13 split->mem-6a,mem-6b [split_partial] separated unrelated concepts'
      ].join('\n')
    );

    consoleLog.mockRestore();
  });

  it('prints a friendly empty state when no evolution history exists', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => []
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history']);

    expect(consoleLog).toHaveBeenCalledWith('No evolution history recorded yet.');

    consoleLog.mockRestore();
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

  it('wires the main entrypoint to runtime-core evolution history reader', async () => {
    const readEvolutionHistory = vi.fn<() => EvolutionHistoryRecord[]>().mockReturnValue([
      buildHistoryRecord({
        createdAtTs: 100,
        actionType: 'memory_merged',
        memoryId: 'mem-1',
        detail: {
          kind: 'memory_merged',
          dreamRunId: 'dream-run-14',
          mergedIntoMemoryId: 'mem-9',
          mergedIntoSummary: null,
          reason: 'deduplicated by runtime',
          matchCategory: 'near_duplicate_merge',
          sourceNormalizedContent: 'source',
          targetNormalizedContent: 'target',
          reasonCodes: ['semantic_overlap']
        },
        rawDetailJson: '{"reason":"deduplicated by runtime"}'
      })
    ]);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);

    vi.resetModules();
    vi.doMock('@miumiu/runtime-core', () => ({
      buildRuntimeProfile: () => ({ pidPath: '/tmp/miumiu.pid' }),
      launchChatTui: vi.fn<() => Promise<void>>().mockResolvedValue(undefined),
      readRecentEvolutionHistory: readEvolutionHistory
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', 'evolution', 'history'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(readEvolutionHistory).toHaveBeenCalledTimes(1);
      expect(readEvolutionHistory).toHaveBeenCalledWith(os.homedir());
      expect(consoleLog).toHaveBeenCalledWith(
        '100 memory_merged mem-1 run=dream-run-14 -> mem-9 [near_duplicate_merge] deduplicated by runtime'
      );
    } finally {
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      consoleLog.mockRestore();
      vi.resetModules();
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
    }
  });
});
