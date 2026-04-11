import { TextLineStream } from "@std/streams";
import {
  ConfigError,
  startChatRuntime,
  StubConfigWrittenError,
} from "./runtime/mod.ts";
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

async function* stdinLines(): AsyncIterable<string> {
  const lines = Deno.stdin.readable
    .pipeThrough(new TextDecoderStream())
    .pipeThrough(new TextLineStream());
  for await (const line of lines) {
    yield line;
  }
}

const textEncoder = new TextEncoder();
function writeStdout(s: string): void {
  Deno.stdout.writeSync(textEncoder.encode(s));
}

async function cmdChat(paths: RuntimePaths): Promise<number> {
  let runtime;
  try {
    runtime = startChatRuntime(paths);
  } catch (err) {
    if (err instanceof StubConfigWrittenError) {
      console.error(err.message);
      return 2;
    }
    if (err instanceof ConfigError) {
      console.error(err.message);
      return 1;
    }
    console.error(
      `failed to start chat runtime: ${
        err instanceof Error ? err.message : String(err)
      }`,
    );
    return 1;
  }

  // Hook SIGINT: streaming → abort the in-flight prompt; second press OR idle → hard exit.
  let abortInFlight = false;
  const onSigint = () => {
    if (runtime.agent.state.isStreaming && !abortInFlight) {
      abortInFlight = true;
      runtime.agent.abort();
      return;
    }
    // Idle, or second press while streaming — exit hard.
    Deno.removeSignalListener("SIGINT", onSigint);
    Deno.exit(130);
  };
  Deno.addSignalListener("SIGINT", onSigint);

  writeStdout("MiuMiu chat. Type /quit to exit.\nYou: ");
  try {
    for await (const line of stdinLines()) {
      const trimmed = line.trim();
      if (trimmed === "/quit" || trimmed === "/exit") break;
      if (trimmed === "") {
        writeStdout("You: ");
        continue;
      }
      await runtime.runTurn(trimmed);
      abortInFlight = false; // reset so next turn's Ctrl+C semantics start fresh
      writeStdout("You: ");
    }
  } finally {
    Deno.removeSignalListener("SIGINT", onSigint);
    await runtime.dispose();
  }
  return 0;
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

async function main(): Promise<number> {
  if (Deno.args.includes("--version") || Deno.args.includes("-v")) {
    return cmdVersion();
  }

  const args = parseCliArgs(Deno.args);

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
      return await cmdChat(paths);
    case "service":
      return cmdService(args.subcommand);
    case "evolution":
      return cmdEvolution(args.subcommand);
    default:
      return cmdHelp();
  }
}

Deno.exit(await main());
