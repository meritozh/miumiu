import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import {
  fauxAssistantMessage,
  registerFauxProvider,
} from "@mariozechner/pi-ai";
import {
  bootstrapDirectories,
  resolveRuntimePaths,
  type RuntimePaths,
} from "../../src/memory/mod.ts";
import { openDatabase } from "../../src/memory/db.ts";
import { initSchema } from "../../src/memory/schema.ts";
import { createMemoryStore } from "../../src/memory/store.ts";
import { startChatRuntime } from "../../src/runtime/chat_runtime.ts";
import { createChatServer } from "../../src/daemon/server.ts";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

function tempRoot(): { root: string; paths: RuntimePaths } {
  const root = Deno.makeTempDirSync({ prefix: "miumiu-server-test-" });
  const paths = resolveRuntimePaths(root);
  bootstrapDirectories(paths);
  return { root, paths };
}

function writeStubConfig(configPath: string, modelId: string) {
  const config = {
    llm: {
      providers: { faux: { apiKey: "n/a" } },
      routing: {
        chat: { provider: "faux", model: modelId },
        memory_judge: { provider: "faux", model: modelId },
        memory_extract: { provider: "faux", model: modelId },
        general: { provider: "faux", model: modelId },
      },
    },
  };
  Deno.writeTextFileSync(configPath, JSON.stringify(config));
}

async function collectSSE(
  body: ReadableStream<Uint8Array>,
): Promise<Array<{ type: string; data: string }>> {
  const events: Array<{ type: string; data: string }> = [];
  const reader = body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = "";
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += value;
    const parts = buffer.split("\n\n");
    buffer = parts.pop()!;
    for (const part of parts) {
      if (!part.trim()) continue;
      let type = "";
      let data = "";
      for (const line of part.split("\n")) {
        if (line.startsWith("event: ")) type = line.slice(7);
        else if (line.startsWith("data: ")) data = line.slice(6);
      }
      if (type || data) events.push({ type, data });
    }
  }
  return events;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

describe("createChatServer", () => {
  it("GET /health returns ok", async () => {
    const { root, paths } = tempRoot();
    const faux = registerFauxProvider({
      provider: "faux",
      models: [{ id: "faux-glm" }],
    });
    writeStubConfig(paths.config, "faux-glm");
    const db = openDatabase(paths.memoryDb);
    initSchema(db);
    const store = createMemoryStore(db);
    const runtime = startChatRuntime(paths, { store });
    const ac = new AbortController();
    const server = createChatServer(runtime, { port: 0, signal: ac.signal });
    const base = `http://localhost:${server.port}`;

    try {
      const res = await fetch(`${base}/health`);
      assertEquals(res.status, 200);
      const body = await res.json();
      assertEquals(body, { status: "ok" });
    } finally {
      ac.abort();
      await server.finished;
      await runtime.dispose();
      db.close();
      faux.unregister();
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });

  it("POST /chat/new resets agent messages", async () => {
    const { root, paths } = tempRoot();
    const faux = registerFauxProvider({
      provider: "faux",
      models: [{ id: "faux-glm" }],
    });
    faux.setResponses([
      fauxAssistantMessage("Hello there."),
      fauxAssistantMessage("Spare response."),
    ]);
    writeStubConfig(paths.config, "faux-glm");
    const db = openDatabase(paths.memoryDb);
    initSchema(db);
    const store = createMemoryStore(db);
    const runtime = startChatRuntime(paths, { store });
    const ac = new AbortController();
    const server = createChatServer(runtime, { port: 0, signal: ac.signal });
    const base = `http://localhost:${server.port}`;

    try {
      // First, do a chat turn to accumulate messages
      const chatRes = await fetch(`${base}/chat`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ message: "hello" }),
      });
      // Drain the SSE stream fully
      const events = await collectSSE(chatRes.body!);
      const doneEvent = events.find((e) => e.type === "done");
      assertEquals(doneEvent !== undefined, true);

      // Messages should be non-empty now
      assertEquals(runtime.agent.state.messages.length > 0, true);

      // Now reset
      const newRes = await fetch(`${base}/chat/new`, { method: "POST" });
      assertEquals(newRes.status, 200);
      const newBody = await newRes.json();
      assertEquals(newBody, { status: "ready" });

      // Messages should be empty after reset
      assertEquals(runtime.agent.state.messages.length, 0);
    } finally {
      ac.abort();
      await server.finished;
      await runtime.dispose();
      db.close();
      faux.unregister();
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });

  it("POST /chat streams SSE with text_delta and done", async () => {
    const { root, paths } = tempRoot();
    const faux = registerFauxProvider({
      provider: "faux",
      models: [{ id: "faux-glm" }],
    });
    faux.setResponses([
      fauxAssistantMessage("Hi, I am MiuMiu."),
    ]);
    writeStubConfig(paths.config, "faux-glm");
    const db = openDatabase(paths.memoryDb);
    initSchema(db);
    const store = createMemoryStore(db);
    const runtime = startChatRuntime(paths, { store });

    // getModel("faux", "faux-glm") returns undefined from the static registry because
    // faux models are only in the api-registry. Fix by injecting the real faux model
    // directly so streamSimple can stream text_delta events.
    runtime.agent.state.model = faux.models[0];

    const ac = new AbortController();
    const server = createChatServer(runtime, { port: 0, signal: ac.signal });
    const base = `http://localhost:${server.port}`;

    try {
      const res = await fetch(`${base}/chat`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ message: "who are you?" }),
      });
      assertEquals(res.status, 200);
      assertEquals(
        res.headers.get("Content-Type"),
        "text/event-stream",
      );

      const events = await collectSSE(res.body!);
      const textDeltaEvent = events.find((e) => e.type === "text_delta");
      const doneEvent = events.find((e) => e.type === "done");

      assertEquals(textDeltaEvent !== undefined, true);
      assertEquals(doneEvent !== undefined, true);
    } finally {
      ac.abort();
      await server.finished;
      await runtime.dispose();
      db.close();
      faux.unregister();
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });

  it("POST /chat with missing message returns 400", async () => {
    const { root, paths } = tempRoot();
    const faux = registerFauxProvider({
      provider: "faux",
      models: [{ id: "faux-glm" }],
    });
    writeStubConfig(paths.config, "faux-glm");
    const db = openDatabase(paths.memoryDb);
    initSchema(db);
    const store = createMemoryStore(db);
    const runtime = startChatRuntime(paths, { store });
    const ac = new AbortController();
    const server = createChatServer(runtime, { port: 0, signal: ac.signal });
    const base = `http://localhost:${server.port}`;

    try {
      const res = await fetch(`${base}/chat`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      });
      assertEquals(res.status, 400);
      const body = await res.json();
      assertEquals(body.error, "invalid request body");
    } finally {
      ac.abort();
      await server.finished;
      await runtime.dispose();
      db.close();
      faux.unregister();
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });

  it("unknown route returns 404", async () => {
    const { root, paths } = tempRoot();
    const faux = registerFauxProvider({
      provider: "faux",
      models: [{ id: "faux-glm" }],
    });
    writeStubConfig(paths.config, "faux-glm");
    const db = openDatabase(paths.memoryDb);
    initSchema(db);
    const store = createMemoryStore(db);
    const runtime = startChatRuntime(paths, { store });
    const ac = new AbortController();
    const server = createChatServer(runtime, { port: 0, signal: ac.signal });
    const base = `http://localhost:${server.port}`;

    try {
      const res = await fetch(`${base}/nonexistent`);
      assertEquals(res.status, 404);
      const body = await res.json();
      assertEquals(body.error, "not found");
    } finally {
      ac.abort();
      await server.finished;
      await runtime.dispose();
      db.close();
      faux.unregister();
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });
});
