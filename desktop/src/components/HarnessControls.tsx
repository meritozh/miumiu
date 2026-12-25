import { Overlay, signal, Text, View, type ViewRef } from "nsh";
import { t } from "nsh/i18n";
import {
  candidateStatus,
  harnessChipLabel,
  modeChipLabel,
  modeHint,
  modeLabel,
  modeNotice,
  RUNTIME_MODES,
} from "../harnessLabels";
import {
  activeSessionExpired,
  changeSessionHarness,
  harnessDecision,
  refreshHarnessDecision,
  sessionHarness,
} from "../store";
import type { RuntimeMode } from "../types";
import { CheckIcon } from "./Icons";
import { accentBlue } from "./ui";

/** Each harness's own default first (`null`), then the modes from the most asking. */
const MODE_CHOICES: readonly (RuntimeMode | null)[] = [null, ...RUNTIME_MODES];

const CHIP_CLASS =
  "flex-row items-center rounded-full border border-border bg-background px-3 py-1.5 hover:bg-secondary active:bg-secondary disabled:opacity-50";

const settings = () => sessionHarness()?.settings ?? null;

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
    void changeSessionHarness({ runtime_mode: mode });
  };
  const togglePlan = () =>
    void changeSessionHarness({ interaction_mode: settings()?.interaction_mode === "plan" ? null : "plan" });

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
            <Each of={MODE_CHOICES} key={(mode) => mode ?? "default"}>
              {(mode) => (
                <OptionRow
                  testID={`mode-option-${mode() ?? "default"}`}
                  title={modeLabel(mode())}
                  hint={modeHint(mode())}
                  current={(settings()?.runtime_mode ?? null) === mode()}
                  onPress={() => choose(mode())}
                />
              )}
            </Each>
            <View class="border-t border-border mt-1 pt-1">
              <OptionRow
                testID="mode-plan-toggle"
                title={t("harness.plan")}
                hint={t("harness.planHint")}
                current={settings()?.interaction_mode === "plan"}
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

/** The harness the session prefers, among those routing can choose and why one cannot run. */
export function HarnessPicker() {
  const open = signal(false);
  let anchor: ViewRef | undefined;
  const toggle = () => {
    const next = !open();
    open.set(next);
    if (next) refreshHarnessDecision();
  };
  const choose = (preference: string | null) => {
    open.set(false);
    void changeSessionHarness({ preference });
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
        <Text class="text-[12px] font-medium text-foreground">{harnessChipLabel(settings())}</Text>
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
            <OptionRow
              testID="harness-option-auto"
              title={t("harness.automatic")}
              hint={t("harness.automaticHint")}
              current={!settings()?.preference}
              onPress={() => choose(null)}
            />
            <Each of={harnessDecision()?.candidates ?? []} key={(c) => c.profile_id}>
              {(candidate) => (
                <OptionRow
                  testID={`harness-option-${candidate().profile_id}`}
                  title={candidate().profile_id}
                  hint={candidateStatus(candidate())}
                  current={settings()?.preference === candidate().profile_id}
                  disabled={!candidate().available}
                  onPress={() => choose(candidate().profile_id)}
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
    <If when={modeNotice(harnessDecision(), settings())}>
      {(text) => (
        <Text testID="composer-mode-notice" class="text-[11px] text-muted-foreground flex-1 pr-3">
          {text()}
        </Text>
      )}
    </If>
  );
}
