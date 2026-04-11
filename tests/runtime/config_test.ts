import { assertEquals, assertThrows } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { ConfigError, loadConfig } from "../../src/runtime/config.ts";
import {
  bootstrapDirectories,
  resolveRuntimePaths,
  type RuntimePaths,
} from "../../src/memory/paths.ts";

function tempPaths(): { root: string; paths: RuntimePaths } {
  const root = Deno.makeTempDirSync({ prefix: "miumiu-config-test-" });
  const paths = resolveRuntimePaths(root);
  bootstrapDirectories(paths);
  return { root, paths };
}

function cleanup(root: string): void {
  try {
    Deno.removeSync(root, { recursive: true });
  } catch {
    // ignore
  }
}

const fullValidConfig = {
  llm: {
    providers: { zai: { apiKey: "sk-test" } },
    routing: {
      chat: { provider: "zai", model: "glm-5v-turbo" },
      memory_judge: { provider: "zai", model: "glm-5v-turbo" },
      memory_extract: { provider: "zai", model: "glm-5v-turbo" },
      general: { provider: "zai", model: "glm-5v-turbo" },
    },
  },
};

describe("loadConfig", () => {
  it("writes stub config when file is missing and returns stub_written", () => {
    const { root, paths } = tempPaths();
    try {
      const result = loadConfig(paths);
      assertEquals(result.kind, "stub_written");
      if (result.kind === "stub_written") {
        assertEquals(result.path, paths.config);
      }
      // File now exists with the expected default
      const written = Deno.readTextFileSync(paths.config);
      const parsed = JSON.parse(written);
      assertEquals(parsed.llm.providers.zai.apiKey, "");
      assertEquals(parsed.llm.routing.chat.provider, "zai");
      assertEquals(parsed.llm.routing.chat.model, "glm-5v-turbo");
      assertEquals(parsed.llm.routing.memory_judge.model, "glm-5v-turbo");
      assertEquals(parsed.llm.routing.memory_extract.model, "glm-5v-turbo");
      assertEquals(parsed.llm.routing.general.model, "glm-5v-turbo");
    } finally {
      cleanup(root);
    }
  });

  it("returns ok for a valid config with apiKey set", () => {
    const { root, paths } = tempPaths();
    try {
      Deno.writeTextFileSync(paths.config, JSON.stringify(fullValidConfig));
      const result = loadConfig(paths);
      assertEquals(result.kind, "ok");
      if (result.kind === "ok") {
        assertEquals(result.config.llm.routing.chat.provider, "zai");
        assertEquals(result.config.llm.routing.chat.model, "glm-5v-turbo");
        assertEquals(result.config.llm.providers.zai?.apiKey, "sk-test");
      }
    } finally {
      cleanup(root);
    }
  });

  it("throws ConfigError for malformed JSON without overwriting the file", () => {
    const { root, paths } = tempPaths();
    try {
      const original = "{ this is not json";
      Deno.writeTextFileSync(paths.config, original);
      assertThrows(() => loadConfig(paths), ConfigError, "invalid JSON");
      // File untouched
      assertEquals(Deno.readTextFileSync(paths.config), original);
    } finally {
      cleanup(root);
    }
  });

  it("throws ConfigError when a routing key is missing", () => {
    const { root, paths } = tempPaths();
    try {
      const partial = {
        llm: {
          providers: {},
          routing: {
            chat: { provider: "zai", model: "glm-5v-turbo" },
          },
        },
      };
      Deno.writeTextFileSync(paths.config, JSON.stringify(partial));
      assertThrows(() => loadConfig(paths), ConfigError, "missing");
    } finally {
      cleanup(root);
    }
  });

  it("throws ConfigError when apiKey is empty and no env var fallback", () => {
    const { root, paths } = tempPaths();
    const prev = Deno.env.get("ZAI_API_KEY");
    Deno.env.delete("ZAI_API_KEY");
    try {
      const noKey = {
        ...fullValidConfig,
        llm: {
          ...fullValidConfig.llm,
          providers: { zai: { apiKey: "" } },
        },
      };
      Deno.writeTextFileSync(paths.config, JSON.stringify(noKey));
      assertThrows(() => loadConfig(paths), ConfigError, "ZAI_API_KEY");
    } finally {
      cleanup(root);
      if (prev !== undefined) Deno.env.set("ZAI_API_KEY", prev);
    }
  });

  it("returns ok when apiKey is empty but ZAI_API_KEY env var is set", () => {
    const { root, paths } = tempPaths();
    const prev = Deno.env.get("ZAI_API_KEY");
    Deno.env.set("ZAI_API_KEY", "env-fallback-key");
    try {
      const noKey = {
        ...fullValidConfig,
        llm: {
          ...fullValidConfig.llm,
          providers: { zai: { apiKey: "" } },
        },
      };
      Deno.writeTextFileSync(paths.config, JSON.stringify(noKey));
      const result = loadConfig(paths);
      assertEquals(result.kind, "ok");
    } finally {
      cleanup(root);
      if (prev === undefined) Deno.env.delete("ZAI_API_KEY");
      else Deno.env.set("ZAI_API_KEY", prev);
    }
  });
});
