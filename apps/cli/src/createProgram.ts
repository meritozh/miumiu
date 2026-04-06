import { Command } from 'commander';
import type { EvolutionHistoryRecord } from '@miumiu/runtime-core';

export interface CreateProgramDeps {
  launchChatTui: () => Promise<void>;
  readServiceStatus: () => 'running' | 'stopped';
  readEvolutionHistory: () => EvolutionHistoryRecord[];
}

interface HistoryCommandOptions {
  action?: string;
  memoryId?: string;
  dreamRunId?: string;
  json?: boolean;
}

export function createProgram({ launchChatTui, readServiceStatus, readEvolutionHistory }: CreateProgramDeps): Command {
  const program = new Command();

  program.name('miumiu');
  program.configureOutput({
    writeErr: () => {
      // The main entrypoint catches Commander errors and renders them.
      // Suppress the library-level stderr write here to avoid duplicate noise.
    }
  });
  program.exitOverride();

  program
    .command('chat')
    .description('Enter the interactive miumiu chat TUI')
    .allowExcessArguments(false)
    .action(async () => {
      await launchChatTui();
    });

  program
    .command('evolution')
    .description('Inspect memory evolution activity')
    .command('history')
    .description('Show the latest evolution actions')
    .option('--action <type>')
    .option('--memory-id <id>')
    .option('--dream-run-id <id>')
    .option('--json')
    .action((options: HistoryCommandOptions) => {
      const history = readEvolutionHistory();
      const filteredHistory = history.filter((record) => matchesHistoryFilters(record, options));

      if (options.json) {
        console.log(JSON.stringify(filteredHistory, null, 2));

        return;
      }

      console.log(
        filteredHistory.length > 0
          ? filteredHistory.map(formatEvolutionHistoryRecord).join('\n')
          : 'No evolution history recorded yet.'
      );
    });

  program
    .command('service')
    .description('Manage the daemon service')
    .command('status')
    .description('Show the daemon service status')
    .action(() => {
      console.log(readServiceStatus());
    });

  return program;
}

function formatEvolutionHistoryRecord(record: EvolutionHistoryRecord): string {
  return `${record.createdAtTs} ${record.actionType} ${record.memoryId ?? '-'} ${formatEvolutionHistoryDetail(record)}`;
}

function matchesHistoryFilters(record: EvolutionHistoryRecord, options: HistoryCommandOptions): boolean {
  if (options.action !== undefined && record.actionType !== options.action) {
    return false;
  }

  if (options.memoryId !== undefined && record.memoryId !== options.memoryId) {
    return false;
  }

  if (options.dreamRunId !== undefined && getDetailDreamRunId(record) !== options.dreamRunId) {
    return false;
  }

  return true;
}

function getDetailDreamRunId(record: EvolutionHistoryRecord): string | null {
  switch (record.detail.kind) {
    case 'dream_started':
    case 'dream_completed':
    case 'dream_failed':
    case 'dream_cancelled':
    case 'memory_promoted':
    case 'memory_downgraded':
    case 'memory_conflicted':
    case 'memory_pruned':
    case 'memory_superseded':
      return record.detail.dreamRunId;
    case 'memory_merged':
    case 'memory_split':
      return record.detail.dreamRunId ?? null;
    case 'candidate_created':
    case 'foreground_failed':
    case 'unknown_detail':
      return null;
  }
}

function formatEvolutionHistoryDetail(record: EvolutionHistoryRecord): string {
  switch (record.detail.kind) {
    case 'candidate_created':
      return `${record.detail.sourceType} "${record.detail.content}"${record.detail.reason ? ` reason=${record.detail.reason}` : ''}`;
    case 'foreground_failed':
      return `${record.detail.sourceType} error=${record.detail.message} content="${record.detail.content}"`;
    case 'dream_started':
    case 'dream_completed':
    case 'dream_failed':
    case 'dream_cancelled':
      return `run=${record.detail.dreamRunId} batch=${record.detail.batchSize} candidates=${record.detail.candidateCount} processed=${formatProcessed(record.detail.processed)} started=${record.detail.startedAtTs} completed=${record.detail.completedAtTs ?? '-'}`;
    case 'memory_promoted':
    case 'memory_downgraded':
    case 'memory_conflicted':
    case 'memory_pruned':
      return `run=${record.detail.dreamRunId} ${record.detail.fromTier ?? '-'}->${record.detail.toTier ?? '-'} status=${record.detail.nextStatus ?? '-'} ${record.detail.reason}`;
    case 'memory_superseded': {
      const supersededBySummary = record.detail.supersededBySummary?.trim();
      const formattedSummary = supersededBySummary ? ` (${supersededBySummary})` : '';

      return `run=${record.detail.dreamRunId} -> ${record.detail.supersededByMemoryId}${formattedSummary} ${record.detail.reason}`;
    }
    case 'memory_merged': {
      const mergedIntoSummary = record.detail.mergedIntoSummary?.trim();
      const formattedSummary = mergedIntoSummary ? ` (${mergedIntoSummary})` : '';
      const dreamRunPrefix = record.detail.dreamRunId ? `run=${record.detail.dreamRunId} ` : '';

      return `${dreamRunPrefix}-> ${record.detail.mergedIntoMemoryId}${formattedSummary} [${record.detail.matchCategory}] ${record.detail.reason}`;
    }
    case 'memory_split':
      return `${record.detail.dreamRunId ? `run=${record.detail.dreamRunId} ` : ''}split->${record.detail.splitMemoryIds.join(',')} [${record.detail.decision}] ${record.detail.reason}`;
    case 'unknown_detail':
      return record.rawDetailJson;
  }
}

function formatProcessed(processed: string[]): string {
  return processed.length > 0 ? processed.join(',') : '-';
}
