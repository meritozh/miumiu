import { signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { gateKey } from "../inboxTriage";
import { gateTarget } from "./attention";
import { activeGates, answering, submitGate } from "../store";
import type { ApprovalDecision, Gate } from "../watch";
import { ReconcileCard } from "./ReconcileCard";
import { Button, INPUT_CLASS } from "./ui";

const choices: ApprovalDecision[] = ["accept", "acceptForSession", "decline", "cancel"];

function GateCard(props: { gate: Gate }) {
  const gate = props.gate;
  const busy = () => !!answering()[gate.id];
  const ask = gate.ask;
  const reply = signal("");
  const answer = (answer: ApprovalDecision | { text: string }) =>
    void submitGate(gate, { kind: "answer", revision: gate.revision, answer });
  if (ask.kind === "confirmEffect") return <ReconcileCard gate={gate} claim={ask.claim} call={ask.call} />;
  return (
    <View testID={`approval-card-${gate.id}`} class="rounded-xl border border-primary/40 bg-primary/5 px-3.5 py-3 gap-2">
      <Text class="text-[12px] font-semibold text-foreground">{t(`inbox.${ask.kind}`)}</Text>
      <Text class="text-[13px] leading-[1.45] text-foreground">
        {ask.kind === "approval" ? ask.description : ask.text}
      </Text>
      <If when={ask.kind === "question"} else={
        <View class="flex-row flex-wrap items-center justify-end gap-2">
          <Each of={choices} key={(choice) => choice}>
            {(choice) => (
              <Button
                testID={`approval-${choice()}-${gate.id}`}
                label={t(`approvals.answer.${choice()}`)}
                class="rounded-lg border border-border bg-background px-3 py-1.5 hover:bg-secondary disabled:opacity-50"
                textClass={choice() === "cancel" ? "text-[12px] text-destructive" : "text-[12px] text-foreground"}
                disabled={busy()}
                onPress={() => answer(choice())}
              />
            )}
          </Each>
        </View>
      }>
        <View class="gap-2">
          <Input testID={`question-${gate.id}`} value={reply()} onChange={e => reply.set(e.value)} class={INPUT_CLASS} />
          <Button testID={`reply-${gate.id}`} label={t("inbox.reply")} disabled={busy() || !reply().trim()}
            onPress={() => answer({ text: reply().trim() })} />
        </View>
      </If>
    </View>
  );
}

export function ApprovalCards() {
  return (
    // A new era can reuse an id and revision. Never reuse the old answer or evidence.
    <Each of={activeGates()} key={g => JSON.stringify([g.era, g.root, g.session, gateKey(g)])}>
      {gate => (
        <View ref={gateTarget(gateKey(gate()))} class="gap-1 w-full">
          <If when={gate().root !== gate().session}>
            <Text class="text-[12px] text-muted-foreground">{t("inbox.child", { id: gate().session })}</Text>
          </If>
          <GateCard gate={gate()} />
        </View>
      )}
    </Each>
  );
}
