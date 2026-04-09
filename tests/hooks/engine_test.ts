import { assert, assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import { createHookEngine } from "../../src/hooks/engine.ts";
import type { BeforeHookResult, HookEvent } from "../../src/hooks/types.ts";

describe("HookEngine", () => {
  it("emits after hooks", async () => {
    const engine = createHookEngine();
    const received: HookEvent[] = [];

    engine.on("tool:after", "after", (_event) => {
      received.push(_event);
    });

    await engine.emit("tool:after", { toolName: "read" });
    assertEquals(received.length, 1);
    assertEquals(received[0]!.name, "tool:after");
  });

  it("emits before hooks and allows cancellation", async () => {
    const engine = createHookEngine();

    engine.on("tool:before", "before", (_event): BeforeHookResult => {
      return { cancelled: true, reason: "blocked by policy" };
    });

    const result = await engine.emitBefore("tool:before", {
      toolName: "write",
    });
    assertEquals(result.cancelled, true);
    assertEquals(result.reason, "blocked by policy");
  });

  it("before hooks pass through when not cancelled", async () => {
    const engine = createHookEngine();

    engine.on("tool:before", "before", (_event): BeforeHookResult => {
      return { cancelled: false };
    });

    const result = await engine.emitBefore("tool:before", {
      toolName: "read",
    });
    assertEquals(result.cancelled, false);
  });

  it("supports multiple handlers for same event", async () => {
    const engine = createHookEngine();
    let count = 0;

    engine.on("task:complete", "after", () => {
      count++;
    });
    engine.on("task:complete", "after", () => {
      count++;
    });

    await engine.emit("task:complete", {});
    assertEquals(count, 2);
  });

  it("removes handlers by id", async () => {
    const engine = createHookEngine();
    let count = 0;

    const id = engine.on("task:complete", "after", () => {
      count++;
    });
    engine.off(id);

    await engine.emit("task:complete", {});
    assertEquals(count, 0);
  });

  it("does not crash when handler throws", async () => {
    const engine = createHookEngine();
    const errors: Error[] = [];

    engine.onError((err) => errors.push(err));
    engine.on("tool:after", "after", () => {
      throw new Error("handler failed");
    });

    await engine.emit("tool:after", {});
    assertEquals(errors.length, 1);
    assertEquals(errors[0]!.message, "handler failed");
  });

  it("supports async handlers", async () => {
    const engine = createHookEngine();
    let resolved = false;

    engine.on("tool:after", "after", async () => {
      await new Promise((r) => setTimeout(r, 1));
      resolved = true;
    });

    await engine.emit("tool:after", {});
    assert(resolved);
  });
});
