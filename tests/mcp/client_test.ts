import { assertEquals, assertNotEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createMcpManager } from "../../src/mcp/client.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";
import type { McpClientOptions } from "../../src/mcp/types.ts";

describe("McpManager", () => {
  it("creates a manager with no servers", () => {
    const engine = createHookEngine();
    const manager = createMcpManager({ servers: {} }, engine);
    assertNotEquals(manager, null);
    assertEquals(manager.getStatuses().length, 0);
  });

  it("tracks server configs without connecting", () => {
    const engine = createHookEngine();
    const options: McpClientOptions = {
      servers: {
        github: {
          transport: "stdio",
          command: "echo",
          args: ["mcp"],
        },
      },
    };
    const manager = createMcpManager(options, engine);
    const statuses = manager.getStatuses();
    assertEquals(statuses.length, 1);
    assertEquals(statuses[0]!.serverName, "github");
    assertEquals(statuses[0]!.connected, false);
  });

  it("emits mcp:connect_failed hook on connection failure", async () => {
    const engine = createHookEngine();
    const events: string[] = [];
    engine.on("mcp:connect_failed", "after", (e) => {
      events.push(e.name);
    });

    const options: McpClientOptions = {
      servers: {
        broken: {
          transport: "stdio",
          command: "/nonexistent/path/to/nowhere",
        },
      },
    };
    const manager = createMcpManager(options, engine);
    await manager.connectAll();

    assertEquals(events, ["mcp:connect_failed"]);
    const status = manager.getStatuses()[0]!;
    assertEquals(status.connected, false);
    assertNotEquals(status.error, undefined);
  });

  it("lists discovered tools after connect (empty when no servers)", async () => {
    const engine = createHookEngine();
    const manager = createMcpManager({ servers: {} }, engine);
    await manager.connectAll();
    assertEquals(manager.listTools().length, 0);
  });

  it("disconnects all servers", async () => {
    const engine = createHookEngine();
    const manager = createMcpManager({ servers: {} }, engine);
    await manager.connectAll();
    await manager.disconnectAll();
    // Should not throw
  });
});
