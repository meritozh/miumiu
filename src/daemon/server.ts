import type { ChatRuntime } from "../runtime/chat_runtime.ts";

export interface ChatServerOptions {
  port: number;
  signal: AbortSignal;
}

export interface ChatServer {
  readonly port: number;
  readonly finished: Promise<void>;
}

function jsonResponse(data: unknown, status = 200): Response {
  return new Response(JSON.stringify(data), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

/**
 * Create an HTTP server exposing the ChatRuntime via SSE-streamed responses.
 *
 * Endpoints:
 *   GET  /health    → { status: "ok" }
 *   POST /chat/new  → reset Agent messages, return { status: "ready" }
 *   POST /chat      → stream Agent events as SSE
 */
export function createChatServer(
  runtime: ChatRuntime,
  opts: ChatServerOptions,
): ChatServer {
  const { agent } = runtime;
  const encoder = new TextEncoder();

  function handleHealth(): Response {
    return jsonResponse({ status: "ok" });
  }

  function handleNewSession(): Response {
    if (agent.state.isStreaming) {
      return jsonResponse({ error: "session busy" }, 409);
    }
    agent.state.messages = [];
    return jsonResponse({ status: "ready" });
  }

  async function handleChat(req: Request): Promise<Response> {
    if (agent.state.isStreaming) {
      return jsonResponse({ error: "session busy" }, 409);
    }

    let body: { message?: string };
    try {
      body = (await req.json()) as { message?: string };
    } catch {
      return jsonResponse({ error: "invalid request body" }, 400);
    }

    if (!body.message || typeof body.message !== "string") {
      return jsonResponse({ error: "invalid request body" }, 400);
    }

    const message = body.message;

    const stream = new ReadableStream({
      start(controller) {
        const push = (event: string, data: unknown) => {
          try {
            controller.enqueue(
              encoder.encode(
                `event: ${event}\ndata: ${JSON.stringify(data)}\n\n`,
              ),
            );
          } catch { /* stream may be closed */ }
        };

        // Subscribe to agent events BEFORE the prompt starts
        const unsubscribe = agent.subscribe((event) => {
          if (event.type === "message_update") {
            const ev = event.assistantMessageEvent;
            if (ev.type === "text_delta") {
              push("text_delta", { delta: ev.delta });
            }
          } else if (event.type === "tool_execution_start") {
            push("tool_start", { toolName: event.toolName });
          } else if (event.type === "tool_execution_end") {
            push("tool_end", { toolName: event.toolName });
          }
        });

        // Handle client disconnect
        req.signal.addEventListener("abort", () => {
          agent.abort();
          unsubscribe();
          try {
            controller.close();
          } catch { /* already closed */ }
        }, { once: true });

        // Fire the turn — don't await; events flow through subscription
        runtime.runTurn(message).then(() => {
          push("done", { stopReason: "stop" });
        }).catch((err: unknown) => {
          push("error", {
            message: err instanceof Error ? err.message : String(err),
          });
        }).finally(() => {
          unsubscribe();
          try {
            controller.close();
          } catch { /* already closed */ }
        });
      },
    });

    return new Response(stream, {
      headers: {
        "Content-Type": "text/event-stream",
        "Cache-Control": "no-cache",
      },
    });
  }

  async function handler(req: Request): Promise<Response> {
    const url = new URL(req.url);

    if (url.pathname === "/health" && req.method === "GET") {
      return handleHealth();
    }
    if (url.pathname === "/chat/new" && req.method === "POST") {
      return handleNewSession();
    }
    if (url.pathname === "/chat" && req.method === "POST") {
      return await handleChat(req);
    }
    return jsonResponse({ error: "not found" }, 404);
  }

  const server = Deno.serve(
    { port: opts.port, signal: opts.signal, onListen: () => {} },
    handler,
  );

  return {
    get port() {
      return (server.addr as Deno.NetAddr).port;
    },
    finished: server.finished,
  };
}
