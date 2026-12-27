import { locale, Text, View } from "nsh";
import { attentionTarget } from "./attention";
import { t } from "nsh/i18n";
import { abandonProjection, awaitingProjection, projectionActing, retryProjection } from "../store";
import { attemptId } from "../streamEvents";
import type { AwaitingProjection } from "../types";
import { Button } from "./ui";

/**
 * The open session's previous turn whose reply MiuMiu has not yet saved into the conversation,
 * while a message waits behind it: the session starts nothing until the reply is saved or the
 * owner stops waiting. The card says how far the retries got and offers both exits: try now,
 * or stop waiting, which ends that turn without its reply.
 */
export function ProjectionCard() {
  const held = () => {
    const hold = awaitingProjection();
    return hold ? [hold] : [];
  };
  return (
    <Each of={held()} key={(hold) => attemptId(hold.key)}>
      {(hold) => <HeldReply hold={hold()} />}
    </Each>
  );
}

function HeldReply(props: { hold: AwaitingProjection }) {
  const time = () => new Intl.DateTimeFormat(locale(), { timeStyle: "medium" }).format(props.hold.next_try_at_ms);
  return (
    <View
      ref={attentionTarget("projection")}
      testID="projection-card"
      class="rounded-xl border border-border bg-secondary/40 px-3.5 py-3 gap-2 w-full"
    >
      <Text class="text-[13px] font-semibold text-foreground">{t("projection.title")}</Text>
      <Text testID="projection-status" class="text-[12px] leading-[1.45] text-muted-foreground">
        {props.hold.abandoning
          ? t("projection.givingUp", { time: time() })
          : t("projection.body", { failed: props.hold.failed, allowed: props.hold.allowed, time: time() })}
      </Text>
      <If when={props.hold.last_error}>
        {(error) => (
          <Text testID="projection-last-error" class="text-[12px] leading-[1.45] text-muted-foreground">
            {t("projection.lastError", { error: error() })}
          </Text>
        )}
      </If>
      <Text class="text-[12px] leading-[1.45] text-muted-foreground">{t("projection.abandonHint")}</Text>
      <View class="flex-row flex-wrap items-center justify-end gap-2">
        <Button
          testID="projection-retry-now"
          label={t("projection.retryNow")}
          class="rounded-lg border border-border bg-background px-3 py-1.5 hover:bg-secondary disabled:opacity-50"
          textClass="text-[12px] font-medium text-foreground"
          disabled={projectionActing()}
          onPress={() => void retryProjection(props.hold.key)}
        />
        <Button
          testID="projection-abandon"
          label={t("projection.abandon")}
          class="rounded-lg border border-destructive/40 bg-background px-3 py-1.5 hover:bg-destructive/10 disabled:opacity-50"
          textClass="text-[12px] font-medium text-destructive"
          disabled={projectionActing()}
          onPress={() => void abandonProjection(props.hold.key)}
        />
      </View>
    </View>
  );
}
