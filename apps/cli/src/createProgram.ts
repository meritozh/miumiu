import { Command } from 'commander';

export interface CreateProgramDeps {
  launchChatTui: () => Promise<void>;
  readServiceStatus: () => 'running' | 'stopped';
}

export function createProgram({ launchChatTui, readServiceStatus }: CreateProgramDeps): Command {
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
    .command('service')
    .description('Manage the daemon service')
    .command('status')
    .description('Show the daemon service status')
    .action(() => {
      console.log(readServiceStatus());
    });

  return program;
}
