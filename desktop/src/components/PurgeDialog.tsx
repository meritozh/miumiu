import { Overlay, Scroll, Text, View } from "nsh";
import { t } from "nsh/i18n";
import { closePurgeConfirmation, confirmPurge, purgeConfirmation, sessions } from "../store";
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
            <SectionTitle text={t("purge.memories", { count: Object.keys(p().memories).length })} />
            <If
              when={Object.keys(p().memories).length > 0}
              else={<Text class="text-[13px] text-foreground">{t("purge.noMemories")}</Text>}
            >
              <Scroll class="max-h-[180px]" scrollbar={true}>
                <View class="gap-1">
                  <Each of={Object.keys(p().memories)} key={(id) => id}>
                    {(id) => (
                      <Text testID={`purge-memory-${id()}`} class="text-[12px] text-foreground">
                        {t("purge.revision", { id: id(), revision: p().memories[id()] })}
                      </Text>
                    )}
                  </Each>
                </View>
              </Scroll>
            </If>
          </View>

          <If when={p().forks.length > 0}>
            <View class="gap-1.5">
              <SectionTitle text={t("purge.forks")} />
              <Each of={p().forks} key={(f) => f}>
                {(f) => (
                  <Text testID={`purge-fork-${f()}`} class="text-[13px] text-foreground">
                    {sessions().find(s => s.head.id === f())?.title || f()}
                  </Text>
                )}
              </Each>
            </View>
          </If>

          <If when={p().blocked.length > 0}>
            <View testID="purge-blockers" class="gap-1 rounded-xl border border-destructive/40 bg-destructive/10 px-3 py-2">
              <Text class="text-[12px] font-medium text-destructive">{t("purge.blocked")}</Text>
              <Text class="text-[12px] text-destructive">{t("purge.blocker.openTurn")}</Text>
            </View>
          </If>
        </View>
      )}
    </If>
  );
}

/** Confirms purging a session after showing what it does (`GET /v2/sessions/{id}/purge`). */
export function PurgeDialog() {
  const canConfirm = () => {
    const pending = purgeConfirmation();
    return Boolean(pending?.preview && !pending.busy && pending.preview.blocked.length === 0);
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
