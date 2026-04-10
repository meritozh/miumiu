import type { AgentType } from "../house/types.ts";

export type AgentState =
  | "spawned"
  | "running"
  | "ended"
  | "errored";

export interface AgentRecord {
  id: string;
  type: AgentType;
  state: AgentState;
  spawnedAt: number;
  startedAt: number | null;
  endedAt: number | null;
  error: string | null;
  metadata: Record<string, unknown>;
}

export interface SpawnOptions {
  type: AgentType;
  metadata?: Record<string, unknown>;
}

export interface AgentPoolOptions {
  maxConcurrent: number;
}
