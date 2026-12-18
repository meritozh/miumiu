import { Overlay, Scroll, Text, View } from "nsh";
import { t } from "nsh/i18n";
import { memoryClassLabel, purgeBlockerText } from "../memoryLabels";
import { closePurgeConfirmation, confirmPurge, purgeConfirmation } from "../store";
import type { PurgeConfirmation } from "../store";
import { CloseIcon } from "./Icons";
import { Button, IconButton } from "./ui";

function SectionTitle(props: { text: string }) {
  return <Text class="text-[12px] font-medium text-muted-foreground">{props.text}</Text>;
}

function PurgePreviewBody(props: { pending: PurgeConfirmation }) {
  const preview = () => props.pending.preview;
  return (
    <If
      when={preview()}
      else={<Text class="text-[13px] text-muted-foreground">{t("purge.loading")}</Text>}
    >
      {(p) => (
        <View class="gap-3">
          <View class="gap-1.5">
            <SectionTitle text={t("purge.memories", { count: p().memories.length })} />
            <If
              when={p().memories.length > 0}
              else={<Text class="text-[13px] text-foreground">{t("purge.noMemories")}</Text>}
            >
              <Scroll class="max-h-[180px]" scrollbar={true}>
                <View class="gap-1">
                  <Each of={p().memories} key={(m) => m.id}>
                    {(m) => (
                      <View
                        testID={`purge-memory-${m().id}`}
                        class="flex-row gap-2 rounded-lg bg-secondary px-2.5 py-1.5"
                      >
                        <Text class="text-[11px] text-muted-foreground">
                          {memoryClassLabel(m().class)}
                        </Text>
                        <Text class="text-[13px] text-foreground flex-1">{m().text}</Text>
                      </View>
                    )}
                  </Each>
                </View>
              </Scroll>
            </If>
          </View>

          <If when={p().forks.length > 0}>
            <View class="gap-1.5">
              <SectionTitle text={t("purge.forks")} />
              <Each of={p().forks} key={(f) => f.sessionId}>
                {(f) => (
                  <Text testID={`purge-fork-${f().sessionId}`} class="text-[13px] text-foreground">
                    {f().title || f().sessionId}
                  </Text>
                )}
              </Each>
            </View>
          </If>

          <If when={p().blockers.length > 0}>
            <View testID="purge-blockers" class="gap-1 rounded-xl border border-destructive/40 bg-destructive/10 px-3 py-2">
              <Text class="text-[12px] font-medium text-destructive">{t("purge.blocked")}</Text>
              <Each of={p().blockers} key={(b) => JSON.stringify(b)}>
                {(b) => <Text class="text-[12px] text-destructive">{purgeBlockerText(b())}</Text>}
              </Each>
            </View>
          </If>
        </View>
      )}
    </If>
  );
}

/** Confirms purging a session after showing what it does (`GET /v1/sessions/{id}/purge`). */
export function PurgeDialog() {
  const canConfirm = () => {
    const pending = purgeConfirmation();
    return Boolean(pending?.preview && !pending.busy && pending.preview.blockers.length === 0);
  };

  return (
    <If when={purgeConfirmation()}>
      {(pending) => (
        <Overlay
          onPressOutside={closePurgeConfirmation}
          onCancel={closePurgeConfirmation}
          class="inset-0 items-center justify-center bg-black/30 p-6"
        >
          <View testID="purge-dialog" class="w-[480px] rounded-2xl border border-border bg-card p-5 gap-4 shadow-xl">
            <View class="flex-row items-center justify-between">
              <Text class="text-[16px] font-semibold text-foreground line-clamp-1 flex-1 pr-2">
                {t("purge.title", { title: pending().title })}
              </Text>
              <IconButton testID="purge-dialog-close" accessibilityLabel={t("purge.closeA11y")} onPress={closePurgeConfirmation}>
                <CloseIcon size={14} />
              </IconButton>
            </View>

            <Text class="text-[13px] text-muted-foreground">{t("purge.body")}</Text>

            <If when={pending().changedSincePreview}>
              <View testID="purge-notice" class="rounded-xl border border-primary/40 bg-primary/10 px-3 py-2">
                <Text class="text-[12px] text-foreground">{t("purge.changed")}</Text>
              </View>
            </If>

            <PurgePreviewBody pending={pending()} />

            <View class="flex-row items-center justify-end gap-2 pt-1">
              <Button
                testID="purge-cancel-btn"
                label={t("common.cancel")}
                class="rounded-lg border border-border px-3.5 py-2 hover:bg-secondary"
                textClass="text-[13px] text-foreground"
                onPress={closePurgeConfirmation}
              />
              <Button
                testID="purge-confirm-btn"
                label={pending().busy && pending().preview ? t("purge.purging") : t("purge.confirm")}
                accessibilityLabel={t("purge.confirmA11y")}
                class={`rounded-lg px-4 py-2 ${canConfirm() ? "bg-destructive" : "bg-muted"}`}
                textClass={`text-[13px] font-medium ${canConfirm() ? "text-white" : "text-muted-foreground"}`}
                disabled={!canConfirm()}
                onPress={() => void confirmPurge()}
              />
            </View>
          </View>
        </Overlay>
      )}
    </If>
  );
}
