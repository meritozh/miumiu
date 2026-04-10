import { assertEquals, assertNotEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createTaskBroker } from "../../src/broker/broker.ts";
import { createHookEngine } from "../../src/hooks/engine.ts";

describe("TaskBroker", () => {
  it("creates a task in created state", () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);

    const task = broker.create({
      name: "test",
      priority: 5,
      payload: { foo: "bar" },
    });
    assertNotEquals(task.id, "");
    assertEquals(task.state, "created");
    assertEquals(task.priority, 5);
  });

  it("dispatches next task by priority", () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);

    broker.create({ name: "low", priority: 1, payload: {} });
    broker.create({ name: "high", priority: 10, payload: {} });
    broker.create({ name: "mid", priority: 5, payload: {} });

    const next = broker.dispatchNext();
    assertEquals(next?.name, "high");
    assertEquals(next?.state, "dispatched");
  });

  it("transitions task states through completion", () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);

    const task = broker.create({ name: "t", priority: 5, payload: {} });
    broker.dispatchNext();
    broker.progress(task.id, { percent: 50 });
    broker.complete(task.id, { result: "done" });

    const updated = broker.get(task.id);
    assertEquals(updated?.state, "complete");
    assertEquals((updated?.result as { result: string }).result, "done");
  });

  it("marks task as failed", () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);

    const task = broker.create({ name: "t", priority: 5, payload: {} });
    broker.dispatchNext();
    broker.fail(task.id, "boom");

    const updated = broker.get(task.id);
    assertEquals(updated?.state, "failed");
    assertEquals(updated?.error, "boom");
  });

  it("cancels a pending task", () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);

    const task = broker.create({ name: "t", priority: 5, payload: {} });
    broker.cancel(task.id);

    const updated = broker.get(task.id);
    assertEquals(updated?.state, "cancelled");
  });

  it("returns null when dispatching from empty queue", () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);
    assertEquals(broker.dispatchNext(), null);
  });

  it("lists tasks by state", () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);

    broker.create({ name: "a", priority: 1, payload: {} });
    broker.create({ name: "b", priority: 1, payload: {} });
    const t = broker.create({ name: "c", priority: 1, payload: {} });
    broker.cancel(t.id);

    const pending = broker.listByState("created");
    assertEquals(pending.length, 2);
    const cancelled = broker.listByState("cancelled");
    assertEquals(cancelled.length, 1);
  });

  it("emits task lifecycle hooks", async () => {
    const engine = createHookEngine();
    const broker = createTaskBroker(engine);
    const events: string[] = [];

    engine.on("task:create", "after", (e) => {
      events.push(e.name);
    });
    engine.on("task:dispatch", "after", (e) => {
      events.push(e.name);
    });
    engine.on("task:complete", "after", (e) => {
      events.push(e.name);
    });

    const task = broker.create({ name: "t", priority: 1, payload: {} });
    broker.dispatchNext();
    broker.complete(task.id, {});

    await Promise.resolve();
    assertEquals(events, ["task:create", "task:dispatch", "task:complete"]);
  });
});
