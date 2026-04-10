import {
  bootstrapDirectories,
  getDefaultRoot,
  resolveRuntimePaths,
  type RuntimePaths,
} from "./memory/mod.ts";
import { formatHelp, parseCliArgs } from "./transport/mod.ts";

const VERSION = "0.1.0";

function cmdHelp(): number {
  console.log(formatHelp());
  return 0;
}

function cmdVersion(): number {
  console.log(`miumiu ${VERSION}`);
  return 0;
}

function cmdConfig(paths: RuntimePaths): number {
  console.log(`Config path: ${paths.config}`);
  try {
    const content = Deno.readTextFileSync(paths.config);
    console.log(content);
  } catch {
    console.log("(no config file yet — will be created on first run)");
  }
  return 0;
}

function cmdChat(): number {
  console.log("Chat mode is not yet wired to the runtime.");
  console.log("The memory, LLM router, and tool registry are ready,");
  console.log("but the interactive chat loop needs integration work.");
  return 1;
}

function cmdService(subcommand: string | null): number {
  switch (subcommand) {
    case "status":
      console.log("Service status: not implemented");
      return 0;
    case "start":
      console.log("Service start: not implemented");
      return 0;
    case "stop":
      console.log("Service stop: not implemented");
      return 0;
    default:
      console.error(`Unknown service subcommand: ${subcommand ?? "(none)"}`);
      return 1;
  }
}

function cmdEvolution(subcommand: string | null): number {
  if (subcommand === "history") {
    console.log("Evolution history: not yet wired to the memory store");
    return 0;
  }
  console.error(`Unknown evolution subcommand: ${subcommand ?? "(none)"}`);
  return 1;
}

function main(): number {
  // Handle --version / -v before parsing (parser doesn't recognize leading flags)
  if (Deno.args.includes("--version") || Deno.args.includes("-v")) {
    return cmdVersion();
  }

  const args = parseCliArgs(Deno.args);

  // Bootstrap ~/.miumiu directory structure on every invocation
  const root = Deno.env.get("MIUMIU_ROOT") ?? getDefaultRoot();
  const paths = resolveRuntimePaths(root);
  try {
    bootstrapDirectories(paths);
  } catch (err) {
    console.error(
      `Failed to bootstrap directories at ${root}: ${
        err instanceof Error ? err.message : String(err)
      }`,
    );
    return 1;
  }

  switch (args.command) {
    case "help":
      return cmdHelp();
    case "config":
      return cmdConfig(paths);
    case "chat":
      return cmdChat();
    case "service":
      return cmdService(args.subcommand);
    case "evolution":
      return cmdEvolution(args.subcommand);
    default:
      return cmdHelp();
  }
}

Deno.exit(main());
