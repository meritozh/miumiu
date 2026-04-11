import type {
  LlmConfig,
  LlmProviderConfig,
  RouteConfig,
  TaskType,
} from "./types.ts";

export const REQUIRED_TASK_TYPES: TaskType[] = [
  "chat",
  "memory_judge",
  "memory_extract",
  "general",
];

export function loadLlmConfig(rawConfig: Record<string, unknown>): LlmConfig {
  const llm = rawConfig.llm as LlmConfig | undefined;
  if (!llm) {
    throw new Error("Config missing 'llm' section");
  }

  const routing = llm.routing ?? {};
  for (const taskType of REQUIRED_TASK_TYPES) {
    if (!routing[taskType]) {
      throw new Error(
        `Config llm.routing missing required task type: '${taskType}'`,
      );
    }
  }

  return {
    providers: llm.providers ?? {},
    routing: routing as Record<TaskType, RouteConfig>,
  };
}

export function resolveRoute(
  config: LlmConfig,
  taskType: TaskType,
): { route: RouteConfig; providerConfig: LlmProviderConfig } {
  const route = config.routing[taskType];
  const providerConfig = config.providers[route.provider] ?? {};
  return { route, providerConfig };
}
