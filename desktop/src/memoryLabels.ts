// What the memory and purge screens say about the daemon's records, in the
// language the app shows (call these where the text is shown).
import { locale } from "nsh";
import { t } from "nsh/i18n";
import type { DistillationErrorKind, MemoryClass, MemoryTier, MemorySourceView } from "./types";

export function distillationErrorLabel(kind: DistillationErrorKind): string {
  switch (kind) {
    case "service": return t("memories.distillation.failing.kind.service");
    case "rejected": return t("memories.distillation.failing.kind.rejected");
    case "reply": return t("memories.distillation.failing.kind.reply");
    case "route": return t("memories.distillation.failing.kind.route");
    case "storage": return t("memories.distillation.failing.kind.storage");
  }
}

export const memoryClassLabel = (memoryClass: MemoryClass): string =>
  t(`memories.class.${memoryClass}`);

export const memoryTierLabel = (tier: MemoryTier): string => t(`memories.tier.${tier}`);

/** What is left of the record a memory came from. */
export function memorySourceText(source: MemorySourceView): string {
  switch (source.state) {
    case "available":
      return source.excerpt || t("memories.sources.noExcerpt");
    case "expired":
      return t("memories.sources.expired");
  }
}

/** A memory's revision time, in local time to the minute. */
export function formatMemoryTime(ms: number): string {
  return new Intl.DateTimeFormat(locale(), { dateStyle: "medium", timeStyle: "short" }).format(ms);
}
