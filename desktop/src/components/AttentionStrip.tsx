import { CommandMenu } from "../commands/Palette";
import { dispatch, inboxOpen } from "../commands/registry";
import { batch, effect, Overlay, Scroll, signal, Text, View, type ViewRef } from "nsh";
import { t } from "nsh/i18n";
import {
  gateReveal,
  inboxTriage,
  openGate,
  isStreamingActive,
  openNextGate,
  showChat,
  pendingGateCount,
  sessionQueue,
  settingsOpen,
} from "../store";
import { cancelGateReveal, revealGate, revealQueue } from "./attention";
import type { TriageRow } from "../inboxTriage";
import { Button } from "./ui";

function Action(props: { buttonRef?: (node: ViewRef) => void; id: string; label: string; onPress: () => void }) {
  return (
    <Button
      buttonRef={props.buttonRef}
      testID={props.id}
      label={props.label}
      class="rounded-md px-2 py-1 hover:bg-secondary active:bg-secondary"
      textClass="text-[12px] font-medium text-primary"
      onPress={props.onPress}
    />
  );
}

function kindLabel(row: TriageRow) {
  switch (row.kind) {
    case "approval": return t("inbox.approval");
    case "question": return t("inbox.question");
    case "confirmEffect": return t("reconcile.title", { claim: row.preview });
  }
}

function TriageSection(props: { id: string; heading: string; rows: TriageRow[] }) {
  return (
    <If when={props.rows.length > 0}>
      <View testID={props.id} class="gap-1">
        <Text class="px-2 py-1 text-[12px] font-semibold text-muted-foreground">{props.heading}</Text>
        <Each of={props.rows} key={({ locator }) => JSON.stringify(locator)}>
          {row => {
            const title = () => row().title || t("session.untitled");
            return (
              <View
                testID={`inbox-triage-row-${row().locator.gateId}`}
                role="button"
                accessibilityLabel={t("inbox.triage.a11y", { title: title() })}
                class="rounded-lg p-2 gap-1 hover:bg-secondary active:bg-secondary"
                onPress={() => {
                  inboxOpen.set(false);
                  openGate(row().locator);
                }}
              >
                <View class="flex-row items-center gap-2">
                  <Text class="flex-1 line-clamp-1 text-[13px] font-medium text-foreground">{title()}</Text>
                  <If when={row().projectName}>
                    {name => <Text class="max-w-[108px] line-clamp-1 rounded bg-secondary px-1 text-[11px]">{name()}</Text>}
                  </If>
                </View>
                <Text class="line-clamp-1 text-[12px] text-primary">{kindLabel(row())}</Text>
                <If when={row().childSession}>
                  {id => <Text class="line-clamp-1 text-[11px] text-muted-foreground">{t("inbox.child", { id: id() })}</Text>}
                </If>
                <Text class="line-clamp-1 text-[12px] text-muted-foreground">{row().preview}</Text>
              </View>
            );
          }}
        </Each>
      </View>
    </If>
  );
}

export function AttentionStrip() {
  let inboxAnchor: ViewRef | undefined;
  const closeInbox = () => inboxOpen.set(false);
  const toggleInbox = () => {
    if (pendingGateCount() > 1) return inboxOpen.update(open => !open);
    closeInbox();
    if (!openNextGate()) showChat();
  };

  effect(() => {
    const req = gateReveal();
    if (req) revealGate(req.key);
    else cancelGateReveal();
  });

  const queueReveal = signal(0);
  effect(() => {
    if (queueReveal()) revealQueue();
  });
  const showQueue = () => batch(() => {
    showChat();
    queueReveal.update(n => n + 1);
  });

  return (
    <View class="flex-row flex-wrap items-center gap-1 px-3 pb-1 border-b border-border">
      <If when={pendingGateCount() > 0}>
        <Action
          id="attention-inbox"
          buttonRef={node => { inboxAnchor = node; }}
          label={t("attention.inbox", { count: pendingGateCount() })}
          onPress={toggleInbox}
        />
      </If>
      <If when={inboxOpen() && pendingGateCount() > 1}>
        <Overlay
          anchor={inboxAnchor}
          placement="bottom"
          align="start"
          offset={8}
          margin={12}
          onPressOutside={closeInbox}
          onCancel={closeInbox}
        >
          <View testID="inbox-triage" class="w-[360px] rounded-2xl border border-border bg-popover p-3 gap-2 shadow-lg">
            <Scroll class="max-h-[340px]" scrollbar={true}>
              <TriageSection id="inbox-triage-requests" heading={t("inbox.triage.requests")} rows={inboxTriage().requests} />
              <TriageSection id="inbox-triage-verify" heading={t("inbox.triage.verify")} rows={inboxTriage().verify} />
            </Scroll>
          </View>
        </Overlay>
      </If>
      <If when={sessionQueue().length > 0}>
        <Action
          id="attention-queue"
          label={t("attention.queue", { count: sessionQueue().length })}
          onPress={showQueue}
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
