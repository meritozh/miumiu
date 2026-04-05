import { Command } from 'commander';

export interface CreateProgramDeps {
  launchChatTui: () => Promise<void>;
  readServiceStatus: () => 'running' | 'stopped';
  readEvolutionHistory: () => string[];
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
    .action(() => {
      const history = readEvolutionHistory();

      console.log(history.length > 0 ? history.join('\n') : 'No evolution history recorded yet.');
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
