import { assertEquals, assertThrows } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { loadLlmConfig, resolveRoute } from "../../src/llm/config.ts";
import type { LlmConfig } from "../../src/llm/types.ts";

const validConfig: LlmConfig = {
  providers: {
    openrouter: { apiKey: "sk-or-test-key" },
    ollama: { baseUrl: "http://localhost:11434" },
  },
  routing: {
    chat: { provider: "openrouter", model: "anthropic/claude-sonnet-4" },
    memory_judge: { provider: "ollama", model: "llama3" },
    memory_extract: { provider: "ollama", model: "llama3" },
    general: { provider: "openrouter", model: "anthropic/claude-sonnet-4" },
  },
};

describe("loadLlmConfig", () => {
  it("parses a valid config", () => {
    const config = loadLlmConfig({ llm: validConfig });
    assertEquals(config.routing.chat.provider, "openrouter");
    assertEquals(config.routing.chat.model, "anthropic/claude-sonnet-4");
    assertEquals(config.providers["openrouter"]?.apiKey, "sk-or-test-key");
  });

  it("throws if llm section is missing", () => {
    assertThrows(() => loadLlmConfig({}), Error, "missing");
  });

  it("throws if routing is missing a required task type", () => {
    const incomplete = {
      llm: {
        providers: {},
        routing: {
          chat: { provider: "openrouter", model: "gpt-4o" },
        },
      },
    };
    assertThrows(() => loadLlmConfig(incomplete), Error, "missing");
  });
});

describe("resolveRoute", () => {
  it("returns provider config and route for a task type", () => {
    const { route, providerConfig } = resolveRoute(validConfig, "chat");
    assertEquals(route.provider, "openrouter");
    assertEquals(route.model, "anthropic/claude-sonnet-4");
    assertEquals(providerConfig.apiKey, "sk-or-test-key");
  });

  it("returns empty provider config if provider not in providers map", () => {
    const config: LlmConfig = {
      providers: {},
      routing: {
        chat: { provider: "openrouter", model: "gpt-4o" },
        memory_judge: { provider: "ollama", model: "llama3" },
        memory_extract: { provider: "ollama", model: "llama3" },
        general: { provider: "openrouter", model: "gpt-4o" },
      },
    };
    const { providerConfig } = resolveRoute(config, "chat");
    assertEquals(providerConfig, {});
  });

  it("resolves different routes per task type", () => {
    const chatRoute = resolveRoute(validConfig, "chat");
    const judgeRoute = resolveRoute(validConfig, "memory_judge");
    assertEquals(chatRoute.route.provider, "openrouter");
    assertEquals(judgeRoute.route.provider, "ollama");
  });
});
