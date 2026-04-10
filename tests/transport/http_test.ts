import { assertEquals } from "jsr:@std/assert";
import { afterEach, beforeEach, describe, it } from "jsr:@std/testing/bdd";
import { createHttpServer } from "../../src/transport/http.ts";
import { createSessionManager } from "../../src/transport/session.ts";

describe("HTTP server", () => {
  let server: ReturnType<typeof createHttpServer>;
  const port = 3142; // non-default to avoid conflicts

  beforeEach(() => {
    const sessions = createSessionManager();
    server = createHttpServer({ sessions, port });
    server.start();
  });

  afterEach(async () => {
    await server.stop();
  });

  it("responds to /health", async () => {
    const response = await fetch(`http://localhost:${port}/health`);
    assertEquals(response.status, 200);
    const json = await response.json();
    assertEquals(json.status, "ok");
  });

  it("creates a session and returns messages via /chat", async () => {
    const response = await fetch(`http://localhost:${port}/chat`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ message: "hello" }),
    });
    assertEquals(response.status, 200);
    const json = await response.json();
    assertEquals(typeof json.sessionId, "string");
  });

  it("returns 404 for unknown routes", async () => {
    const response = await fetch(`http://localhost:${port}/unknown`);
    assertEquals(response.status, 404);
    await response.body?.cancel();
  });
});
