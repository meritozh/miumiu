import { expect, test } from "nsh/test";
import { progressed, toolEnded, toolStarted } from "./streamEvents";

// Payload shapes as the daemon sends them (src/daemon/presentation.rs, chat SSE).
const start = (id: string, name: string, args: Record<string, unknown>) => ({
  tool_name: name,
  tool_call_id: id,
  arguments: args,
  effect_contract: {},
});
const end = (id: string, success: boolean, error: string | null) => ({
  tool_name: "read",
  tool_call_id: id,
  result: "",
  success,
  outcome: success ? "succeeded" : "failed_no_effect",
  error,
});

test("tool rows follow the daemon's tool_start and tool_end payloads", () => {
  let rows = toolStarted([], start("call-1", "read", { path: "src/main.rs" }));
  rows = toolStarted(rows, start("call-2", "shell", { command: "cargo test" }));
  expect(rows.map((r) => [r.id, r.name, r.summary, r.done])).toEqual([
    ["call-1", "read", "src/main.rs", false],
    ["call-2", "shell", "cargo test", false],
  ]);

  rows = toolEnded(rows, end("call-2", false, "exit status 101"));
  rows = toolEnded(rows, end("call-1", true, null));
  expect(rows.map((r) => [r.id, r.done, r.failed, r.summary])).toEqual([
    ["call-1", true, false, "src/main.rs"],
    ["call-2", true, true, "exit status 101"],
  ]);
});

test("progress shows the model step and replaces its own previous row", () => {
  let rows = progressed([], { epoch: 0, modelIterations: 1, compactedMessages: 0, usage: {} });
  rows = progressed(rows, { epoch: 0, modelIterations: 2, compactedMessages: 0, usage: {} });
  expect(rows.map((r) => [r.id, r.step])).toEqual([["progress", 2]]);
  expect(progressed(rows, "not an object")).toEqual(rows);
});
