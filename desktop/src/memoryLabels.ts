// What the memory and purge screens say about the daemon's records, in the
// language the app shows (call these where the text is shown).
import { locale } from "nsh";
import { t } from "nsh/i18n";
import type { MemoryClass, MemoryOrigin, MemorySourceView, PurgeBlocker } from "./types";

export const memoryClassLabel = (memoryClass: MemoryClass): string =>
  t(`memories.class.${memoryClass}`);

export const memoryOriginLabel = (origin: MemoryOrigin): string => t(`memories.origin.${origin}`);

/** Why a session cannot be purged yet. */
export function purgeBlockerText(blocker: PurgeBlocker): string {
  switch (blocker.kind) {
    case "open_turn":
      return t("purge.blocker.openTurn");
    case "work":
      return t("purge.blocker.work", { id: blocker.work_id });
    case "graph_run":
      return t("purge.blocker.graphRun", { id: blocker.run_id });
  }
}

/** What is left of the record a memory came from. */
export function memorySourceText(source: MemorySourceView): string {
  switch (source.state) {
    case "available":
      return source.excerpt || t("memories.sources.noExcerpt");
    case "expired":
      return t("memories.sources.expired");
    case "purged":
      return t("memories.sources.purged");
  }
}

/** A memory's revision time, in local time to the minute. */
export function formatMemoryTime(ms: number): string {
  return new Intl.DateTimeFormat(locale(), { dateStyle: "medium", timeStyle: "short" }).format(ms);
}
