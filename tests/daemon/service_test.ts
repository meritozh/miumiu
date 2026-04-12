import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import {
  bootstrapDirectories,
  resolveRuntimePaths,
  type RuntimePaths,
} from "../../src/memory/mod.ts";
import {
  serviceStart,
  serviceStatus,
  serviceStop,
} from "../../src/daemon/service.ts";

function tempRoot(): { root: string; paths: RuntimePaths } {
  const root = Deno.makeTempDirSync({ prefix: "miumiu-service-test-" });
  const paths = resolveRuntimePaths(root);
  bootstrapDirectories(paths);
  return { root, paths };
}

function cleanup(root: string): void {
  try {
    Deno.removeSync(root, { recursive: true });
  } catch { /* ignore */ }
}

describe("serviceStatus", () => {
  it("returns not running when pidfile is missing", () => {
    const { root, paths } = tempRoot();
    try {
      const status = serviceStatus(paths);
      assertEquals(status.running, false);
    } finally {
      cleanup(root);
    }
  });

  it("detects and cleans up a stale pidfile with a dead pid", () => {
    const { root, paths } = tempRoot();
    try {
      // PID 999999 is almost certainly not alive
      Deno.writeTextFileSync(paths.pidFile, "999999");
      const status = serviceStatus(paths);
      assertEquals(status.running, false);
      // Stale pidfile should be removed
      let stillExists = true;
      try {
        Deno.statSync(paths.pidFile);
      } catch {
        stillExists = false;
      }
      assertEquals(stillExists, false);
    } finally {
      cleanup(root);
    }
  });

  it("reports running when pidfile points to a live process", () => {
    const { root, paths } = tempRoot();
    try {
      // Use our own pid as a stand-in for a live daemon
      Deno.writeTextFileSync(paths.pidFile, String(Deno.pid));
      const status = serviceStatus(paths);
      assertEquals(status.running, true);
      assertEquals(status.pid, Deno.pid);
    } finally {
      // Explicitly remove the pidfile before cleanup to avoid
      // the cleanup step trying to kill this test process
      try {
        Deno.removeSync(paths.pidFile);
      } catch { /* ignore */ }
      cleanup(root);
    }
  });
});

describe("serviceStop", () => {
  it("reports 'not running' without throwing when pidfile is missing", async () => {
    const { root, paths } = tempRoot();
    try {
      const result = await serviceStop(paths);
      assertEquals(result.stopped, false);
      assertEquals(result.reason, "not running");
    } finally {
      cleanup(root);
    }
  });

  it("removes a stale pidfile and reports not running", async () => {
    const { root, paths } = tempRoot();
    try {
      Deno.writeTextFileSync(paths.pidFile, "999999");
      const result = await serviceStop(paths);
      assertEquals(result.stopped, false);
      // Stale pidfile should be removed
      let stillExists = true;
      try {
        Deno.statSync(paths.pidFile);
      } catch {
        stillExists = false;
      }
      assertEquals(stillExists, false);
    } finally {
      cleanup(root);
    }
  });
});

describe("serviceStart", () => {
  it("refuses to start when pidfile points to a live process", () => {
    const { root, paths } = tempRoot();
    try {
      // Use our own pid as a stand-in for a live daemon
      Deno.writeTextFileSync(paths.pidFile, String(Deno.pid));
      const result = serviceStart(paths);
      assertEquals(result.started, false);
      assertEquals(result.reason, "already running");
      assertEquals(result.pid, Deno.pid);
    } finally {
      // Remove pidfile BEFORE cleanup to avoid any accidental signal to Deno.pid
      try {
        Deno.removeSync(paths.pidFile);
      } catch { /* ignore */ }
      cleanup(root);
    }
  });
});
