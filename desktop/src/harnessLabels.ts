import { t } from "nsh/i18n";
import type { Mode, RuntimeMode, Session } from "./watch";

export const optionLabels = () => ({ on: t("harness.agentOption.on"), off: t("harness.agentOption.off") });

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
export function modeChipLabel(settings?: Mode | null): string {
  const mode = modeLabel(settings?.runtime ?? null);
  return settings?.interaction === "plan" ? t("harness.planChip", { mode }) : mode;
}

export function modeNotice(session: Session | null) {
  if (!session?.mode.fallback) return null;
  const { mode, head } = session;
  if (mode.interaction === "plan") return t("harness.notice.planOnly", { harness: head.agent });
  return t("harness.notice.fallback", {
    harness: head.agent, requested: modeLabel(mode.requested ?? null), runtime: modeLabel(mode.runtime),
  });
}
