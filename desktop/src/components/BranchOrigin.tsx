import { Text, View } from "nsh";
import { t } from "nsh/i18n";
import { modeChipLabel } from "../harnessLabels";
import type { BranchChange } from "../sessionLineage";
import { activeBranchOrigin, formatReasoningEffort, selectSession } from "../store";
import { Button } from "./ui";

function changeLabel(change: BranchChange) {
  switch (change.kind) {
    case "memory":
      return t("chat.branch.incognito");
    case "effort":
      return t("chat.branch.switched", {
        from: formatReasoningEffort(change.from), to: formatReasoningEffort(change.to),
      });
    case "mode":
      return t("chat.branch.switched", { from: modeChipLabel(change.from), to: modeChipLabel(change.to) });
    default:
      return t("chat.branch.switched", { from: change.from, to: change.to });
  }
}

export function BranchOrigin() {
  return (
    <If when={activeBranchOrigin()}>
      {(origin) => (
        <View testID="branch-origin-banner" class="px-8 pt-3">
          <View class="w-full max-w-[760px] self-center rounded-xl border border-border bg-secondary/60 px-3.5 py-2.5 flex-row items-center justify-between gap-3">
            <View class="flex-1 gap-0.5">
              <Text testID="branch-origin-title" class="text-[12px] font-medium text-foreground">
                {origin().source
                  ? t("chat.branch.from", { title: origin().source!.title || t("session.untitled") })
                  : t("chat.branch.fromEarlier")}
              </Text>
              <Each of={origin().changes} key={(c) => c.kind}>
                {(c) => (
                  <Text testID={`branch-origin-change-${c().kind}`} class="text-[12px] text-muted-foreground">
                    {changeLabel(c())}
                  </Text>
                )}
              </Each>
              <If when={origin().sourceRunning}>
                <Text testID="branch-origin-running" class="text-[11px] font-medium text-primary">
                  {t("chat.branch.sourceRunning")}
                </Text>
              </If>
            </View>
            <If when={origin().source}>
              {(source) => (
                <Button testID="branch-origin-open" label={t("chat.branch.open")}
                  class="rounded-lg px-2 py-1 hover:bg-secondary" textClass="text-[12px] font-medium text-primary"
                  onPress={() => void selectSession(source().head.id)} />
              )}
            </If>
          </View>
        </View>
      )}
    </If>
  );
}
