import type {
  AssistantMessage,
  AssistantMessageEvent,
  Message,
  UserMessage,
} from "npm:@mariozechner/pi-ai";

export type TaskType = "chat" | "memory_judge" | "memory_extract" | "general";

export interface RouteConfig {
  provider: string;
  model: string;
}

export interface LlmProviderConfig {
  apiKey?: string;
  baseUrl?: string;
}

export interface LlmConfig {
  providers: Record<string, LlmProviderConfig>;
  routing: Record<TaskType, RouteConfig>;
}

export interface ChatRequest {
  messages: Message[];
  taskType: TaskType;
  systemPrompt?: string;
  maxTokens?: number;
  temperature?: number;
}

// Re-export pi-ai types that consumers need
export type {
  AssistantMessage,
  AssistantMessageEvent,
  Message,
  UserMessage,
};
