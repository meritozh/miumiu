import { TextLineStream } from "@std/streams";
import {
  bootstrapDirectories,
  closeDatabase,
  createMemoryStore,
  getDefaultRoot,
  initSchema,
  openDatabase,
  resolveRuntimePaths,
  type RuntimePaths,
} from "./memory/mod.ts";
import { formatHelp, parseCliArgs } from "./transport/mod.ts";
import {
  parseSSE,
  pollHealth,
  postChatTurn,
  postNewSession,
  runDaemonLoop,
  serviceStart,
  serviceStatus,
  serviceStop,
} from "./daemon/mod.ts";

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

const DAEMON_PORT = 3141;

async function cmdChat(paths: RuntimePaths): Promise<number> {
  // Auto-start daemon if not running
  const status = serviceStatus(paths);
  if (!status.running) {
    writeStdout("Starting daemon...\n");
    const startResult = serviceStart(paths);
    if (!startResult.started) {
      console.error(
        `Failed to start daemon: ${startResult.reason ?? "unknown"}`,
      );
      return 1;
    }
    const ready = await pollHealth(DAEMON_PORT, 5000);
    if (!ready) {
      console.error(
        "Daemon started but server not ready after 5s. Check daemon log:",
      );
      console.error(`  ${paths.daemonLog}`);
      return 1;
    }
  }

  // Reset session
  const newSession = await postNewSession(DAEMON_PORT);
  if (!newSession.ok) {
    if (newSession.status === 409) {
      console.error("Another session is active.");
    } else {
      console.error(
        `Cannot connect to daemon: ${newSession.error ?? "unknown error"}`,
      );
    }
    return 1;
  }

  console.log("MiuMiu chat. Type /quit to exit.");

  let abortController = new AbortController();
  let streaming = false;

  // SIGINT handling
  const onSigint = () => {
    if (streaming) {
      abortController.abort();
    } else {
      Deno.exit(130);
    }
  };
  Deno.addSignalListener("SIGINT", onSigint);

  try {
    writeStdout("You: ");
    for await (const line of stdinLines()) {
      const trimmed = line.trim();
      if (trimmed === "/quit" || trimmed === "/exit") break;
      if (trimmed === "") {
        writeStdout("You: ");
        continue;
      }

      writeStdout("\nmiumiu: ");
      streaming = true;
      try {
        const response = await postChatTurn(
          DAEMON_PORT,
          trimmed,
          abortController.signal,
        );

        if (response.status === 409) {
          writeStdout("\n[busy] try again\n");
          streaming = false;
          abortController = new AbortController();
          writeStdout("You: ");
          continue;
        }
        if (!response.ok) {
          const errBody = await response.json().catch(() => ({})) as {
            error?: string;
          };
          writeStdout(
            `\n[error] ${errBody.error ?? "unexpected response"}\n`,
          );
          streaming = false;
          abortController = new AbortController();
          writeStdout("You: ");
          continue;
        }

        for await (const event of parseSSE(response.body!)) {
          if (event.type === "text_delta") {
            const parsed = JSON.parse(event.data) as { delta: string };
            writeStdout(parsed.delta);
          } else if (event.type === "tool_start") {
            const parsed = JSON.parse(event.data) as { toolName: string };
            writeStdout(`\n  [tool] ${parsed.toolName}`);
          } else if (event.type === "done") {
            break;
          } else if (event.type === "error") {
            const parsed = JSON.parse(event.data) as { message: string };
            writeStdout(`\n[error] ${parsed.message}`);
            break;
          }
        }
      } catch (err) {
        if (err instanceof DOMException && err.name === "AbortError") {
          // User pressed Ctrl+C during streaming — just continue
        } else {
          writeStdout(
            `\n[connection lost] ${
              err instanceof Error ? err.message : String(err)
            }`,
          );
          break; // Exit REPL — daemon may have died
        }
      }

      streaming = false;
      abortController = new AbortController();
      writeStdout("\n");
      writeStdout("You: ");
    }
  } finally {
    Deno.removeSignalListener("SIGINT", onSigint);
  }
  return 0;
}

async function cmdService(
  subcommand: string | null,
  paths: RuntimePaths,
): Promise<number> {
  switch (subcommand) {
    case "status": {
      const result = serviceStatus(paths);
      if (!result.running) {
        console.log("Service status: not running");
      } else {
        console.log(`Service status: running (pid ${result.pid})`);
      }
      return 0;
    }
    case "start": {
      const result = serviceStart(paths);
      if (!result.started) {
        console.error(
          `Service start: ${result.reason ?? "failed"}${
            result.pid !== undefined ? ` (pid ${result.pid})` : ""
          }`,
        );
        return 1;
      }
      console.log(`Service start: daemon started (pid ${result.pid})`);
      return 0;
    }
    case "stop": {
      const result = await serviceStop(paths);
      if (!result.stopped) {
        console.log(`Service stop: ${result.reason ?? "not running"}`);
        return 0;
      }
      const suffix = result.reason !== undefined ? ` (${result.reason})` : "";
      console.log(`Service stop: stopped pid ${result.pid}${suffix}`);
      return 0;
    }
    default:
      console.error(`Unknown service subcommand: ${subcommand ?? "(none)"}`);
      return 1;
  }
}

async function cmdEvolution(
  subcommand: string | null,
  paths: RuntimePaths,
): Promise<number> {
  if (subcommand !== "history") {
    console.error(`Unknown evolution subcommand: ${subcommand ?? "(none)"}`);
    return 1;
  }

  const db = await Promise.resolve(openDatabase(paths.memoryDb));
  try {
    initSchema(db);
    const store = createMemoryStore(db);
    const actions = store.getRecentEvolutionActions(50);

    if (actions.length === 0) {
      console.log("No evolution actions recorded yet.");
      return 0;
    }

    console.log("Evolution History (last 50 actions):\n");
    console.log(
      "TIMESTAMP                  ACTION               MEMORY ID                             SESSION",
    );
    for (const action of actions) {
      const ts = new Date(action.createdAtTs).toISOString();
      const type = action.actionType.padEnd(20);
      const memId = (action.memoryId ?? "—").padEnd(37);
      const session = action.sessionId ?? "(daemon)";
      console.log(`${ts}  ${type} ${memId} ${session}`);
    }
    return 0;
  } finally {
    try {
      closeDatabase(db);
    } catch { /* already closed */ }
  }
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
    case "service": {
      // The self-spawn child enters here via `service start --foreground`
      // and runs the daemon loop in-process. The parent (serviceStart)
      // routes to the standard cmdService path and returns immediately.
      if (args.subcommand === "start" && args.flags.foreground === "true") {
        const controller = new AbortController();
        const onSignal = () => controller.abort();
        Deno.addSignalListener("SIGTERM", onSignal);
        Deno.addSignalListener("SIGINT", onSignal);
        try {
          await runDaemonLoop(paths, controller.signal);
        } finally {
          Deno.removeSignalListener("SIGTERM", onSignal);
          Deno.removeSignalListener("SIGINT", onSignal);
        }
        return 0;
      }
      return await cmdService(args.subcommand, paths);
    }
    case "evolution":
      return await cmdEvolution(args.subcommand, paths);
    default:
      return cmdHelp();
  }
}

Deno.exit(await main());
