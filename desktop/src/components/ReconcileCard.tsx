import { signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { attentionTarget } from "./attention";
import { t } from "nsh/i18n";
import { reconcileOutcomeLabel, RECONCILE_OUTCOMES } from "../harnessLabels";
import { awaitingReconciliation, reconcileAttempt, reconciling } from "../store";
import { attemptId } from "../streamEvents";
import type { AwaitingReconciliation } from "../types";
import { Button, INPUT_CLASS } from "./ui";

/**
 * The open session's turn whose outcome MiuMiu cannot tell (it stopped while the turn may
 * have been changing something): the owner checks, then records how it ended. A delegated
 * sub-agent's attempt waits ahead of the turn that delegated it, and the card says so: the
 * owner checks what the sub-agent did, not the turn. Each form is about one attempt: when the
 * view names another (the sub-agent's is reconciled, then the turn's waits), a new form starts
 * empty, so what the owner wrote of one is never recorded of the other.
 */
export function ReconcileCard() {
  const waiting = () => {
    const attempt = awaitingReconciliation();
    return attempt ? [attempt] : [];
  };
  return (
    <Each of={waiting()} key={(attempt) => attemptId(attempt.key)}>
      {(attempt) => <ReconcileForm waiting={attempt()} />}
    </Each>
  );
}

function ReconcileForm(props: { waiting: AwaitingReconciliation }) {
  const evidence = signal("");
  const blocked = () => reconciling() || evidence().trim().length === 0;
  return (
    <View
      ref={attentionTarget("reconcile")}
      testID="reconcile-card"
      class="rounded-xl border border-destructive/40 bg-destructive/5 px-3.5 py-3 gap-2 w-full"
    >
      <Text class="text-[13px] font-semibold text-foreground">
        {props.waiting.child ? t("reconcile.child.title") : t("reconcile.title")}
      </Text>
      <Text class="text-[12px] leading-[1.45] text-muted-foreground">
        {props.waiting.child ? t("reconcile.child.body") : t("reconcile.body")}
      </Text>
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
              onPress={() => void reconcileAttempt(props.waiting.key, outcome(), evidence())}
            />
          )}
        </Each>
      </View>
    </View>
  );
}
