// What the chat says about the harness, in the language the app shows (call these where the
// text is shown): its requests to the owner, the modes a session's turns run at, and the
// harnesses routing can choose, how a turn MiuMiu cannot account for ended, and what a queued
// message waits for.
import { locale } from "nsh";
import { t } from "nsh/i18n";
import type {
  ApprovalDecision,
  ApprovalView,
  HarnessCandidate,
  ReconcileOutcome,
  RoutingDecision,
  RuntimeMode,
  SessionHarness,
  WaitsFor,
} from "./types";

/** What a waiting request asks the owner to allow. */
export function approvalKindLabel(view: ApprovalView): string {
  if (view.source === "graph") return t("approvals.kind.graphStep");
  switch (view.kind) {
    case "command":
      return t("approvals.kind.command");
    case "file-change":
      return t("approvals.kind.fileChange");
    case "permission":
      return t("approvals.kind.permission");
  }
}

/** Until when an attempt's request waits before it counts as declined, to the minute. */
export function approvalWaitText(view: ApprovalView): string | null {
  if (view.source !== "attempt") return null;
  const time = new Intl.DateTimeFormat(locale(), { timeStyle: "short" }).format(view.expires_at_ms);
  return t("approvals.waitsUntil", { time });
}

/** The answers a request takes: a graph's approval step takes only accept or decline. */
export function approvalAnswers(view: ApprovalView): ApprovalDecision[] {
  return view.source === "graph"
    ? ["accept", "decline"]
    : ["accept", "acceptForSession", "decline", "cancel"];
}

export const approvalAnswerLabel = (decision: ApprovalDecision): string =>
  t(`approvals.answer.${decision}`);

/** The runtime modes the picker offers, from the most asking to the least. */
export const RUNTIME_MODES: readonly RuntimeMode[] = [
  "approval-required",
  "auto-accept-edits",
  "auto",
  "full-access",
];

const MODE_KEYS: Record<RuntimeMode, "approvalRequired" | "autoAcceptEdits" | "auto" | "fullAccess"> = {
  "approval-required": "approvalRequired",
  "auto-accept-edits": "autoAcceptEdits",
  auto: "auto",
  "full-access": "fullAccess",
};

/** A runtime mode's name; `null` is each harness's own default. */
export const modeLabel = (mode: RuntimeMode | null): string =>
  t(`harness.mode.${mode ? MODE_KEYS[mode] : "default"}`);

/** What a runtime mode asks the owner before. */
export const modeHint = (mode: RuntimeMode | null): string =>
  t(`harness.modeHint.${mode ? MODE_KEYS[mode] : "default"}`);

/** What the mode picker's button says the session's turns run at. */
export function modeChipLabel(settings: SessionHarness | null): string {
  const mode = modeLabel(settings?.runtime_mode ?? null);
  return settings?.interaction_mode === "plan" ? t("harness.planChip", { mode }) : mode;
}

/** What the harness picker's button says the session prefers. */
export const harnessChipLabel = (settings: SessionHarness | null): string =>
  settings?.preference ?? t("harness.automatic");

/** Whether a harness can run the session's settings, and how. */
export function candidateStatus(candidate: HarnessCandidate): string {
  if (!candidate.available) {
    return t("harness.unavailable", { reason: candidate.detail || candidate.reason || "" });
  }
  if (!candidate.mode.fallback) return t("harness.available");
  return candidate.mode.interaction === "plan"
    ? t("harness.runsPlan")
    : t("harness.runsInstead", { mode: modeLabel(candidate.mode.runtime) });
}

/** The modes a candidate runs the session's turns at, as the mode picker's button says them. */
function runsAt(candidate: HarnessCandidate): string {
  const mode = modeLabel(candidate.mode.runtime);
  return candidate.mode.interaction === "plan" ? t("harness.planChip", { mode }) : mode;
}

/**
 * Why the session's turns will not run as its settings ask: the harness it prefers cannot run
 * and routing chose another, the harness routing chooses runs a stricter mode instead, or none
 * can run them. `null` when they run as asked.
 */
export function modeNotice(decision: RoutingDecision | null, settings: SessionHarness | null): string | null {
  if (!decision) return null;
  const chosen = decision.candidates.find((c) => c.profile_id === decision.selected);
  if (!chosen) {
    const asked = settings && (settings.preference || settings.runtime_mode || settings.interaction_mode);
    if (!asked) return null;
    // Why the harness it would have run on cannot: the preferred one, else MiuMiu's own.
    const wanted = decision.candidates.find((c) => c.profile_id === (settings.preference ?? "builtin"));
    return t("harness.notice.blocked", { reason: wanted?.detail || wanted?.reason || decision.reason });
  }
  // Routing takes a preferred harness that can run. One that can is not chosen only in a
  // decision read before the preference was saved, which says nothing about it.
  const preferred = settings?.preference;
  const wanted = decision.candidates.find((c) => c.profile_id === preferred);
  if (preferred && chosen.profile_id !== preferred && !wanted?.available) {
    // The one routing took instead runs at its own modes, which may ask less than the
    // preferred one's (MiuMiu's own default is full access). A disabled driver is no candidate.
    return t("harness.notice.notPreferred", {
      preferred,
      reason: wanted?.detail || wanted?.reason || t("harness.unlisted"),
      harness: chosen.profile_id,
      mode: runsAt(chosen),
    });
  }
  if (!chosen.mode.fallback) return null;
  if (chosen.mode.interaction === "plan" && settings?.interaction_mode !== "plan") {
    return t("harness.notice.planOnly", { harness: chosen.profile_id });
  }
  const requested = chosen.mode.requested ?? settings?.runtime_mode ?? null;
  return t("harness.notice.fallback", {
    harness: chosen.profile_id,
    requested: modeLabel(requested),
    runtime: modeLabel(chosen.mode.runtime),
  });
}

/** How the owner may say a turn waiting for reconciliation ended. */
export const RECONCILE_OUTCOMES: readonly ReconcileOutcome[] = ["settled", "failed", "cancelled"];

export const reconcileOutcomeLabel = (outcome: ReconcileOutcome): string => t(`reconcile.outcome.${outcome}`);

/** What a message waiting in its session's queue waits for, as the daemon says (`waits_for`). */
export function waitLabel(waits: WaitsFor): string {
  switch (waits.kind) {
    case "earlier_input":
      return t("chat.waiting.earlierInput");
    case "reconciliation":
      return t("chat.waiting.reconciliation");
    case "projection":
      return t("chat.waiting.projection");
    case "running_turn":
      return t("chat.waiting.runningTurn");
    case "open_turn":
      return t("chat.waiting.openTurn");
    case "turn_slot":
      return t("chat.waiting.turnSlot");
  }
}
