import { signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { gateKey } from "../inboxTriage";
import { gateTarget } from "./attention";
import { activeGates, answering, submitGate } from "../store";
import type { ApprovalDecision, Gate, GateAnswer } from "../watch";
import { ReconcileCard } from "./ReconcileCard";
import { Button, INPUT_CLASS } from "./ui";

const choices: ApprovalDecision[] = ["accept", "acceptForSession", "decline"];

const buttonClass = "rounded-lg border border-border bg-background px-3 py-1.5 hover:bg-secondary disabled:opacity-50";
const buttonTextClass = "text-[12px] text-foreground";

function choiceLabel(choice: ApprovalDecision) {
  switch (choice) {
    case "accept": return t("approvals.answer.accept");
    case "acceptForSession": return t("approvals.answer.acceptForSession");
    case "decline": return t("approvals.answer.decline");
    case "cancel": return t("approvals.answer.cancel");
  }
}

function GateCard(props: { gate: Gate }) {
  const gate = props.gate;
  const busy = () => !!answering()[gate.id];
  const ask = gate.ask;
  const reply = signal("");
  const reason = signal<string | null>(null);
  const answer = (answer: GateAnswer) =>
    void submitGate(gate, { kind: "answer", revision: gate.revision, answer });
  const submitReason = () => {
    const trimmed = (reason() ?? "").trim();
    if (!busy() && trimmed) answer({ declineWithReason: trimmed });
  };
  if (ask.kind === "confirmEffect") return <ReconcileCard gate={gate} claim={ask.claim} call={ask.call} />;
  return (
    <View testID={`approval-card-${gate.id}`} class="rounded-xl border border-primary/40 bg-primary/5 px-3.5 py-3 gap-2">
      <Text class="text-[12px] font-semibold text-foreground">{ask.kind === "approval" ? t("inbox.approval") : t("inbox.question")}</Text>
      <Text class="text-[13px] leading-[1.45] text-foreground">
        {ask.kind === "approval" ? ask.description : ask.text}
      </Text>
      <If when={ask.kind === "question"} else={
        <If when={reason() !== null} else={
          <View class="flex-row flex-wrap items-center justify-end gap-2">
            <Each of={choices} key={(choice) => choice}>
              {(choice) => (
                <Button
                  testID={`approval-${choice()}-${gate.id}`}
                  label={choiceLabel(choice())}
                  class={buttonClass}
                  textClass={buttonTextClass}
                  disabled={busy()}
                  onPress={() => answer(choice())}
                />
              )}
            </Each>
            <Button testID={`approval-declineWithReason-${gate.id}`} label={t("approvals.answer.declineWithReason")}
              class={buttonClass} textClass={buttonTextClass} disabled={busy()} onPress={() => reason.set("")} />
            <Button testID={`approval-cancel-${gate.id}`} label={choiceLabel("cancel")}
              class={buttonClass} textClass="text-[12px] text-destructive" disabled={busy()} onPress={() => answer("cancel")} />
          </View>
        }>
          <View class="flex-row items-center gap-2">
            <Input testID={`decline-reason-${gate.id}`} placeholder={t("approvals.reason.placeholder")}
              value={reason() ?? ""} onChange={e => reason.set(e.value)} onSubmit={submitReason} class={`${INPUT_CLASS} flex-1`} />
            <Button testID={`decline-reason-send-${gate.id}`} label={t("approvals.reason.send")}
              class={buttonClass} textClass={buttonTextClass} disabled={busy() || !(reason() ?? "").trim()}
              onPress={submitReason} />
            <Button testID={`decline-reason-back-${gate.id}`} label={t("approvals.reason.back")}
              class={buttonClass} textClass={buttonTextClass} disabled={busy()} onPress={() => reason.set(null)} />
          </View>
        </If>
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
