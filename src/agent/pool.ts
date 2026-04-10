import type { HookEngine } from "../hooks/engine.ts";
import type { AgentPoolOptions, AgentRecord, SpawnOptions } from "./types.ts";

export interface AgentPool {
  spawn(options: SpawnOptions): AgentRecord;
  start(id: string): void;
  end(id: string): void;
  error(id: string, message: string): void;
  get(id: string): AgentRecord | null;
  listRunning(): AgentRecord[];
  listAll(): AgentRecord[];
  canStart(id: string): boolean;
}

export function createAgentPool(
  options: AgentPoolOptions,
  hookEngine: HookEngine,
): AgentPool {
  const agents = new Map<string, AgentRecord>();

  function countRunning(): number {
    let count = 0;
    for (const agent of agents.values()) {
      if (agent.state === "running") count++;
    }
    return count;
  }

  return {
    spawn(opts: SpawnOptions): AgentRecord {
      const agent: AgentRecord = {
        id: crypto.randomUUID(),
        type: opts.type,
        state: "spawned",
        spawnedAt: Date.now(),
        startedAt: null,
        endedAt: null,
        error: null,
        metadata: opts.metadata ?? {},
      };
      agents.set(agent.id, agent);
      void hookEngine.emit("agent:spawn", agent);
      return agent;
    },

    start(id: string): void {
      const agent = agents.get(id);
      if (!agent) return;
      if (countRunning() >= options.maxConcurrent) return;
      agent.state = "running";
      agent.startedAt = Date.now();
      void hookEngine.emit("agent:start", agent);
    },

    end(id: string): void {
      const agent = agents.get(id);
      if (!agent) return;
      agent.state = "ended";
      agent.endedAt = Date.now();
      void hookEngine.emit("agent:end", agent);
    },

    error(id: string, message: string): void {
      const agent = agents.get(id);
      if (!agent) return;
      agent.state = "errored";
      agent.error = message;
      agent.endedAt = Date.now();
      void hookEngine.emit("agent:error", agent);
    },

    get(id: string): AgentRecord | null {
      return agents.get(id) ?? null;
    },

    listRunning(): AgentRecord[] {
      return [...agents.values()].filter((a) => a.state === "running");
    },

    listAll(): AgentRecord[] {
      return [...agents.values()];
    },

    canStart(_id: string): boolean {
      return countRunning() < options.maxConcurrent;
    },
  };
}
