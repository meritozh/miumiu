export type CliCommand =
  | "chat"
  | "service"
  | "evolution"
  | "config"
  | "help";

export interface ParsedCliArgs {
  command: CliCommand;
  subcommand: string | null;
  flags: Record<string, string>;
  positional: string[];
}

const VALID_COMMANDS: CliCommand[] = [
  "chat",
  "service",
  "evolution",
  "config",
  "help",
];

export function parseCliArgs(args: string[]): ParsedCliArgs {
  if (args.length === 0 || args[0] === "--help" || args[0] === "-h") {
    return { command: "help", subcommand: null, flags: {}, positional: [] };
  }

  const first = args[0]!;
  if (!VALID_COMMANDS.includes(first as CliCommand)) {
    return { command: "help", subcommand: null, flags: {}, positional: [] };
  }

  const command = first as CliCommand;
  const rest = args.slice(1);

  let subcommand: string | null = null;
  const flags: Record<string, string> = {};
  const positional: string[] = [];

  let i = 0;
  // Check if next arg is a subcommand (not a flag)
  if (rest.length > 0 && !rest[0]!.startsWith("-")) {
    subcommand = rest[0]!;
    i = 1;
  }

  // Parse remaining as flags or positional
  while (i < rest.length) {
    const arg = rest[i]!;
    if (arg.startsWith("--")) {
      const key = arg.slice(2);
      const next = rest[i + 1];
      if (next && !next.startsWith("-")) {
        flags[key] = next;
        i += 2;
      } else {
        flags[key] = "true";
        i += 1;
      }
    } else if (arg.startsWith("-")) {
      flags[arg.slice(1)] = "true";
      i += 1;
    } else {
      positional.push(arg);
      i += 1;
    }
  }

  return { command, subcommand, flags, positional };
}

export function formatHelp(): string {
  return `MiuMiu v4 — Personal AI Agent

Usage: miumiu <command> [subcommand] [options]

Commands:
  chat                       Launch interactive chat mode
  service status|start|stop  Manage the background daemon
  evolution history          Inspect memory evolution actions
  config                     View/edit configuration
  help                       Show this help message

Options:
  --help, -h                 Show help
  --port <number>            Override HTTP port (default: 3141)
`;
}
