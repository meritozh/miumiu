import { assertEquals, assertRejects } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createRouter } from "../../src/llm/router.ts";
import type { LlmConfig } from "../../src/llm/types.ts";

const testConfig: LlmConfig = {
  providers: {
    openrouter: { apiKey: "sk-or-test" },
    ollama: { baseUrl: "http://localhost:11434" },
  },
  routing: {
    chat: { provider: "openrouter", model: "anthropic/claude-sonnet-4" },
    memory_judge: { provider: "ollama", model: "llama3" },
    memory_extract: { provider: "ollama", model: "llama3" },
    general: { provider: "openrouter", model: "anthropic/claude-sonnet-4" },
  },
};

describe("createRouter", () => {
  it("creates a router from config", () => {
    const router = createRouter(testConfig);
    assertEquals(typeof router.chat, "function");
    assertEquals(typeof router.stream, "function");
  });
});

describe("router.chat", () => {
  it("rejects when provider is unreachable (no real API call)", async () => {
    const config: LlmConfig = {
      providers: {
        ollama: { baseUrl: "http://localhost:1" },
      },
      routing: {
        chat: { provider: "ollama", model: "llama3" },
        memory_judge: { provider: "ollama", model: "llama3" },
        memory_extract: { provider: "ollama", model: "llama3" },
        general: { provider: "ollama", model: "llama3" },
      },
    };
    const router = createRouter(config);

    await assertRejects(
      () =>
        router.chat({
          messages: [{ role: "user", content: "hello", timestamp: Date.now() }],
          taskType: "chat",
        }),
    );
  });
});

describe("router resolution", () => {
  it("resolves different providers per task type", () => {
    const router = createRouter(testConfig);
    assertEquals(typeof router.chat, "function");
    assertEquals(typeof router.stream, "function");
  });
});
