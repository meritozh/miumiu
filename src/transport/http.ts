import type { SessionManager } from "./session.ts";

export interface HttpServerOptions {
  sessions: SessionManager;
  port: number;
}

export interface HttpServer {
  start(): void;
  stop(): Promise<void>;
}

export function createHttpServer(options: HttpServerOptions): HttpServer {
  let controller: AbortController | null = null;
  let serverPromise: Promise<void> | null = null;

  async function handleRequest(req: Request): Promise<Response> {
    const url = new URL(req.url);

    if (url.pathname === "/health") {
      return new Response(JSON.stringify({ status: "ok" }), {
        headers: { "Content-Type": "application/json" },
      });
    }

    if (url.pathname === "/chat" && req.method === "POST") {
      const body = await req.json() as { message: string; sessionId?: string };
      let sessionId = body.sessionId;
      if (!sessionId) {
        const session = options.sessions.createSession();
        sessionId = session.id;
      }
      options.sessions.appendMessage(sessionId, {
        role: "user",
        content: body.message,
        timestamp: Date.now(),
      });
      return new Response(
        JSON.stringify({
          sessionId,
          messages: options.sessions.getHistory(sessionId),
        }),
        { headers: { "Content-Type": "application/json" } },
      );
    }

    if (url.pathname === "/memory/search" && req.method === "GET") {
      const query = url.searchParams.get("q") ?? "";
      return new Response(JSON.stringify({ query, results: [] }), {
        headers: { "Content-Type": "application/json" },
      });
    }

    return new Response("Not found", { status: 404 });
  }

  return {
    start(): void {
      controller = new AbortController();
      serverPromise = Deno.serve(
        {
          port: options.port,
          signal: controller.signal,
          onListen: () => {},
        },
        handleRequest,
      ).finished;
    },

    async stop(): Promise<void> {
      controller?.abort();
      if (serverPromise) {
        await serverPromise.catch(() => {});
      }
    },
  };
}
