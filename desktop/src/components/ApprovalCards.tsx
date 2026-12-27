import { Text, View } from "nsh";
import { attentionTarget } from "./attention";
import { t } from "nsh/i18n";
import {
  approvalAnswerLabel,
  approvalAnswers,
  approvalKindLabel,
  approvalWaitText,
} from "../harnessLabels";
import { activeApprovals, answerApproval, answeringApprovals } from "../store";
import type { ApprovalDecision, ApprovalView } from "../types";
import { Button } from "./ui";

const ANSWER_CLASS: Record<ApprovalDecision, string> = {
  accept: "rounded-lg bg-primary px-3 py-1.5 disabled:opacity-50",
  acceptForSession: "rounded-lg border border-primary/50 bg-background px-3 py-1.5 hover:bg-secondary disabled:opacity-50",
  decline: "rounded-lg border border-border bg-background px-3 py-1.5 hover:bg-secondary disabled:opacity-50",
  cancel: "rounded-lg border border-destructive/40 bg-background px-3 py-1.5 hover:bg-destructive/10 disabled:opacity-50",
};

const ANSWER_TEXT_CLASS: Record<ApprovalDecision, string> = {
  accept: "text-[12px] font-medium text-white",
  acceptForSession: "text-[12px] font-medium text-foreground",
  decline: "text-[12px] font-medium text-foreground",
  cancel: "text-[12px] font-medium text-destructive",
};

function ApprovalCard(props: { view: ApprovalView }) {
  const busy = () => Boolean(answeringApprovals()[props.view.id]);
  const wait = () => approvalWaitText(props.view);
  const work = () => (props.view.source === "attempt" ? props.view.work_id : null);
  return (
    <View
      ref={attentionTarget("approvals")}
      testID={`approval-card-${props.view.id}`}
      class="rounded-xl border border-primary/40 bg-primary/5 px-3.5 py-3 gap-2"
    >
      <View class="flex-row items-center justify-between gap-2">
        <Text class="text-[12px] font-semibold text-foreground">{approvalKindLabel(props.view)}</Text>
        <If when={wait()}>
          {(text) => <Text class="text-[11px] text-muted-foreground">{text()}</Text>}
        </If>
      </View>
      <Text class="text-[13px] leading-[1.45] text-foreground">{props.view.description}</Text>
      <If when={work()}>
        {(id) => (
          <Text class="text-[11px] text-muted-foreground">{t("approvals.work", { id: id() })}</Text>
        )}
      </If>
      <View class="flex-row flex-wrap items-center justify-end gap-2 pt-0.5">
        <Each of={approvalAnswers(props.view)} key={(decision) => decision}>
          {(decision) => (
            <Button
              testID={`approval-${decision()}-${props.view.id}`}
              label={approvalAnswerLabel(decision())}
              class={ANSWER_CLASS[decision()]}
              textClass={ANSWER_TEXT_CLASS[decision()]}
              disabled={busy()}
              onPress={() => void answerApproval(props.view, decision())}
            />
          )}
        </Each>
      </View>
    </View>
  );
}

/** The requests the open session waits on the owner for, each answered where it is shown. */
export function ApprovalCards() {
  return (
    <If when={activeApprovals().length > 0}>
      <View testID="approval-cards" class="gap-2.5 w-full">
        <Each of={activeApprovals()} key={(view) => view.id}>
          {(view) => <ApprovalCard view={view()} />}
        </Each>
      </View>
    </If>
  );
}
