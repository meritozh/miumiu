import { CommandMenu } from "../commands/Palette";
import { dispatch } from "../commands/registry";
import { batch, effect, signal, View } from "nsh";
import { t } from "nsh/i18n";
import {
  activeGates,
  isStreamingActive,
  openPendingSession,
  showChat,
  pendingGateCount,
  sessionQueue,
  settingsOpen,
} from "../store";
import { type AttentionTarget, revealAttention } from "./attention";
import { Button } from "./ui";

function Action(props: { id: string; label: string; onPress: () => void }) {
  return (
    <Button
      testID={props.id}
      label={props.label}
      class="rounded-md px-2 py-1 hover:bg-secondary active:bg-secondary"
      textClass="text-[12px] font-medium text-primary"
      onPress={props.onPress}
    />
  );
}

export function AttentionStrip() {
  // Reveal only after the requested chat and its cards have mounted.
  const request = signal<{ kind: AttentionTarget } | null>(null);
  effect(() => {
    const target = request();
    if (target) revealAttention(target.kind);
  });

  const show = (kind: AttentionTarget) => {
    batch(() => {
      // Reveal the waiting card without moving keyboard focus to the composer.
      if (kind === "inbox" && !activeGates().length) {
        if (!openPendingSession()) showChat();
      } else {
        showChat();
      }
      request.set({ kind });
    });
  };

  return (
    <View class="flex-row flex-wrap items-center gap-1 px-3 pb-1 border-b border-border">
      <If when={pendingGateCount() > 0}>
        <Action
          id="attention-inbox"
          label={t("attention.inbox", { count: pendingGateCount() })}
          onPress={() => show("inbox")}
        />
      </If>
      <If when={sessionQueue().length > 0}>
        <Action
          id="attention-queue"
          label={t("attention.queue", { count: sessionQueue().length })}
          onPress={() => show("queue")}
        />
      </If>
      <View class="flex-1" />
      <If when={isStreamingActive()}>
        <Action id="host-stop-btn" label={t("composer.stop")} onPress={() => dispatch("miumiu::Stop")} />
      </If>
      <CommandMenu />
      <Action id="reset-layout-btn" label={t("attention.reset")} onPress={() => dispatch("miumiu::ResetLayout")} />
      <Action id="settings-btn" label={t("sidebar.settings")} onPress={() => dispatch(settingsOpen() ? "miumiu::CloseSettings" : "miumiu::OpenSettings")} />
    </View>
  );
}
