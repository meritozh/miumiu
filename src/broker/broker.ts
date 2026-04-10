import type { HookEngine } from "../hooks/engine.ts";
import type { CreateTaskInput, TaskRecord, TaskState } from "./types.ts";

export interface TaskBroker {
  create(input: CreateTaskInput): TaskRecord;
  dispatchNext(): TaskRecord | null;
  progress(id: string, progress: unknown): void;
  complete(id: string, result: unknown): void;
  fail(id: string, error: string): void;
  cancel(id: string): void;
  get(id: string): TaskRecord | null;
  listByState(state: TaskState): TaskRecord[];
}

export function createTaskBroker(hookEngine: HookEngine): TaskBroker {
  const tasks = new Map<string, TaskRecord>();

  return {
    create(input: CreateTaskInput): TaskRecord {
      const task: TaskRecord = {
        id: crypto.randomUUID(),
        name: input.name,
        priority: input.priority,
        payload: input.payload,
        state: "created",
        createdAt: Date.now(),
        dispatchedAt: null,
        completedAt: null,
        result: null,
        error: null,
        progress: null,
        retries: 0,
      };
      tasks.set(task.id, task);
      void hookEngine.emit("task:create", task);
      return task;
    },

    dispatchNext(): TaskRecord | null {
      // Find highest-priority "created" task
      let best: TaskRecord | null = null;
      for (const task of tasks.values()) {
        if (task.state !== "created") continue;
        if (!best || task.priority > best.priority) {
          best = task;
        }
      }
      if (!best) return null;

      best.state = "dispatched";
      best.dispatchedAt = Date.now();
      void hookEngine.emit("task:dispatch", best);
      return best;
    },

    progress(id: string, progress: unknown): void {
      const task = tasks.get(id);
      if (!task) return;
      task.state = "in_progress";
      task.progress = progress;
      void hookEngine.emit("task:progress", task);
    },

    complete(id: string, result: unknown): void {
      const task = tasks.get(id);
      if (!task) return;
      task.state = "complete";
      task.completedAt = Date.now();
      task.result = result;
      void hookEngine.emit("task:complete", task);
    },

    fail(id: string, error: string): void {
      const task = tasks.get(id);
      if (!task) return;
      task.state = "failed";
      task.completedAt = Date.now();
      task.error = error;
      void hookEngine.emit("task:fail", task);
    },

    cancel(id: string): void {
      const task = tasks.get(id);
      if (!task) return;
      task.state = "cancelled";
      task.completedAt = Date.now();
    },

    get(id: string): TaskRecord | null {
      return tasks.get(id) ?? null;
    },

    listByState(state: TaskState): TaskRecord[] {
      return [...tasks.values()].filter((t) => t.state === state);
    },
  };
}
