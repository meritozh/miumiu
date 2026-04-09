import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createHouse } from "../../src/house/broker.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";
import type { HousePolicy } from "../../src/house/types.ts";
import type { HookEvent } from "../../src/hooks/types.ts";

describe("House", () => {
  const defaultPolicies: HousePolicy[] = [
    {
      agentType: "main",
      allowedDomains: ["shell", "read", "write", "query", "carrier"],
    },
    {
      agentType: "subagent",
      allowedDomains: ["read", "query"],
    },
  ];

  it("grants ticket for allowed domain", async () => {
    const engine = createHookEngine();
    const house = createHouse(defaultPolicies, engine);

    const result = await house.requestTicket({
      agentId: "agent-1",
      agentType: "main",
      toolName: "read",
      domains: ["read"],
    });
    assertEquals(result.granted, true);
  });

  it("denies ticket for disallowed domain", async () => {
    const engine = createHookEngine();
    const house = createHouse(defaultPolicies, engine);

    const result = await house.requestTicket({
      agentId: "agent-2",
      agentType: "subagent",
      toolName: "bash",
      domains: ["shell"],
    });
    assertEquals(result.granted, false);
    assertEquals(
      result.reason,
      "domain 'shell' not allowed for agent type 'subagent'",
    );
  });

  it("denies if any requested domain is disallowed", async () => {
    const engine = createHookEngine();
    const house = createHouse(defaultPolicies, engine);

    const result = await house.requestTicket({
      agentId: "agent-3",
      agentType: "subagent",
      toolName: "edit",
      domains: ["read", "write"],
    });
    assertEquals(result.granted, false);
  });

  it("emits house:request and house:grant hooks", async () => {
    const engine = createHookEngine();
    const house = createHouse(defaultPolicies, engine);
    const events: string[] = [];

    engine.on("house:request", "after", (e: HookEvent) => {
      events.push(e.name);
    });
    engine.on("house:grant", "after", (e: HookEvent) => {
      events.push(e.name);
    });

    await house.requestTicket({
      agentId: "agent-1",
      agentType: "main",
      toolName: "read",
      domains: ["read"],
    });

    assertEquals(events, ["house:request", "house:grant"]);
  });

  it("emits house:deny hook on denial", async () => {
    const engine = createHookEngine();
    const house = createHouse(defaultPolicies, engine);
    const events: string[] = [];

    engine.on("house:request", "after", (e: HookEvent) => {
      events.push(e.name);
    });
    engine.on("house:deny", "after", (e: HookEvent) => {
      events.push(e.name);
    });

    await house.requestTicket({
      agentId: "agent-2",
      agentType: "subagent",
      toolName: "bash",
      domains: ["shell"],
    });

    assertEquals(events, ["house:request", "house:deny"]);
  });

  it("allows before hook to cancel a grant", async () => {
    const engine = createHookEngine();
    const house = createHouse(defaultPolicies, engine);

    engine.on("house:request", "before", () => {
      return { cancelled: true, reason: "blocked by before hook" };
    });

    const result = await house.requestTicket({
      agentId: "agent-1",
      agentType: "main",
      toolName: "read",
      domains: ["read"],
    });
    assertEquals(result.granted, false);
    assertEquals(result.reason, "blocked by before hook");
  });
});
