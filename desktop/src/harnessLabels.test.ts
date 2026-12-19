import { setLocale } from "nsh/i18n";
import { expect, test } from "nsh/test";
import { approvalAnswerLabel, approvalAnswers, approvalKindLabel, approvalWaitText } from "./harnessLabels";
import type { ApprovalView } from "./types";

const attempt = (kind: "command" | "file-change" | "permission"): ApprovalView => ({
  id: "1a2b3c4d5e6f",
  root_session_id: "chat-1",
  session_id: "chat-1",
  description: "shell · cargo test",
  source: "attempt",
  key: { run_id: "run-1", attempt_id: "a-1", fence: 1 },
  approval_id: "call-1",
  kind,
  expires_at_ms: new Date(2026, 11, 20, 14, 7, 30).getTime(),
});
const step: ApprovalView = {
  id: "3c4d5e6f7a8b",
  root_session_id: "chat-1",
  session_id: "chat-1",
  description: "Ship it?",
  source: "graph",
  run_id: "g-1",
  node_id: "ask",
};

test("a request says what it asks, until when it waits, and which answers it takes", () => {
  expect(["command", "file-change", "permission"].map((k) => approvalKindLabel(attempt(k as "command")))).toEqual([
    "Run a command",
    "Change files",
    "Grant a permission",
  ]);
  expect(approvalKindLabel(step)).toBe("Approve this step");
  expect(approvalWaitText(attempt("command"))).toBe("Waits until 2:07 PM");
  expect(approvalWaitText(step)).toBe(null);
  expect(approvalAnswers(attempt("command"))).toEqual(["accept", "acceptForSession", "decline", "cancel"]);
  // A graph's approval step takes only accept or decline.
  expect(approvalAnswers(step)).toEqual(["accept", "decline"]);
  expect(approvalAnswers(attempt("command")).map(approvalAnswerLabel)).toEqual([
    "Accept",
    "Accept for this session",
    "Decline",
    "Cancel this turn",
  ]);
});

// Last: the language stays Chinese until `setLocale(null)` takes effect.
test("in Chinese a request's labels follow the language", () => {
  setLocale("zh");
  try {
    expect(approvalKindLabel(attempt("file-change"))).toBe("修改文件");
    expect(approvalWaitText(attempt("command"))).toBe("等到 14:07");
    expect(approvalAnswers(attempt("command")).map(approvalAnswerLabel)).toEqual(["同意", "本会话内同意", "拒绝", "取消本轮"]);
  } finally {
    setLocale(null);
  }
});
