import { assertEquals, assertNotEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createSessionManager } from "../../src/transport/session.ts";

describe("SessionManager", () => {
  it("creates a session with unique id", () => {
    const manager = createSessionManager();
    const session1 = manager.createSession();
    const session2 = manager.createSession();
    assertNotEquals(session1.id, session2.id);
  });

  it("tracks message history", () => {
    const manager = createSessionManager();
    const session = manager.createSession();

    manager.appendMessage(session.id, {
      role: "user",
      content: "hello",
      timestamp: Date.now(),
    });
    manager.appendMessage(session.id, {
      role: "user",
      content: "world",
      timestamp: Date.now(),
    });

    const history = manager.getHistory(session.id);
    assertEquals(history.length, 2);
  });

  it("returns empty history for unknown session", () => {
    const manager = createSessionManager();
    const history = manager.getHistory("unknown");
    assertEquals(history, []);
  });

  it("lists active sessions", () => {
    const manager = createSessionManager();
    manager.createSession();
    manager.createSession();
    manager.createSession();
    const sessions = manager.listSessions();
    assertEquals(sessions.length, 3);
  });

  it("deletes a session", () => {
    const manager = createSessionManager();
    const session = manager.createSession();
    manager.deleteSession(session.id);
    assertEquals(manager.getSession(session.id), null);
  });
});
