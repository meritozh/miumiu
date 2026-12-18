import { expect, test } from "nsh/test";
import { purgeBlockerText } from "./memoryLabels";

// Blockers as `PurgeBlocker` serializes them (`#[serde(tag = "kind")]`).
test("each purge blocker says what must end first", () => {
  expect(purgeBlockerText({ kind: "open_turn", run_id: "r1" })).toBe("这个会话还有正在进行的回复，结束后再清除。");
  expect(purgeBlockerText({ kind: "work", work_id: "w1" })).toContain("w1");
  expect(purgeBlockerText({ kind: "graph_run", run_id: "g1" })).toContain("g1");
});
