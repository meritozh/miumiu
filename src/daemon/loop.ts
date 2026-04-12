import {
  closeDatabase,
  createMemoryStore,
  initSchema,
  openDatabase,
  type RuntimePaths,
} from "../memory/mod.ts";
import { runDreamCycle } from "./dream_cycle.ts";

const DEFAULT_DREAM_INTERVAL_MS = 5 * 60_000;
const DEFAULT_STALENESS_THRESHOLD_MS = 24 * 60 * 60_000;
const MAX_LOG_SIZE = 1_048_576; // 1 MB

/**
 * Single-file log rotation. If the log file exceeds MAX_LOG_SIZE,
 * rename it to <logPath>.1 (overwriting any previous rotation),
 * so the next open creates a fresh file.
 */
function rotateDaemonLog(logPath: string): void {
  try {
    const stat = Deno.statSync(logPath);
    if (stat.size >= MAX_LOG_SIZE) {
      try {
        Deno.removeSync(logPath + ".1");
      } catch { /* previous rotation may not exist */ }
      Deno.renameSync(logPath, logPath + ".1");
    }
  } catch { /* file doesn't exist yet — nothing to rotate */ }
}

export interface DaemonLoopOptions {
  /** Milliseconds between dream cycles. Default: 5 minutes. */
  dreamIntervalMs?: number;
  /** Staleness threshold for the candidate selector. Default: 24 hours. */
  stalenessThresholdMs?: number;
}

/** Open the daemon log file in append mode and return a writer + closer. */
export function createDaemonLogger(logPath: string): {
  log: (message: string) => void;
  close: () => void;
} {
  rotateDaemonLog(logPath);
  const file = Deno.openSync(logPath, {
    write: true,
    append: true,
    create: true,
  });
  const encoder = new TextEncoder();
  const log = (message: string) => {
    const line = `[${new Date().toISOString()}] ${message}\n`;
    try {
      file.writeSync(encoder.encode(line));
    } catch {
      /* best-effort logging */
    }
  };
  const close = () => {
    try {
      file.close();
    } catch { /* already closed */ }
  };
  return { log, close };
}

/** Sleep for `ms` milliseconds or resolve early when `signal` aborts. */
export function sleepAbortable(
  ms: number,
  signal: AbortSignal,
): Promise<void> {
  if (signal.aborted) return Promise.resolve();
  return new Promise<void>((resolve) => {
    const timer = setTimeout(() => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    const onAbort = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", onAbort);
      resolve();
    };
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

/**
 * Main daemon event loop. Opens the DB, writes the pidfile, runs cycles
 * on a fixed interval, and shuts down cleanly on signal.abort().
 *
 * Errors inside a single cycle are caught, logged, and do not stop the
 * loop — the next interval runs a fresh cycle.
 */
export async function runDaemonLoop(
  paths: RuntimePaths,
  signal: AbortSignal,
  opts: DaemonLoopOptions = {},
): Promise<void> {
  const dreamIntervalMs = opts.dreamIntervalMs ?? DEFAULT_DREAM_INTERVAL_MS;
  const stalenessThresholdMs = opts.stalenessThresholdMs ??
    DEFAULT_STALENESS_THRESHOLD_MS;

  const logger = createDaemonLogger(paths.daemonLog);
  const { log } = logger;

  // Write pidfile
  try {
    Deno.writeTextFileSync(paths.pidFile, String(Deno.pid));
  } catch (err) {
    log(
      `[fatal] could not write pidfile at ${paths.pidFile}: ${
        err instanceof Error ? err.message : String(err)
      }`,
    );
    logger.close();
    throw err;
  }

  let db;
  try {
    db = openDatabase(paths.memoryDb);
    initSchema(db);
  } catch (err) {
    log(
      `[fatal] could not open/initialize database at ${paths.memoryDb}: ${
        err instanceof Error ? err.message : String(err)
      }`,
    );
    try {
      Deno.removeSync(paths.pidFile);
    } catch { /* already gone */ }
    logger.close();
    throw err;
  }

  const store = createMemoryStore(db);
  log(
    `daemon ready (pid ${Deno.pid}), interval ${dreamIntervalMs}ms, first cycle immediate`,
  );

  try {
    while (!signal.aborted) {
      try {
        const result = runDreamCycle(store, paths, Date.now(), {
          stalenessThresholdMs,
          log,
        });
        log(
          `[dream-run ${result.runId}] selected ${result.selected}, merged ${result.merged}, promoted ${result.promoted}, demoted ${result.demoted}, pruned ${result.pruned}, conflicted ${result.conflicted}, duration ${result.durationMs}ms`,
        );
      } catch (err) {
        log(
          `[cycle-error] ${err instanceof Error ? err.message : String(err)}`,
        );
      }

      if (signal.aborted) break;
      await sleepAbortable(dreamIntervalMs, signal);
    }
  } finally {
    log("daemon shutting down");
    try {
      closeDatabase(db);
    } catch { /* already closed */ }
    try {
      Deno.removeSync(paths.pidFile);
    } catch { /* already gone */ }
    logger.close();
  }
}
