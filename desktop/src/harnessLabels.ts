// What the chat says about the harness's requests to the owner, in the language the app
// shows (call these where the text is shown).
import { locale } from "nsh";
import { t } from "nsh/i18n";
import type { ApprovalDecision, ApprovalView } from "./types";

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
