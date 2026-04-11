import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import {
  bootstrapDirectories,
  resolveRuntimePaths,
  type RuntimePaths,
} from "../../src/memory/mod.ts";
import { runDaemonLoop } from "../../src/daemon/loop.ts";
import { openDatabase } from "../../src/memory/db.ts";
import { createMemoryStore } from "../../src/memory/store.ts";

function tempRoot(): { root: string; paths: RuntimePaths } {
  const root = Deno.makeTempDirSync({ prefix: "miumiu-loop-test-" });
  const paths = resolveRuntimePaths(root);
  bootstrapDirectories(paths);
  return { root, paths };
}

function cleanup(root: string): void {
  try {
    Deno.removeSync(root, { recursive: true });
  } catch { /* ignore */ }
}

describe("runDaemonLoop", () => {
  it("runs at least one cycle before shutdown and writes the pidfile", async () => {
    const { root, paths } = tempRoot();
    const controller = new AbortController();
    try {
      const loopPromise = runDaemonLoop(paths, controller.signal, {
        dreamIntervalMs: 50,
        stalenessThresholdMs: 24 * 60 * 60_000,
      });

      // Give the loop enough time to run at least one cycle
      await new Promise((resolve) => setTimeout(resolve, 80));

      // Verify pidfile exists and contains Deno.pid
      const pidContent = Deno.readTextFileSync(paths.pidFile);
      assertEquals(pidContent.trim(), String(Deno.pid));

      // Abort and wait for the loop to exit
      controller.abort();
      await loopPromise;

      // Pidfile should be removed on clean shutdown
      let pidfileStillExists = true;
      try {
        Deno.statSync(paths.pidFile);
      } catch {
        pidfileStillExists = false;
      }
      assertEquals(pidfileStillExists, false);

      // At least one completed DreamRun row should exist
      const db = openDatabase(paths.memoryDb);
      const store = createMemoryStore(db);
      const ts = store.getLastCompletedDreamRunTs();
      assertEquals(ts !== null, true);
      db.close();
    } finally {
      cleanup(root);
    }
  });

  it("appends to the daemon log file after each cycle", async () => {
    const { root, paths } = tempRoot();
    const controller = new AbortController();
    try {
      const loopPromise = runDaemonLoop(paths, controller.signal, {
        dreamIntervalMs: 50,
        stalenessThresholdMs: 24 * 60 * 60_000,
      });

      // Wait for at least two cycles (first immediate + one after the 50ms sleep)
      await new Promise((resolve) => setTimeout(resolve, 150));
      controller.abort();
      await loopPromise;

      const log = Deno.readTextFileSync(paths.daemonLog);
      // The result line from a cycle starts with "[dream-run"
      const resultLines = log.split("\n").filter((l) =>
        l.includes("[dream-run")
      );
      assertEquals(resultLines.length >= 2, true);
    } finally {
      cleanup(root);
    }
  });

  it("aborts the sleep when the signal fires", async () => {
    const { root, paths } = tempRoot();
    const controller = new AbortController();
    try {
      const start = Date.now();
      // Very long interval — should still exit quickly because we abort
      const loopPromise = runDaemonLoop(paths, controller.signal, {
        dreamIntervalMs: 60_000,
        stalenessThresholdMs: 24 * 60 * 60_000,
      });
      // Let the first cycle start and go to sleep
      await new Promise((resolve) => setTimeout(resolve, 20));
      controller.abort();
      await loopPromise;
      const elapsed = Date.now() - start;
      // Should exit much sooner than 60s
      assertEquals(elapsed < 5_000, true);
    } finally {
      cleanup(root);
    }
  });
});
