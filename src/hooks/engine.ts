import type {
  AfterHookHandler,
  BeforeHookHandler,
  BeforeHookResult,
  HookEvent,
  HookEventName,
  HookPhase,
  HookRegistration,
} from "./types.ts";

export interface HookEngine {
  on(
    eventName: HookEventName,
    phase: "before",
    handler: BeforeHookHandler,
  ): string;
  on(
    eventName: HookEventName,
    phase: "after",
    handler: AfterHookHandler,
  ): string;
  on(
    eventName: HookEventName,
    phase: HookPhase,
    handler: BeforeHookHandler | AfterHookHandler,
  ): string;
  off(id: string): void;
  emit(eventName: HookEventName, payload: unknown): Promise<void>;
  emitBefore(
    eventName: HookEventName,
    payload: unknown,
  ): Promise<BeforeHookResult>;
  onError(handler: (error: Error) => void): void;
}

export function createHookEngine(): HookEngine {
  const registrations = new Map<string, HookRegistration>();
  let errorHandler: ((error: Error) => void) | null = null;
  let nextId = 0;

  function getHandlers(
    eventName: HookEventName,
    phase: HookPhase,
  ): HookRegistration[] {
    const result: HookRegistration[] = [];
    for (const reg of registrations.values()) {
      if (reg.eventName === eventName && reg.phase === phase) {
        result.push(reg);
      }
    }
    return result;
  }

  function makeEvent(eventName: HookEventName, payload: unknown): HookEvent {
    return { name: eventName, timestamp: Date.now(), payload };
  }

  return {
    on(
      eventName: HookEventName,
      phase: HookPhase,
      handler: BeforeHookHandler | AfterHookHandler,
    ): string {
      const id = `hook_${nextId++}`;
      registrations.set(id, { id, eventName, phase, handler });
      return id;
    },

    off(id: string): void {
      registrations.delete(id);
    },

    async emit(eventName: HookEventName, payload: unknown): Promise<void> {
      const event = makeEvent(eventName, payload);
      const handlers = getHandlers(eventName, "after");
      for (const reg of handlers) {
        try {
          await (reg.handler as AfterHookHandler)(event);
        } catch (err) {
          if (errorHandler) {
            errorHandler(err instanceof Error ? err : new Error(String(err)));
          }
        }
      }
    },

    async emitBefore(
      eventName: HookEventName,
      payload: unknown,
    ): Promise<BeforeHookResult> {
      const event = makeEvent(eventName, payload);
      const handlers = getHandlers(eventName, "before");
      for (const reg of handlers) {
        try {
          const result = await (reg.handler as BeforeHookHandler)(event);
          if (result.cancelled) {
            return result;
          }
          if (result.modifiedPayload !== undefined) {
            event.payload = result.modifiedPayload;
          }
        } catch (err) {
          if (errorHandler) {
            errorHandler(err instanceof Error ? err : new Error(String(err)));
          }
        }
      }
      return { cancelled: false };
    },

    onError(handler: (error: Error) => void): void {
      errorHandler = handler;
    },
  };
}
