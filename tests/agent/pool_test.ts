import { assertEquals, assertNotEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createAgentPool } from "../../src/agent/pool.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";

describe("AgentPool", () => {
  it("spawns an agent with unique id", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);

    const agent = pool.spawn({ type: "main" });
    assertNotEquals(agent.id, "");
    assertEquals(agent.type, "main");
    assertEquals(agent.state, "spawned");
  });

  it("transitions agent states", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const agent = pool.spawn({ type: "subagent" });

    pool.start(agent.id);
    assertEquals(pool.get(agent.id)?.state, "running");

    pool.end(agent.id);
    assertEquals(pool.get(agent.id)?.state, "ended");
  });

  it("marks an agent as errored", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const agent = pool.spawn({ type: "subagent" });

    pool.start(agent.id);
    pool.error(agent.id, "boom");

    const state = pool.get(agent.id);
    assertEquals(state?.state, "errored");
    assertEquals(state?.error, "boom");
  });

  it("lists running agents", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);

    const a = pool.spawn({ type: "main" });
    const b = pool.spawn({ type: "subagent" });
    const c = pool.spawn({ type: "subagent" });

    pool.start(a.id);
    pool.start(b.id);
    pool.end(c.id);

    const running = pool.listRunning();
    assertEquals(running.length, 2);
  });

  it("emits agent lifecycle hooks", async () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const events: string[] = [];

    engine.on("agent:spawn", "after", (e) => {
      events.push(e.name);
    });
    engine.on("agent:start", "after", (e) => {
      events.push(e.name);
    });
    engine.on("agent:end", "after", (e) => {
      events.push(e.name);
    });

    const agent = pool.spawn({ type: "main" });
    pool.start(agent.id);
    pool.end(agent.id);

    // Let microtasks flush
    await Promise.resolve();
    assertEquals(events, ["agent:spawn", "agent:start", "agent:end"]);
  });

  it("respects max concurrent limit", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 2 }, engine);

    const a = pool.spawn({ type: "subagent" });
    const b = pool.spawn({ type: "subagent" });
    pool.start(a.id);
    pool.start(b.id);

    // Third should spawn but not start
    const c = pool.spawn({ type: "subagent" });
    assertEquals(pool.canStart(c.id), false);
  });
});
