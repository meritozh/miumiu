import { signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { answering, submitGate } from "../store";
import type { Gate, Resolution } from "../watch";
import { Button, INPUT_CLASS } from "./ui";

const outcomes: Resolution[] = ["applied", "absent", "abandonedWithRisk"];

export function ReconcileCard(props: { gate: Gate; claim: string; call: string }) {
  const evidence = signal("");
  return (
    <View testID={`reconcile-card-${props.gate.id}`} class="rounded-xl border border-destructive/40 bg-destructive/5 px-3.5 py-3 gap-2 w-full">
      <Text class="text-[13px] font-semibold text-foreground">{t("reconcile.title", { claim: props.claim })}</Text>
      <Text class="text-[12px] text-muted-foreground">{t("reconcile.body", { call: props.call })}</Text>
      <Input
        testID={`reconcile-evidence-${props.gate.id}`}
        multiline={true}
        placeholder={t("reconcile.evidencePlaceholder")}
        value={evidence()}
        onChange={(e) => evidence.set(e.value)}
        class={`min-h-[48px] ${INPUT_CLASS}`}
      />
      <View class="flex-row flex-wrap items-center justify-end gap-2">
        <Each of={outcomes} key={outcome => outcome}>
          {(outcome) => (
            <Button
              testID={`reconcile-${outcome()}-${props.gate.id}`}
              label={t(`reconcile.outcome.${outcome()}`)}
              class="rounded-lg border border-border bg-background px-3 py-1.5 hover:bg-secondary disabled:opacity-50"
              textClass="text-[12px] font-medium text-foreground"
              disabled={!!answering()[props.gate.id] || !evidence().trim()}
              onPress={() => void submitGate(props.gate, { kind: "resolve", resolution: outcome(), evidence: evidence().trim() })}
            />
          )}
        </Each>
      </View>
    </View>
  );
}
