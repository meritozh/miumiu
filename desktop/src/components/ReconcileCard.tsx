import { signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { reconcileOutcomeLabel, RECONCILE_OUTCOMES } from "../harnessLabels";
import { awaitingReconciliation, reconcileLatestAttempt, reconciling } from "../store";
import { Button, INPUT_CLASS } from "./ui";

/**
 * The open session's turn whose outcome MiuMiu cannot tell (it stopped while the turn may
 * have been changing something): the owner checks, then records how it ended.
 */
export function ReconcileCard() {
  return (
    <If when={awaitingReconciliation()}>
      <ReconcileForm />
    </If>
  );
}

function ReconcileForm() {
  const evidence = signal("");
  const blocked = () => reconciling() || evidence().trim().length === 0;
  return (
    <View
      testID="reconcile-card"
      class="rounded-xl border border-destructive/40 bg-destructive/5 px-3.5 py-3 gap-2 w-full"
    >
      <Text class="text-[13px] font-semibold text-foreground">{t("reconcile.title")}</Text>
      <Text class="text-[12px] leading-[1.45] text-muted-foreground">{t("reconcile.body")}</Text>
      <Input
        testID="reconcile-evidence-input"
        multiline={true}
        placeholder={t("reconcile.evidencePlaceholder")}
        value={evidence()}
        onChange={(e) => evidence.set(e.value)}
        class={`min-h-[48px] ${INPUT_CLASS}`}
      />
      <View class="flex-row flex-wrap items-center justify-end gap-2">
        <Each of={RECONCILE_OUTCOMES} key={(outcome) => outcome}>
          {(outcome) => (
            <Button
              testID={`reconcile-${outcome()}`}
              label={reconcileOutcomeLabel(outcome())}
              class="rounded-lg border border-border bg-background px-3 py-1.5 hover:bg-secondary disabled:opacity-50"
              textClass="text-[12px] font-medium text-foreground"
              disabled={blocked()}
              onPress={() => void reconcileLatestAttempt(outcome(), evidence())}
            />
          )}
        </Each>
      </View>
    </View>
  );
}
