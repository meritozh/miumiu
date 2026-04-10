export type TaskState =
  | "created"
  | "dispatched"
  | "in_progress"
  | "complete"
  | "failed"
  | "cancelled";

export interface TaskRecord {
  id: string;
  name: string;
  priority: number;
  payload: Record<string, unknown>;
  state: TaskState;
  createdAt: number;
  dispatchedAt: number | null;
  completedAt: number | null;
  result: unknown;
  error: string | null;
  progress: unknown;
  retries: number;
}

export interface CreateTaskInput {
  name: string;
  priority: number;
  payload: Record<string, unknown>;
}
