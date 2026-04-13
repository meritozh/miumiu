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

export interface ChatRuntimeOptions {
  /** Pre-opened store. If provided, skips DB open + schema init. */
  store?: MemoryStore;
}

const MAX_CONTEXT_MESSAGES = 20;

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

export function startChatRuntime(
  paths: RuntimePaths,
  opts?: ChatRuntimeOptions,
): ChatRuntime {
  const result = loadConfig(paths);
  if (result.kind === "stub_written") {
    throw new StubConfigWrittenError(result.path);
  }
  const config = result.config;

  let ownedDb: ReturnType<typeof openDatabase> | null = null;
  let store: MemoryStore;
  if (opts?.store) {
    store = opts.store;
  } else {
    ownedDb = openDatabase(paths.memoryDb);
    initSchema(ownedDb);
    store = createMemoryStore(ownedDb);
  }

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
    transformContext: (messages) => {
      const result = messages.length <= MAX_CONTEXT_MESSAGES
        ? messages
        : messages.slice(-MAX_CONTEXT_MESSAGES);
      return Promise.resolve(result);
    },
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

      // 3. Run the agent prompt; use try/finally so writeback fires even on error
      try {
        await agent.prompt(userInput);
      } finally {
        // 4. Capture the assistant's final message into the session record
        const last = agent.state.messages.at(-1);
        if (last && last.role === "assistant") {
          sessions.appendMessage(session.id, last);
        }

        // 5. Fire-and-forget memory write-back using heuristic fallbacks (null
        //    router) to avoid extra LLM calls per turn. The dream cycle handles
        //    quality refinement in the background.
        const p = runWriteback(store, null, userInput, session.id).catch(
          () => {},
        );
        trackWriteback(p);
      }
    },

    async dispose(): Promise<void> {
      await Promise.allSettled([...pending]);
      if (ownedDb) {
        try {
          closeDatabase(ownedDb);
        } catch { /* already closed */ }
      }
    },
  };
}
