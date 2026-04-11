import type { RuntimePaths } from "../memory/mod.ts";

export interface ServiceStatusResult {
  running: boolean;
  pid?: number;
  lastRunAtTs?: number | null;
}

export interface ServiceStartResult {
  started: boolean;
  pid?: number;
  reason?: string;
}

export interface ServiceStopResult {
  stopped: boolean;
  pid?: number;
  reason?: string;
}

/**
 * Check whether a process with the given pid is alive by attempting to
 * send SIGCONT. SIGCONT on an already-running process is a no-op.
 * Returns false if the kill throws (ESRCH = no such process, or EPERM =
 * not owned but still alive on some OSes — we treat both as "not ours").
 */
function isPidAlive(pid: number): boolean {
  try {
    Deno.kill(pid, "SIGCONT");
    return true;
  } catch {
    return false;
  }
}

function readPidFile(pidFilePath: string): number | null {
  let content: string;
  try {
    content = Deno.readTextFileSync(pidFilePath);
  } catch {
    return null;
  }
  const pid = parseInt(content.trim(), 10);
  if (!Number.isFinite(pid) || pid <= 0) return null;
  return pid;
}

function removePidFile(pidFilePath: string): void {
  try {
    Deno.removeSync(pidFilePath);
  } catch { /* already gone */ }
}

/**
 * Report service status. If the pidfile points to a dead pid, the
 * stale pidfile is removed as a side effect.
 */
export function serviceStatus(paths: RuntimePaths): ServiceStatusResult {
  const pid = readPidFile(paths.pidFile);
  if (pid === null) {
    return { running: false };
  }
  if (!isPidAlive(pid)) {
    removePidFile(paths.pidFile);
    return { running: false };
  }
  return { running: true, pid };
}

/**
 * Spawn a detached daemon child via `miumiu service start --foreground`
 * and return the child's pid. Writes the pidfile. Refuses if the
 * pidfile already points to a live process.
 */
export function serviceStart(paths: RuntimePaths): ServiceStartResult {
  // Check for existing daemon
  const existing = readPidFile(paths.pidFile);
  if (existing !== null) {
    if (isPidAlive(existing)) {
      return {
        started: false,
        pid: existing,
        reason: "already running",
      };
    }
    // Stale — remove and proceed
    removePidFile(paths.pidFile);
  }

  // Spawn the child. The child re-enters via main.ts's --foreground detection
  // and runs runDaemonLoop directly.
  const args = ["service", "start", "--foreground"];
  const command = new Deno.Command(Deno.execPath(), {
    args,
    stdin: "null",
    stdout: "null",
    stderr: "null",
    env: {
      // Inherit MIUMIU_ROOT so the child resolves the same paths
      ...Deno.env.toObject(),
    },
  });
  const child = command.spawn();
  child.unref();

  // The child will write the pidfile itself via runDaemonLoop, but the
  // parent wants to report the pid now. Write it from the parent too;
  // the child will overwrite with the same value.
  Deno.writeTextFileSync(paths.pidFile, String(child.pid));

  return { started: true, pid: child.pid };
}

/**
 * Stop the daemon: SIGTERM, poll for exit up to 5 seconds, escalate to
 * SIGKILL if unresponsive, force-remove the pidfile on escalation.
 */
export async function serviceStop(
  paths: RuntimePaths,
): Promise<ServiceStopResult> {
  const pid = readPidFile(paths.pidFile);
  if (pid === null) {
    return { stopped: false, reason: "not running" };
  }
  if (!isPidAlive(pid)) {
    removePidFile(paths.pidFile);
    return { stopped: false, reason: "not running (stale pidfile removed)" };
  }

  try {
    Deno.kill(pid, "SIGTERM");
  } catch (err) {
    return {
      stopped: false,
      pid,
      reason: `failed to send SIGTERM: ${
        err instanceof Error ? err.message : String(err)
      }`,
    };
  }

  // Poll every 100ms for up to 5 seconds
  const deadline = Date.now() + 5_000;
  while (Date.now() < deadline) {
    if (!isPidAlive(pid)) {
      return { stopped: true, pid };
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }

  // Escalate to SIGKILL
  try {
    Deno.kill(pid, "SIGKILL");
  } catch { /* already dead */ }
  removePidFile(paths.pidFile);
  return {
    stopped: true,
    pid,
    reason: "did not respond to SIGTERM, force-killed",
  };
}
