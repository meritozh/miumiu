import { Text, View } from "nsh";
import { attentionTarget } from "./attention";
import { t } from "nsh/i18n";
import { sessionQueue, withdrawQueued } from "../store";
import { Button } from "./ui";

export function QueuedInputs() {
  return (
    <Each of={sessionQueue()} key={(queued) => queued}>
      {(queued) => (
        <View
          ref={attentionTarget("queue")}
          testID="queued-input"
          class="flex-row items-center justify-between gap-3 rounded-xl border border-border bg-secondary/40 px-3.5 py-2.5 w-full"
        >
          <View class="flex-1 gap-0.5">
            <Text class="text-[13px] font-medium text-foreground">{t("queued.title")}</Text>
            <Text testID="queued-input-wait" class="text-[12px] text-muted-foreground">
              {queued()}
            </Text>
          </View>
          <Button
            testID="queued-input-withdraw"
            label={t("queued.withdraw")}
            class="rounded-lg border border-border bg-background px-3 py-1.5 hover:bg-secondary"
            textClass="text-[12px] font-medium text-foreground"
            onPress={() => void withdrawQueued(queued())}
          />
        </View>
      )}
    </Each>
  );
}
