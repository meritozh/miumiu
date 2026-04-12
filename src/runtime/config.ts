import { getEnvApiKey } from "@mariozechner/pi-ai";
import { loadLlmConfig, REQUIRED_TASK_TYPES } from "../llm/config.ts";
import type { LlmConfig } from "../llm/types.ts";
import type { RuntimePaths } from "../memory/paths.ts";

export class ConfigError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "ConfigError";
  }
}

export interface AppConfig {
  llm: LlmConfig;
}

export type LoadConfigResult =
  | { kind: "ok"; config: AppConfig }
  | { kind: "stub_written"; path: string };

const STUB_CONFIG = {
  llm: {
    providers: {
      openrouter: { apiKey: "" },
    },
    routing: {
      chat: {
        provider: "openrouter",
        model: "nvidia/nemotron-3-super-120b-a12b:free",
      },
      memory_judge: {
        provider: "openrouter",
        model: "nvidia/nemotron-3-super-120b-a12b:free",
      },
      memory_extract: {
        provider: "openrouter",
        model: "nvidia/nemotron-3-super-120b-a12b:free",
      },
      general: {
        provider: "openrouter",
        model: "nvidia/nemotron-3-super-120b-a12b:free",
      },
    },
  },
};

function envKeyName(provider: string): string {
  return `${provider.toUpperCase().replace(/-/g, "_")}_API_KEY`;
}

export function loadConfig(paths: RuntimePaths): LoadConfigResult {
  let raw: string;
  try {
    raw = Deno.readTextFileSync(paths.config);
  } catch (err) {
    if (err instanceof Deno.errors.NotFound) {
      Deno.writeTextFileSync(
        paths.config,
        JSON.stringify(STUB_CONFIG, null, 2) + "\n",
      );
      return { kind: "stub_written", path: paths.config };
    }
    throw err;
  }

  let parsed: Record<string, unknown>;
  try {
    parsed = JSON.parse(raw);
  } catch (err) {
    throw new ConfigError(
      `invalid JSON in ${paths.config}: ${
        err instanceof Error ? err.message : String(err)
      }`,
    );
  }

  let llm: LlmConfig;
  try {
    llm = loadLlmConfig(parsed);
  } catch (err) {
    throw new ConfigError(
      `config llm: ${err instanceof Error ? err.message : String(err)}`,
    );
  }

  // Validate that every routed provider has an apiKey OR an env var fallback
  for (const taskType of REQUIRED_TASK_TYPES) {
    const route = llm.routing[taskType];
    const provider = route.provider;
    const apiKey = llm.providers[provider]?.apiKey ?? "";
    if (apiKey === "") {
      // deno-lint-ignore no-explicit-any -- pi-ai's getEnvApiKey is overloaded for KnownProvider
      const envKey = getEnvApiKey(provider as any);
      if (!envKey) {
        throw new ConfigError(
          `missing API key for provider '${provider}' (used by routing.${taskType}), set llm.providers.${provider}.apiKey in ${paths.config} or export $${
            envKeyName(provider)
          }`,
        );
      }
    }
  }

  return { kind: "ok", config: { llm } };
}
