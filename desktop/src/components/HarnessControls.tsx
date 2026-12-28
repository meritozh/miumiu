import { Overlay, signal, Text, View, type ViewRef } from "nsh";
import { t } from "nsh/i18n";
import { modeChipLabel, modeHint, modeLabel, modeNotice } from "../harnessLabels";
import { activeSession, activeSessionExpired, candidates, changeAgent, changeMode, refreshCandidates } from "../store";
import { RUNTIME_MODES, type RuntimeMode } from "../watch";
import { CheckIcon } from "./Icons";
import { accentBlue } from "./ui";

/** Each harness's own default first (`null`), then the modes from the most asking. */
const MODE_CHOICES: readonly (RuntimeMode | null)[] = [null, ...RUNTIME_MODES];

const CHIP_CLASS =
  "flex-row items-center rounded-full border border-border bg-background px-3 py-1.5 hover:bg-secondary active:bg-secondary disabled:opacity-50";

const settings = () => activeSession()?.mode;

function OptionRow(props: {
  testID: string;
  title: string;
  hint: string;
  current: boolean;
  disabled?: boolean;
  onPress: () => void;
}) {
  return (
    <View
      testID={props.testID}
      role="button"
      accessibilityLabel={props.title}
      disabled={props.disabled}
      class={`flex-row items-center justify-between gap-2 rounded-lg px-2.5 py-2 disabled:opacity-60 ${
        props.current ? "bg-secondary" : "hover:bg-secondary/70"
      }`}
      onPress={props.onPress}
    >
      <View class="flex-1 gap-0.5">
        <Text class="text-[13px] font-medium text-foreground">{props.title}</Text>
        <Text class="text-[11px] text-muted-foreground">{props.hint}</Text>
      </View>
      <If when={props.current}>
        <CheckIcon size={14} color={accentBlue()} />
      </If>
    </View>
  );
}

/** The runtime mode the session's turns ask for when they name none, and whether they only read. */
export function ModePicker() {
  const open = signal(false);
  let anchor: ViewRef | undefined;
  const choose = (mode: RuntimeMode | null) => {
    open.set(false);
    void changeMode({ runtime: mode ?? activeSession()?.head.ceiling.runtime });
  };
  const togglePlan = () =>
    void changeMode({ interaction: settings()?.interaction === "plan" ? "default" : "plan" });

  return (
    <View>
      <View
        ref={(el) => {
          anchor = el;
        }}
        testID="mode-picker-btn"
        role="button"
        accessibilityLabel={t("harness.modePicker")}
        class={CHIP_CLASS}
        disabled={activeSessionExpired()}
        onPress={() => open.update((v) => !v)}
      >
        <Text class="text-[12px] font-medium text-foreground">{modeChipLabel(settings())}</Text>
      </View>
      <If when={open()}>
        <Overlay
          anchor={anchor}
          placement="top"
          align="end"
          offset={8}
          margin={12}
          onPressOutside={() => open.set(false)}
          onCancel={() => open.set(false)}
        >
          <View
            testID="mode-picker-popover"
            class="w-[330px] rounded-2xl border border-border bg-popover p-3 gap-1 shadow-lg"
          >
            <Text class="text-[11px] font-medium text-muted-foreground px-1 pb-1">
              {t("harness.runtimeModes")}
            </Text>
            <Text class="text-[11px] text-muted-foreground px-1">{t("harness.modeForkHint")}</Text>
            <Each of={MODE_CHOICES} key={(mode) => mode ?? "default"}>
              {(mode) => (
                <OptionRow
                  testID={`mode-option-${mode() ?? "default"}`}
                  title={modeLabel(mode())}
                  hint={modeHint(mode())}
                  current={(settings()?.runtime ?? null) === mode()}
                  onPress={() => choose(mode())}
                />
              )}
            </Each>
            <View class="border-t border-border mt-1 pt-1">
              <OptionRow
                testID="mode-plan-toggle"
                title={t("harness.plan")}
                hint={t("harness.planHint")}
                current={settings()?.interaction === "plan"}
                onPress={togglePlan}
              />
            </View>
            <Text testID="mode-picker-agents" class="text-[11px] text-muted-foreground px-1 pt-2">
              {t("harness.externalAgentsHint")}
            </Text>
          </View>
        </Overlay>
      </If>
    </View>
  );
}

export function HarnessPicker() {
  const open = signal(false);
  let anchor: ViewRef | undefined;
  const toggle = () => {
    const next = !open();
    open.set(next);
    if (next) void refreshCandidates();
  };
  const choose = (id: string) => {
    open.set(false);
    void changeAgent(id);
  };

  return (
    <View>
      <View
        ref={(el) => {
          anchor = el;
        }}
        testID="harness-picker-btn"
        role="button"
        accessibilityLabel={t("harness.harnessPicker")}
        class={CHIP_CLASS}
        disabled={activeSessionExpired()}
        onPress={toggle}
      >
        <Text class="text-[12px] font-medium text-foreground">{activeSession()?.head.agent ?? "builtin"}</Text>
      </View>
      <If when={open()}>
        <Overlay
          anchor={anchor}
          placement="top"
          align="end"
          offset={8}
          margin={12}
          onPressOutside={() => open.set(false)}
          onCancel={() => open.set(false)}
        >
          <View
            testID="harness-picker-popover"
            class="w-[330px] rounded-2xl border border-border bg-popover p-3 gap-1 shadow-lg"
          >
            <Text class="text-[11px] font-medium text-muted-foreground px-1 pb-1">
              {t("harness.harnesses")}
            </Text>
            <Text class="text-[11px] text-muted-foreground px-1">{t("harness.forkHint")}</Text>
            <Each of={candidates()} key={(c) => c.id}>
              {(candidate) => (
                <OptionRow
                  testID={`harness-option-${candidate().id}`}
                  title={candidate().id}
                  hint={t("harness.available")}
                  current={activeSession()?.head.agent === candidate().id}
                  onPress={() => choose(candidate().id)}
                />
              )}
            </Each>
          </View>
        </Overlay>
      </If>
    </View>
  );
}

/** Why the session's turns will not run as its settings ask, when they will not. */
export function ModeNotice() {
  return (
    <If when={modeNotice(activeSession())}>
      {(text) => (
        <Text testID="composer-mode-notice" class="text-[11px] text-muted-foreground flex-1 pr-3">
          {text()}
        </Text>
      )}
    </If>
  );
}
