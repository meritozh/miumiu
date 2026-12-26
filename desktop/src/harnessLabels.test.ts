import { setLocale } from "nsh/i18n";
import { expect, test } from "nsh/test";
import {
  approvalAnswerLabel,
  approvalAnswers,
  approvalKindLabel,
  approvalWaitText,
  candidateStatus,
  harnessChipLabel,
  modeChipLabel,
  modeNotice,
  RECONCILE_OUTCOMES,
  reconcileOutcomeLabel,
  waitLabel,
} from "./harnessLabels";
import type { ApprovalView, HarnessCandidate, RoutingDecision, SessionHarness, WaitsFor } from "./types";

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

// Settings as `SessionHarness` serializes them, candidates as `Candidate` (contracts' harness.rs).
const unset: SessionHarness = { preference: null, runtime_mode: null, interaction_mode: null };
const candidate = (profile_id: string, mode: Partial<HarnessCandidate["mode"]>, available = true): HarnessCandidate => ({
  profile_id,
  driver: profile_id,
  available,
  reason: available ? null : "unavailable",
  detail: available ? null : "adapter unavailable",
  mode: { runtime: "full-access", interaction: "default", requested: null, fallback: false, ...mode },
});
const decide = (selected: string | null, ...candidates: HarnessCandidate[]): RoutingDecision => ({
  selected,
  reason: selected ? "builtin_default" : "no_candidate",
  candidates,
});

test("the pickers' buttons say the session's mode and the harness it prefers", () => {
  expect(modeChipLabel(null)).toBe("Default");
  expect(modeChipLabel({ ...unset, runtime_mode: "auto-accept-edits" })).toBe("Auto-accept edits");
  expect(modeChipLabel({ ...unset, interaction_mode: "plan" })).toBe("Plan · Default");
  expect(harnessChipLabel(unset)).toBe("Automatic");
  expect(harnessChipLabel({ ...unset, preference: "codex" })).toBe("codex");
});

test("a harness says whether it runs the session's settings, and how", () => {
  expect(candidateStatus(candidate("builtin", {}))).toBe("Available");
  expect(candidateStatus(candidate("claude", { runtime: "auto-accept-edits" }))).toBe("Available");
  expect(candidateStatus(candidate("builtin", { runtime: "approval-required", requested: "auto", fallback: true }))).toBe(
    "Runs at Approval required instead",
  );
  expect(candidateStatus(candidate("reviewer", { interaction: "plan", fallback: true }))).toBe("Only reads: runs in Plan");
  expect(candidateStatus(candidate("codex", {}, false))).toBe("Unavailable: adapter unavailable");
});

test("the notice says why the chosen harness will not run what the session asks", () => {
  const auto = { ...unset, runtime_mode: "auto" as const };
  const builtinAuto = candidate("builtin", { runtime: "approval-required", requested: "auto", fallback: true });
  expect(modeNotice(decide("builtin", builtinAuto), auto)).toBe(
    "builtin can't run Auto, so turns here run at Approval required.",
  );
  const reviewer = candidate("reviewer", { interaction: "plan", fallback: true });
  expect(modeNotice(decide("reviewer", reviewer), { ...unset, preference: "reviewer" })).toBe(
    "reviewer only reads, so turns here run in Plan.",
  );
  // A session that asks for plan is not falling back when its harness only reads.
  expect(modeNotice(decide("builtin", candidate("builtin", { interaction: "plan" })), { ...unset, interaction_mode: "plan" })).toBe(null);
  expect(modeNotice(decide("builtin", candidate("builtin", {})), unset)).toBe(null);
  expect(modeNotice(null, auto)).toBe(null);
  // Nothing can run them: why the harness it would have run on cannot.
  const refused = { ...candidate("builtin", {}, false), reason: "mode_refused", detail: "full-access is above maxRuntimeMode" };
  expect(modeNotice(decide(null, refused), { ...unset, runtime_mode: "full-access" })).toBe(
    "No harness can run these settings: full-access is above maxRuntimeMode",
  );
  // A session that asked for nothing says nothing about it (no model yet, say).
  expect(modeNotice(decide(null, refused), unset)).toBe(null);
});

test("the notice says why routing passed over the harness the session prefers, and how turns run instead", () => {
  const codex = { ...unset, preference: "codex" };
  const builtin = candidate("builtin", {});
  const lapsed = { ...candidate("codex", { runtime: "auto-accept-edits" }, false), detail: "not signed in" };
  expect(modeNotice(decide("builtin", builtin, lapsed), codex)).toBe(
    "codex can't run (not signed in), so turns here run on builtin at Full access.",
  );
  // A disabled driver is no candidate at all.
  expect(modeNotice(decide("builtin", builtin), codex)).toBe(
    "codex can't run (disabled or no longer exists), so turns here run on builtin at Full access.",
  );
  const reviewer = candidate("reviewer", { interaction: "plan", fallback: true });
  expect(modeNotice(decide("reviewer", reviewer, lapsed), codex)).toBe(
    "codex can't run (not signed in), so turns here run on reviewer at Plan · Full access.",
  );
  const runs = candidate("codex", { runtime: "auto-accept-edits" });
  expect(modeNotice(decide("codex", builtin, runs), codex)).toBe(null);
  // A decision read before the preference was saved does not say the preferred one can't run.
  expect(modeNotice(decide("builtin", builtin, runs), codex)).toBe(null);
  // Without a preference, the harness routing chooses is no fallback.
  expect(modeNotice(decide("builtin", builtin, lapsed), unset)).toBe(null);
});

test("a turn waiting for reconciliation ended as completed, failed or cancelled", () => {
  expect(RECONCILE_OUTCOMES.map(reconcileOutcomeLabel)).toEqual(["Completed", "Failed", "Cancelled"]);
});

// Each of what a queued message may wait for, as the daemon tags it (`waits_for`).
const key = { run_id: "run-held", attempt_id: "a-1", fence: 1 };
const waits: WaitsFor[] = [
  { kind: "earlier_input" },
  { kind: "reconciliation", key },
  { kind: "projection", key, failed: 1, allowed: 12, next_try_at_ms: 0, abandoning: false },
  { kind: "running_turn", run_id: "run-held" },
  { kind: "open_turn" },
  { kind: "turn_slot" },
];

test("a queued message says what it waits for", () => {
  expect(waits.map(waitLabel)).toEqual([
    "Waiting for an earlier message to start first",
    "Waiting for you to say how the previous turn ended",
    "Waiting for the previous reply to be saved",
    "Waiting for the previous turn to finish",
    "Waiting for another open turn in this session to end",
    "Waiting for a free turn: MiuMiu runs as many at once as it may",
  ]);
});

// Last: the language stays Chinese until `setLocale(null)` takes effect.
test("in Chinese a request's labels follow the language", () => {
  setLocale("zh");
  try {
    expect(approvalKindLabel(attempt("file-change"))).toBe("修改文件");
    expect(approvalWaitText(attempt("command"))).toBe("等到 14:07");
    expect(approvalAnswers(attempt("command")).map(approvalAnswerLabel)).toEqual(["同意", "本会话内同意", "拒绝", "取消本轮"]);
    expect(modeChipLabel({ ...unset, runtime_mode: "full-access", interaction_mode: "plan" })).toBe("计划 · 完全访问");
    expect(candidateStatus(candidate("builtin", { runtime: "approval-required", requested: "auto", fallback: true }))).toBe(
      "改按「需要审批」运行",
    );
    expect(modeNotice(decide("builtin", candidate("builtin", {})), { ...unset, preference: "codex" })).toBe(
      "codex 无法运行（已停用或不存在），这里的轮次改由 builtin 按「完全访问」运行。",
    );
    expect(RECONCILE_OUTCOMES.map(reconcileOutcomeLabel)).toEqual(["已完成", "已失败", "已取消"]);
    expect(waitLabel(waits[2])).toBe("等上一轮的回答写进对话");
  } finally {
    setLocale(null);
  }
});
