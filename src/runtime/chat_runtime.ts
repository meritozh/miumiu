import { Agent } from "@mariozechner/pi-agent-core";
import { getModel, streamSimple } from "@mariozechner/pi-ai";
import { closeDatabase, openDatabase } from "../memory/db.ts";
import { initSchema } from "../memory/schema.ts";
import { createMemoryStore, type MemoryStore } from "../memory/store.ts";
import type { RuntimePaths } from "../memory/paths.ts";
import { createRouter, type LlmRouter } from "../llm/router.ts";
import { createHookEngine } from "../hooks/engine.ts";
import { createHouse } from "../house/broker.ts";
import type { HousePolicy } from "../house/types.ts";
import { createToolRegistry } from "../tools/registry.ts";
import { registerBuiltinImplementations } from "../tools/builtins.ts";
import { toAgentTools } from "../tools/agent_bridge.ts";
import type { ToolExecutionContext } from "../tools/types.ts";
import { createSessionManager } from "../transport/session.ts";
import { loadConfig } from "./config.ts";
import { buildMemoryPrefix } from "./memory_context.ts";
import { runWriteback } from "./memory_writeback.ts";

export const BASE_SYSTEM_PROMPT: string =
  `You are MiuMiu, a local-first personal AI agent running on the user's machine.
You have access to tools for reading and searching files when relevant.
Be concise. When you learn something new about the user, simply acknowledge it
naturally — a separate memory subsystem captures it without your help.`;

const DEFAULT_POLICIES: HousePolicy[] = [
  {
    agentType: "main",
    allowedDomains: ["shell", "read", "write", "query", "carrier"],
  },
  { agentType: "subagent", allowedDomains: ["read", "query"] },
];

/**
 * Thrown when startChatRuntime detects no config file and writes a stub.
 * Callers (cmdChat in main.ts) catch this specifically to exit with code 2
 * and a friendly "edit your config" message — distinct from real errors.
 */
export class StubConfigWrittenError extends Error {
  readonly path: string;
  constructor(path: string) {
    super(
      `wrote stub config at ${path}. Edit it to add your API key, then re-run.`,
    );
    this.name = "StubConfigWrittenError";
    this.path = path;
  }
}

export interface ChatRuntime {
  readonly agent: Agent;
  readonly store: MemoryStore;
  readonly router: LlmRouter;
  runTurn(userInput: string): Promise<void>;
  dispose(): Promise<void>;
}

const textEncoder = new TextEncoder();

function writeStdout(s: string): void {
  Deno.stdout.writeSync(textEncoder.encode(s));
}

export function startChatRuntime(paths: RuntimePaths): ChatRuntime {
  const result = loadConfig(paths);
  if (result.kind === "stub_written") {
    throw new StubConfigWrittenError(result.path);
  }
  const config = result.config;

  const db = openDatabase(paths.memoryDb);
  initSchema(db);
  const store = createMemoryStore(db);

  const router = createRouter(config.llm);

  const hooks = createHookEngine();
  hooks.onError((err) => {
    console.error(`[hook] ${err.message}`);
  });

  const house = createHouse(DEFAULT_POLICIES, hooks);
  const registry = createToolRegistry(house, hooks);
  registerBuiltinImplementations(registry);

  const sessions = createSessionManager();
  const session = sessions.createSession();

  const ctx: ToolExecutionContext = {
    agentId: session.id,
    agentType: "main",
    workingDir: Deno.cwd(),
  };
  const agentTools = toAgentTools(registry, ctx);

  // deno-lint-ignore no-explicit-any -- pi-ai's getModel narrows on KnownProvider
  const chatProvider = config.llm.routing.chat.provider as any;
  // deno-lint-ignore no-explicit-any -- pi-ai's getModel narrows on KnownProvider
  const chatModel = config.llm.routing.chat.model as any;
  const model = getModel(chatProvider, chatModel);

  const agent = new Agent({
    initialState: {
      systemPrompt: BASE_SYSTEM_PROMPT,
      model,
      thinkingLevel: "off",
      tools: agentTools,
      messages: [],
    },
    streamFn: streamSimple,
    getApiKey: (provider) => {
      const key = config.llm.providers[provider]?.apiKey;
      return key !== undefined && key !== "" ? key : undefined;
    },
  });

  agent.subscribe((event) => {
    if (event.type === "message_update") {
      const ev = event.assistantMessageEvent;
      if (ev.type === "text_delta") {
        writeStdout(ev.delta);
      }
    } else if (event.type === "tool_execution_start") {
      writeStdout(`\n  [tool] ${event.toolName}\n`);
    }
  });

  const pending = new Set<Promise<void>>();

  function trackWriteback(p: Promise<void>): void {
    pending.add(p);
    p.finally(() => pending.delete(p));
  }

  return {
    agent,
    store,
    router,
    async runTurn(userInput: string): Promise<void> {
      // 1. Inject memory context as a per-turn system prompt update
      const prefix = buildMemoryPrefix(store, userInput);
      agent.state.systemPrompt = prefix
        ? BASE_SYSTEM_PROMPT + "\n\n" + prefix
        : BASE_SYSTEM_PROMPT;

      // 2. Append user message to our session manager
      sessions.appendMessage(session.id, {
        role: "user",
        content: userInput,
        timestamp: Date.now(),
      });

      // 3. Stream the agent reply (subscribe handler writes deltas to stdout)
      writeStdout("\nmiumiu: ");
      try {
        await agent.prompt(userInput);
      } catch (err) {
        writeStdout(
          `\n[error] LLM stream failed: ${
            err instanceof Error ? err.message : String(err)
          }\n`,
        );
      }
      writeStdout("\n");

      // 4. Capture the assistant's final message into the session record
      const last = agent.state.messages.at(-1);
      if (last && last.role === "assistant") {
        sessions.appendMessage(session.id, last);
      }

      // 5. Fire-and-forget memory write-back
      const p = runWriteback(store, router, userInput, session.id).catch(
        (err: unknown) => {
          console.error(
            `[writeback] ${err instanceof Error ? err.message : String(err)}`,
          );
        },
      );
      trackWriteback(p);
    },

    async dispose(): Promise<void> {
      await Promise.allSettled([...pending]);
      try {
        closeDatabase(db);
      } catch { /* already closed */ }
    },
  };
}
