export type HookEventCategory =
  | "agent"
  | "task"
  | "house"
  | "tool"
  | "memory"
  | "mcp";

export type HookEventName =
  | "agent:spawn"
  | "agent:start"
  | "agent:end"
  | "agent:error"
  | "task:create"
  | "task:dispatch"
  | "task:progress"
  | "task:complete"
  | "task:fail"
  | "house:request"
  | "house:grant"
  | "house:deny"
  | "tool:before"
  | "tool:after"
  | "memory:write"
  | "memory:read"
  | "memory:prune"
  | "mcp:connected"
  | "mcp:connect_failed"
  | "mcp:tool_call";

export interface HookEvent<T = unknown> {
  name: HookEventName;
  timestamp: number;
  payload: T;
}

export type HookPhase = "before" | "after";

export interface BeforeHookResult {
  cancelled: boolean;
  reason?: string;
  modifiedPayload?: unknown;
}

export type BeforeHookHandler = (
  event: HookEvent,
) => BeforeHookResult | Promise<BeforeHookResult>;

export type AfterHookHandler = (
  event: HookEvent,
) => void | Promise<void>;

export interface HookRegistration {
  id: string;
  eventName: HookEventName;
  phase: HookPhase;
  handler: BeforeHookHandler | AfterHookHandler;
}
