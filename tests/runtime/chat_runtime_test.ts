import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import {
  fauxAssistantMessage,
  registerFauxProvider,
} from "@mariozechner/pi-ai";
import {
  startChatRuntime,
  StubConfigWrittenError,
} from "../../src/runtime/chat_runtime.ts";
import {
  bootstrapDirectories,
  resolveRuntimePaths,
} from "../../src/memory/paths.ts";
import { openDatabase } from "../../src/memory/db.ts";
import { createMemoryStore } from "../../src/memory/store.ts";

function tempRoot(): string {
  return Deno.makeTempDirSync({ prefix: "miumiu-chat-runtime-test-" });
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

describe("startChatRuntime", () => {
  it("composes runtime and runs a turn against a faux LLM provider", async () => {
    const root = tempRoot();
    const paths = resolveRuntimePaths(root);
    bootstrapDirectories(paths);

    const faux = registerFauxProvider({
      provider: "faux",
      models: [{ id: "faux-glm" }],
    });
    faux.setResponses([
      fauxAssistantMessage("Hello Alice, nice to meet you."),
      fauxAssistantMessage("Got it."),
    ]);

    writeStubConfig(paths.config, "faux-glm");

    try {
      const runtime = startChatRuntime(paths);
      // The runtime writes streamed deltas to stdout via the subscribe
      // handler — accept that as test noise; the assertion is on the
      // memory store, not on stdout.
      await runtime.runTurn("hello, my name is Alice");
      await runtime.dispose();

      // Re-open the DB to verify the writeback persisted a record about Alice
      const db = openDatabase(paths.memoryDb);
      const store = createMemoryStore(db);
      const records = store.listAllActive();
      assertEquals(records.length >= 1, true);
      const found = records.some((r) => r.content.includes("Alice"));
      assertEquals(found, true);
      db.close();
    } finally {
      faux.unregister();
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });

  it("dispose awaits pending writebacks and closes the database", async () => {
    const root = tempRoot();
    const paths = resolveRuntimePaths(root);
    bootstrapDirectories(paths);

    const faux = registerFauxProvider({
      provider: "faux",
      models: [{ id: "faux-glm" }],
    });
    faux.setResponses([fauxAssistantMessage("ok")]);
    writeStubConfig(paths.config, "faux-glm");

    try {
      const runtime = startChatRuntime(paths);
      await runtime.runTurn("the user is testing dispose");
      // Should not throw, should not hang
      await runtime.dispose();
    } finally {
      faux.unregister();
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });

  it("throws StubConfigWrittenError on missing config and writes the stub", () => {
    const root = tempRoot();
    const paths = resolveRuntimePaths(root);
    bootstrapDirectories(paths);
    // Do NOT write a config — startChatRuntime should refuse to start

    let caught: unknown;
    try {
      startChatRuntime(paths);
    } catch (err) {
      caught = err;
    }
    try {
      assertEquals(caught instanceof StubConfigWrittenError, true);
      if (caught instanceof StubConfigWrittenError) {
        assertEquals(caught.path, paths.config);
      }
      // The stub file should now exist with openrouter defaults
      const written = Deno.readTextFileSync(paths.config);
      assertEquals(written.includes("openrouter"), true);
      assertEquals(written.includes("nvidia/nemotron"), true);
    } finally {
      try {
        Deno.removeSync(root, { recursive: true });
      } catch { /* ignore */ }
    }
  });
});
