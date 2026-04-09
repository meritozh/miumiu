import { completeSimple, getModel, streamSimple } from "@mariozechner/pi-ai";
import type {
  AssistantMessage,
  AssistantMessageEvent,
} from "@mariozechner/pi-ai";
import { resolveRoute } from "./config.ts";
import type { ChatRequest, LlmConfig } from "./types.ts";

export interface LlmRouter {
  chat(request: ChatRequest): Promise<AssistantMessage>;
  stream(request: ChatRequest): AsyncIterable<AssistantMessageEvent>;
}

export function createRouter(config: LlmConfig): LlmRouter {
  return {
    async chat(request: ChatRequest): Promise<AssistantMessage> {
      const { route, providerConfig } = resolveRoute(config, request.taskType);
      // deno-lint-ignore no-explicit-any -- dynamic provider/model strings from config
      const model = getModel(route.provider as any, route.model as any);

      const context = {
        systemPrompt: request.systemPrompt,
        messages: request.messages,
      };

      return await completeSimple(model, context, {
        apiKey: providerConfig.apiKey,
        maxTokens: request.maxTokens,
        temperature: request.temperature,
      });
    },

    stream(request: ChatRequest): AsyncIterable<AssistantMessageEvent> {
      const { route, providerConfig } = resolveRoute(config, request.taskType);
      // deno-lint-ignore no-explicit-any -- dynamic provider/model strings from config
      const model = getModel(route.provider as any, route.model as any);

      const context = {
        systemPrompt: request.systemPrompt,
        messages: request.messages,
      };

      return streamSimple(model, context, {
        apiKey: providerConfig.apiKey,
        maxTokens: request.maxTokens,
        temperature: request.temperature,
      });
    },
  };
}
