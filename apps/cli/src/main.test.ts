import os from 'node:os';

import type { EvolutionHistoryRecord, ResolvedAgentConfig } from '@miumiu/runtime-core';
import { afterEach, describe, expect, it, vi } from 'vitest';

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

function buildResolvedAgentConfig(overrides: Partial<ResolvedAgentConfig> = {}): ResolvedAgentConfig {
  return {
    activeProfile: 'default',
    initialMessage: 'Configured startup greeting',
    model: 'gpt-5.4',
    provider: 'openai',
    runtimeRoot: '/tmp/miumiu-runtime',
    sessionName: 'configured-session',
    tools: ['read', 'write'],
    ...overrides
  };
}

describe('createProgram', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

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

  });

  it('filters evolution history by exact action type', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 610,
          actionType: 'memory_merged',
          memoryId: 'mem-10',
          detail: {
            kind: 'memory_merged',
            dreamRunId: 'dream-run-21',
            mergedIntoMemoryId: 'mem-11',
            mergedIntoSummary: 'Canonical summary',
            reason: 'merged duplicates',
            matchCategory: 'exact_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['duplicate_summary']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 600,
          actionType: 'dream_started',
          memoryId: null,
          detail: {
            kind: 'dream_started',
            dreamRunId: 'dream-run-21',
            batchSize: 3,
            candidateCount: 1,
            processed: [],
            startedAtTs: 600,
            completedAtTs: null
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history', '--action', 'memory_merged']);

    expect(consoleLog).toHaveBeenCalledWith(
      '610 memory_merged mem-10 run=dream-run-21 -> mem-11 (Canonical summary) [exact_duplicate_merge] merged duplicates'
    );

  });

  it('filters evolution history by exact memory id', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 710,
          actionType: 'candidate_created',
          memoryId: 'mem-20',
          detail: {
            kind: 'candidate_created',
            sourceType: 'conversation',
            content: 'Keep detailed notes.',
            reason: 'foreground mention exceeded threshold'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 700,
          actionType: 'candidate_created',
          memoryId: 'mem-21',
          detail: {
            kind: 'candidate_created',
            sourceType: 'conversation',
            content: 'Prefer concise notes.',
            reason: 'foreground mention exceeded threshold'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history', '--memory-id', 'mem-21']);

    expect(consoleLog).toHaveBeenCalledWith(
      '700 candidate_created mem-21 conversation "Prefer concise notes." reason=foreground mention exceeded threshold'
    );
  });

  it('filters evolution history by dream run id across mixed record kinds', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 820,
          actionType: 'memory_split',
          memoryId: 'mem-31',
          detail: {
            kind: 'memory_split',
            dreamRunId: 'dream-run-30',
            splitMemoryIds: ['mem-31a', 'mem-31b'],
            splitClauses: ['Clause A'],
            retainedClauses: ['Clause B'],
            decision: 'split_partial',
            reason: 'separated concepts'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 810,
          actionType: 'dream_completed',
          memoryId: 'mem-30',
          detail: {
            kind: 'dream_completed',
            dreamRunId: 'dream-run-30',
            batchSize: 4,
            candidateCount: 2,
            processed: ['mem-30'],
            startedAtTs: 800,
            completedAtTs: 810
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 805,
          actionType: 'memory_merged',
          memoryId: 'mem-32',
          detail: {
            kind: 'memory_merged',
            dreamRunId: 'dream-run-31',
            mergedIntoMemoryId: 'mem-33',
            mergedIntoSummary: null,
            reason: 'merged different batch',
            matchCategory: 'near_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['semantic_overlap']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 800,
          actionType: 'candidate_created',
          memoryId: 'mem-34',
          detail: {
            kind: 'candidate_created',
            sourceType: 'conversation',
            content: 'No run id here.',
            reason: 'foreground mention exceeded threshold'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history', '--dream-run-id', 'dream-run-30']);

    expect(consoleLog).toHaveBeenCalledWith(
      [
        '820 memory_split mem-31 run=dream-run-30 split->mem-31a,mem-31b [split_partial] separated concepts',
        '810 dream_completed mem-30 run=dream-run-30 batch=4 candidates=2 processed=mem-30 started=800 completed=810'
      ].join('\n')
    );

  });

  it('excludes merge and split records without a dream run id when filtering by --dream-run-id', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 850,
          actionType: 'memory_merged',
          memoryId: 'mem-35',
          detail: {
            kind: 'memory_merged',
            mergedIntoMemoryId: 'mem-36',
            mergedIntoSummary: 'Canonical summary',
            reason: 'missing optional run id should not match',
            matchCategory: 'exact_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['duplicate_summary']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 840,
          actionType: 'memory_split',
          memoryId: 'mem-37',
          detail: {
            kind: 'memory_split',
            splitMemoryIds: ['mem-37a', 'mem-37b'],
            splitClauses: ['Clause A'],
            retainedClauses: ['Clause B'],
            decision: 'split_partial',
            reason: 'missing optional run id should not match'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 830,
          actionType: 'dream_completed',
          memoryId: 'mem-38',
          detail: {
            kind: 'dream_completed',
            dreamRunId: 'dream-run-32',
            batchSize: 2,
            candidateCount: 1,
            processed: ['mem-38'],
            startedAtTs: 820,
            completedAtTs: 830
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history', '--dream-run-id', 'dream-run-32']);

    expect(consoleLog).toHaveBeenCalledWith(
      '830 dream_completed mem-38 run=dream-run-32 batch=2 candidates=1 processed=mem-38 started=820 completed=830'
    );
  });

  it('applies history filters with AND semantics', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 930,
          actionType: 'memory_merged',
          memoryId: 'mem-40',
          detail: {
            kind: 'memory_merged',
            dreamRunId: 'dream-run-40',
            mergedIntoMemoryId: 'mem-50',
            mergedIntoSummary: null,
            reason: 'matching record',
            matchCategory: 'exact_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['duplicate_summary']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 920,
          actionType: 'memory_merged',
          memoryId: 'mem-40',
          detail: {
            kind: 'memory_merged',
            dreamRunId: 'dream-run-41',
            mergedIntoMemoryId: 'mem-51',
            mergedIntoSummary: null,
            reason: 'wrong run id',
            matchCategory: 'exact_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['duplicate_summary']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 910,
          actionType: 'memory_promoted',
          memoryId: 'mem-40',
          detail: {
            kind: 'memory_promoted',
            dreamRunId: 'dream-run-40',
            reason: 'wrong action type',
            fromTier: 'short',
            toTier: 'middle',
            nextStatus: 'active'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        }),
        buildHistoryRecord({
          createdAtTs: 900,
          actionType: 'memory_merged',
          memoryId: 'mem-41',
          detail: {
            kind: 'memory_merged',
            dreamRunId: 'dream-run-40',
            mergedIntoMemoryId: 'mem-52',
            mergedIntoSummary: null,
            reason: 'wrong memory id',
            matchCategory: 'exact_duplicate_merge',
            sourceNormalizedContent: 'source',
            targetNormalizedContent: 'target',
            reasonCodes: ['duplicate_summary']
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync([
      'node',
      'miumiu',
      'evolution',
      'history',
      '--action',
      'memory_merged',
      '--memory-id',
      'mem-40',
      '--dream-run-id',
      'dream-run-40'
    ]);

    expect(consoleLog).toHaveBeenCalledWith(
      '930 memory_merged mem-40 run=dream-run-40 -> mem-50 [exact_duplicate_merge] matching record'
    );

  });

  it('prints filtered evolution history as JSON when requested', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const matchingRecord = buildHistoryRecord({
      createdAtTs: 1000,
      actionType: 'memory_promoted',
      memoryId: 'mem-60',
      detail: {
        kind: 'memory_promoted',
        dreamRunId: 'dream-run-60',
        reason: 'promoted after review',
        fromTier: 'short',
        toTier: 'middle',
        nextStatus: 'active'
      },
      rawDetailJson: '{"ignored":"because detail is typed"}'
    });
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        matchingRecord,
        buildHistoryRecord({
          createdAtTs: 990,
          actionType: 'memory_promoted',
          memoryId: 'mem-61',
          detail: {
            kind: 'memory_promoted',
            dreamRunId: 'dream-run-61',
            reason: 'different record',
            fromTier: 'short',
            toTier: 'middle',
            nextStatus: 'active'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history', '--memory-id', 'mem-60', '--json']);

    expect(consoleLog).toHaveBeenCalledWith(JSON.stringify([matchingRecord], null, 2));

  });

  it('prints an empty JSON array when JSON history filters match nothing', async () => {
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const consoleLog = vi.spyOn(console, 'log').mockImplementation(() => undefined);
    const program = createProgram({
      launchChatTui,
      readServiceStatus: () => 'stopped',
      readEvolutionHistory: () => [
        buildHistoryRecord({
          createdAtTs: 1100,
          actionType: 'candidate_created',
          memoryId: 'mem-70',
          detail: {
            kind: 'candidate_created',
            sourceType: 'conversation',
            content: 'Still available.',
            reason: 'foreground mention exceeded threshold'
          },
          rawDetailJson: '{"ignored":"because detail is typed"}'
        })
      ]
    });

    await program.parseAsync(['node', 'miumiu', 'evolution', 'history', '--action', 'memory_merged', '--json']);

    expect(consoleLog).toHaveBeenCalledWith('[]');

  });

  it('resolves agent config and constructs the chat launcher during startup for chat invocations', async () => {
    const resolvedAgentConfig = buildResolvedAgentConfig();
    const resolveAgentConfig = vi.fn<() => Promise<ResolvedAgentConfig>>().mockResolvedValue(resolvedAgentConfig);
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const createChatTuiLauncher = vi.fn<() => () => Promise<void>>().mockReturnValue(launchChatTui);
    const createAgentSession = vi.fn();
    class FakeInteractiveMode {
      run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    }
    const parseAsync = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const createProgram = vi.fn().mockReturnValue({
      parseAsync
    });

    vi.resetModules();
    vi.doMock('@miumiu/runtime-core', () => ({
      buildRuntimeProfile: () => ({ pidPath: '/tmp/miumiu.pid' }),
      createChatTuiLauncher,
      resolveAgentConfig,
      readRecentEvolutionHistory: () => []
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));
    vi.doMock('@mariozechner/pi-coding-agent', () => ({
      createAgentSession,
      InteractiveMode: FakeInteractiveMode
    }));
    vi.doMock('./createProgram.js', () => ({
      createProgram
    }));

    const homedirSpy = vi.spyOn(os, 'homedir').mockReturnValue('/Users/tester');
    const cwdSpy = vi.spyOn(process, 'cwd').mockReturnValue('/tmp/project');

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', 'chat'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(resolveAgentConfig).toHaveBeenCalledTimes(1);
      expect(resolveAgentConfig).toHaveBeenCalledWith({
        homeDir: '/Users/tester',
        cwd: '/tmp/project',
        env: process.env
      });
      expect(createChatTuiLauncher).toHaveBeenCalledTimes(1);
      expect(createChatTuiLauncher).toHaveBeenCalledWith(
        expect.objectContaining({
          agentConfig: expect.objectContaining({
            initialMessage: resolvedAgentConfig.initialMessage,
            model: resolvedAgentConfig.model,
            provider: resolvedAgentConfig.provider,
            sessionName: resolvedAgentConfig.sessionName,
            tools: resolvedAgentConfig.tools
          }),
          createAgentSession,
          InteractiveMode: FakeInteractiveMode,
          runtimeDefaults: expect.objectContaining({
            appName: 'miumiu',
            runtimeRoot: resolvedAgentConfig.runtimeRoot
          })
        })
      );
      expect(createProgram).toHaveBeenCalledWith(
        expect.objectContaining({
          launchChatTui: expect.any(Function),
          readEvolutionHistory: expect.any(Function),
          readServiceStatus: expect.any(Function)
        })
      );
      expect(parseAsync).toHaveBeenCalledWith(['node', 'miumiu', 'chat']);
      expect(launchChatTui).not.toHaveBeenCalled();
    } finally {
      homedirSpy.mockRestore();
      cwdSpy.mockRestore();
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      vi.resetModules();
      vi.doUnmock('./createProgram.js');
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
      vi.doUnmock('@mariozechner/pi-coding-agent');
    }
  });

  it('pre-resolves config and executes the constructed chat launcher exactly once during chat startup', async () => {
    const resolvedAgentConfig = buildResolvedAgentConfig();
    const resolveAgentConfig = vi.fn<() => Promise<ResolvedAgentConfig>>().mockResolvedValue(resolvedAgentConfig);
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const createChatTuiLauncher = vi.fn<() => () => Promise<void>>().mockReturnValue(launchChatTui);
    const createAgentSession = vi.fn();
    class FakeInteractiveMode {
      run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    }
    const parseAsync = vi.fn<(argv: string[]) => Promise<void>>().mockImplementation(async () => {
      const [{ launchChatTui: launchChatTuiFromProgram }] = createProgram.mock.calls.at(-1) ?? [];

      await launchChatTuiFromProgram();
    });
    const createProgram = vi.fn().mockReturnValue({
      parseAsync
    });

    vi.resetModules();
    vi.doMock('@miumiu/runtime-core', () => ({
      buildRuntimeProfile: () => ({ pidPath: '/tmp/miumiu.pid' }),
      createChatTuiLauncher,
      resolveAgentConfig,
      readRecentEvolutionHistory: () => []
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));
    vi.doMock('@mariozechner/pi-coding-agent', () => ({
      createAgentSession,
      InteractiveMode: FakeInteractiveMode
    }));
    vi.doMock('./createProgram.js', () => ({
      createProgram
    }));

    const homedirSpy = vi.spyOn(os, 'homedir').mockReturnValue('/Users/tester');
    const cwdSpy = vi.spyOn(process, 'cwd').mockReturnValue('/tmp/project');

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', 'chat'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(resolveAgentConfig).toHaveBeenCalledTimes(1);
      expect(resolveAgentConfig).toHaveBeenCalledWith({
        homeDir: '/Users/tester',
        cwd: '/tmp/project',
        env: process.env
      });
      expect(createChatTuiLauncher).toHaveBeenCalledTimes(1);
      expect(createChatTuiLauncher).toHaveBeenCalledWith(
        expect.objectContaining({
          agentConfig: expect.objectContaining({
            initialMessage: resolvedAgentConfig.initialMessage,
            model: resolvedAgentConfig.model,
            provider: resolvedAgentConfig.provider,
            sessionName: resolvedAgentConfig.sessionName,
            tools: resolvedAgentConfig.tools
          }),
          createAgentSession,
          InteractiveMode: FakeInteractiveMode,
          runtimeDefaults: expect.objectContaining({
            appName: 'miumiu',
            runtimeRoot: resolvedAgentConfig.runtimeRoot
          })
        })
      );
      expect(createProgram).toHaveBeenCalledWith(
        expect.objectContaining({
          launchChatTui: expect.any(Function),
          readEvolutionHistory: expect.any(Function),
          readServiceStatus: expect.any(Function)
        })
      );
      expect(parseAsync).toHaveBeenCalledWith(['node', 'miumiu', 'chat']);
      expect(launchChatTui).toHaveBeenCalledTimes(1);
    } finally {
      homedirSpy.mockRestore();
      cwdSpy.mockRestore();
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      vi.resetModules();
      vi.doUnmock('./createProgram.js');
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
      vi.doUnmock('@mariozechner/pi-coding-agent');
    }
  });

  it('lets --help succeed even when agent config resolution would fail', async () => {
    const resolveAgentConfig = vi.fn<() => Promise<ResolvedAgentConfig>>().mockRejectedValue(new Error('invalid agent config'));
    const createChatTuiLauncher = vi.fn<() => () => Promise<void>>();
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);

    vi.resetModules();
    vi.doMock('@miumiu/runtime-core', () => ({
      buildRuntimeProfile: () => ({ pidPath: '/tmp/miumiu.pid' }),
      createChatTuiLauncher,
      resolveAgentConfig,
      readRecentEvolutionHistory: () => []
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));
    vi.doMock('@mariozechner/pi-coding-agent', () => ({
      createAgentSession: vi.fn(),
      InteractiveMode: class {}
    }));

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', '--help'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(resolveAgentConfig).not.toHaveBeenCalled();
      expect(createChatTuiLauncher).not.toHaveBeenCalled();
      expect(stdoutWrite).toHaveBeenCalled();
      expect(process.exitCode).toBe(0);
    } finally {
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      vi.resetModules();
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
      vi.doUnmock('@mariozechner/pi-coding-agent');
    }
  });

  it('lets chat --help succeed without resolving agent config', async () => {
    const resolveAgentConfig = vi.fn<() => Promise<ResolvedAgentConfig>>().mockRejectedValue(new Error('invalid agent config'));
    const createChatTuiLauncher = vi.fn<() => () => Promise<void>>();
    const stdoutWrite = vi.spyOn(process.stdout, 'write').mockImplementation(() => true);
    const stderrWrite = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);

    vi.resetModules();
    vi.doMock('@miumiu/runtime-core', () => ({
      buildRuntimeProfile: () => ({ pidPath: '/tmp/miumiu.pid' }),
      createChatTuiLauncher,
      resolveAgentConfig,
      readRecentEvolutionHistory: () => []
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));
    vi.doMock('@mariozechner/pi-coding-agent', () => ({
      createAgentSession: vi.fn(),
      InteractiveMode: class {}
    }));

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', 'chat', '--help'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(resolveAgentConfig).not.toHaveBeenCalled();
      expect(createChatTuiLauncher).not.toHaveBeenCalled();
      expect(stdoutWrite).toHaveBeenCalled();
      expect(stderrWrite).not.toHaveBeenCalled();
      expect(process.exitCode).toBe(0);
    } finally {
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      vi.resetModules();
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
      vi.doUnmock('@mariozechner/pi-coding-agent');
    }
  });

  it('lets commander reject invalid chat arguments before agent config resolution starts', async () => {
    const resolveAgentConfig = vi.fn<() => Promise<ResolvedAgentConfig>>().mockRejectedValue(new Error('invalid agent config'));
    const createChatTuiLauncher = vi.fn<() => () => Promise<void>>();
    const stderrWrite = vi.spyOn(process.stderr, 'write').mockImplementation(() => true);

    vi.resetModules();
    vi.doMock('@miumiu/runtime-core', () => ({
      buildRuntimeProfile: () => ({ pidPath: '/tmp/miumiu.pid' }),
      createChatTuiLauncher,
      resolveAgentConfig,
      readRecentEvolutionHistory: () => []
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));
    vi.doMock('@mariozechner/pi-coding-agent', () => ({
      createAgentSession: vi.fn(),
      InteractiveMode: class {}
    }));

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', 'chat', 'unexpected'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(resolveAgentConfig).not.toHaveBeenCalled();
      expect(createChatTuiLauncher).not.toHaveBeenCalled();
      expect(stderrWrite).not.toHaveBeenCalled();
      expect(process.exitCode).toBe(1);
    } finally {
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      vi.resetModules();
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
      vi.doUnmock('@mariozechner/pi-coding-agent');
    }
  });

  it('lets evolution history work even when agent config resolution would reject', async () => {
    const resolveAgentConfig = vi.fn<() => Promise<ResolvedAgentConfig>>().mockRejectedValue(new Error('invalid agent config'));
    const launchChatTui = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    const createChatTuiLauncher = vi.fn<() => () => Promise<void>>().mockReturnValue(launchChatTui);
    const createAgentSession = vi.fn();
    class FakeInteractiveMode {
      run = vi.fn<() => Promise<void>>().mockResolvedValue(undefined);
    }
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
      createChatTuiLauncher,
      resolveAgentConfig,
      readRecentEvolutionHistory: readEvolutionHistory
    }));
    vi.doMock('@miumiu/service', () => ({
      readLiveServiceState: () => null
    }));
    vi.doMock('@mariozechner/pi-coding-agent', () => ({
      createAgentSession,
      InteractiveMode: FakeInteractiveMode
    }));

    const previousArgv = process.argv;
    const previousExitCode = process.exitCode;
    process.argv = ['node', 'miumiu', 'evolution', 'history'];
    process.exitCode = undefined;

    try {
      await import('./main.js');
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(resolveAgentConfig).not.toHaveBeenCalled();
      expect(createChatTuiLauncher).not.toHaveBeenCalled();
      expect(launchChatTui).not.toHaveBeenCalled();
      expect(readEvolutionHistory).toHaveBeenCalledTimes(1);
      expect(readEvolutionHistory).toHaveBeenCalledWith(os.homedir());
      expect(consoleLog).toHaveBeenCalledWith(
        '100 memory_merged mem-1 run=dream-run-14 -> mem-9 [near_duplicate_merge] deduplicated by runtime'
      );
    } finally {
      process.argv = previousArgv;
      process.exitCode = previousExitCode;
      vi.resetModules();
      vi.doUnmock('@miumiu/runtime-core');
      vi.doUnmock('@miumiu/service');
      vi.doUnmock('@mariozechner/pi-coding-agent');
    }
  });
});
