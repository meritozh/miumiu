import type { AgentPool } from "../agent/pool.ts";
import type { TaskBroker } from "../broker/broker.ts";
import type { TaskRecord } from "../broker/types.ts";

export interface HealthStatus {
  status: "ok" | "warning" | "degraded";
  runningAgents: number;
  pendingTasks: number;
  stuckTasks: number;
  erroredAgents: number;
  timestamp: number;
}

export interface SupervisorOptions {
  pool: AgentPool;
  broker: TaskBroker;
  stuckTimeoutMs: number;
}

export interface Supervisor {
  getHealth(now?: number): HealthStatus;
  detectStuckTasks(now?: number): TaskRecord[];
  recoverStuck(now?: number): number;
}

export function createSupervisor(options: SupervisorOptions): Supervisor {
  const { pool, broker, stuckTimeoutMs } = options;

  function findStuck(now: number): TaskRecord[] {
    const dispatched = broker.listByState("dispatched");
    const inProgress = broker.listByState("in_progress");
    const candidates = [...dispatched, ...inProgress];
    return candidates.filter((task) => {
      if (task.dispatchedAt === null) return false;
      return now - task.dispatchedAt > stuckTimeoutMs;
    });
  }

  return {
    getHealth(now = Date.now()): HealthStatus {
      const runningAgents = pool.listRunning().length;
      const pendingTasks = broker.listByState("created").length;
      const stuckTasks = findStuck(now).length;
      const erroredAgents = pool
        .listAll()
        .filter((a) => a.state === "errored").length;

      let status: HealthStatus["status"] = "ok";
      if (stuckTasks > 0) status = "warning";
      if (erroredAgents > 0) status = "degraded";

      return {
        status,
        runningAgents,
        pendingTasks,
        stuckTasks,
        erroredAgents,
        timestamp: now,
      };
    },

    detectStuckTasks(now = Date.now()): TaskRecord[] {
      return findStuck(now);
    },

    recoverStuck(now = Date.now()): number {
      const stuck = findStuck(now);
      for (const task of stuck) {
        broker.fail(task.id, "stuck task timed out");
      }
      return stuck.length;
    },
  };
}
