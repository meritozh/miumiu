import { expect, test } from "nsh/test";
import { formatMemoryTime, memorySourceText, purgeBlockerText } from "./memoryLabels";

// Blockers as `PurgeBlocker` serializes them (`#[serde(tag = "kind")]`).
test("each purge blocker says what must end first", () => {
  expect(purgeBlockerText({ kind: "open_turn", run_id: "r1" })).toBe("这个会话还有正在进行的回复，结束后再清除。");
  expect(purgeBlockerText({ kind: "work", work_id: "w1" })).toContain("w1");
  expect(purgeBlockerText({ kind: "graph_run", run_id: "g1" })).toContain("g1");
});

// Sources as `MemorySourceView` serializes them.
test("a memory's source shows its excerpt, or what became of it", () => {
  const source = { sessionId: "s1", sequence: 3 };
  expect(memorySourceText({ ...source, state: "available", excerpt: "I live in Lyon" })).toBe("I live in Lyon");
  expect(memorySourceText({ ...source, state: "available" })).toBe("（原文太长，没有摘录）");
  expect(memorySourceText({ ...source, state: "expired" })).toBe("原文已过期");
  expect(memorySourceText({ ...source, state: "purged" })).toBe("已清除");
});

test("a memory's revision time is shown to the minute", () => {
  const ms = new Date(2026, 11, 3, 9, 5, 42).getTime();
  expect(formatMemoryTime(ms)).toBe("2026-12-03 09:05");
});
