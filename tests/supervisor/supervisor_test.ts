import { assert, assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createSupervisor } from "../../src/supervisor/supervisor.ts";
import { createTaskBroker } from "../../src/broker/broker.ts";
import { createAgentPool } from "../../src/agent/pool.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";

describe("Supervisor", () => {
  it("reports health status", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const broker = createTaskBroker(engine);
    const supervisor = createSupervisor({
      pool,
      broker,
      stuckTimeoutMs: 5000,
    });

    const health = supervisor.getHealth();
    assertEquals(health.status, "ok");
    assertEquals(health.runningAgents, 0);
    assertEquals(health.pendingTasks, 0);
  });

  it("counts running agents and pending tasks", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const broker = createTaskBroker(engine);
    const supervisor = createSupervisor({
      pool,
      broker,
      stuckTimeoutMs: 5000,
    });

    const a = pool.spawn({ type: "main" });
    pool.start(a.id);
    broker.create({ name: "t1", priority: 1, payload: {} });
    broker.create({ name: "t2", priority: 1, payload: {} });

    const health = supervisor.getHealth();
    assertEquals(health.runningAgents, 1);
    assertEquals(health.pendingTasks, 2);
  });

  it("detects stuck tasks", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const broker = createTaskBroker(engine);
    const supervisor = createSupervisor({ pool, broker, stuckTimeoutMs: 0 });

    const task = broker.create({ name: "stuck", priority: 1, payload: {} });
    broker.dispatchNext();
    // Wait a tick so dispatchedAt is in the past relative to stuckTimeoutMs=0
    const stuck = supervisor.detectStuckTasks(Date.now() + 1);
    assertEquals(stuck.length, 1);
    assertEquals(stuck[0]!.id, task.id);
  });

  it("fails stuck tasks via recoverStuck", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const broker = createTaskBroker(engine);
    const supervisor = createSupervisor({ pool, broker, stuckTimeoutMs: 0 });

    const task = broker.create({ name: "stuck", priority: 1, payload: {} });
    broker.dispatchNext();
    const recovered = supervisor.recoverStuck(Date.now() + 1);
    assertEquals(recovered, 1);

    const updated = broker.get(task.id);
    assertEquals(updated?.state, "failed");
  });

  it("reports warning when stuck tasks exist", () => {
    const engine = createHookEngine();
    const pool = createAgentPool({ maxConcurrent: 10 }, engine);
    const broker = createTaskBroker(engine);
    const supervisor = createSupervisor({ pool, broker, stuckTimeoutMs: 0 });

    broker.create({ name: "stuck", priority: 1, payload: {} });
    broker.dispatchNext();

    const health = supervisor.getHealth(Date.now() + 1);
    assert(health.status === "warning" || health.stuckTasks > 0);
  });
});
