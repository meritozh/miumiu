import { Overlay, Scroll, signal, Text, View, type ViewRef } from "nsh";
import { t } from "nsh/i18n";
import { shownOptionValue } from "../agentOptions";
import { optionLabels, modeChipLabel, modeHint, modeLabel, modeNotice } from "../harnessLabels";
import {
  activeSession, activeSessionExpired, agentOptions, setAgentOption, candidates, changeAgent, changeSessionMemory, changeMode,
  composerMemory, incognitoAvailable, refreshCandidates, runtimeModes,
} from "../store";
import type { SessionMemory } from "../bridge";
import type { AgentOption, AgentOptionValue, RuntimeMode } from "../watch";
import { CheckIcon, IncognitoIcon, MemoryIcon } from "./Icons";
import { accentBlue } from "./ui";

const CHIP_CLASS =
  "flex-row items-center rounded-full border border-border bg-background px-3 py-1.5 hover:bg-secondary active:bg-secondary disabled:opacity-50";

const settings = () => activeSession()?.mode;

function OptionRow(props: {
  testID: string;
  title: string;
  hint?: string;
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
        <If when={props.hint}><Text class="text-[11px] text-muted-foreground">{props.hint}</Text></If>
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
            <Each of={[null, ...runtimeModes()]} key={(mode) => mode ?? "default"}>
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

export function MemoryPicker() {
  const open = signal(false);
  let anchor: ViewRef | undefined;
  const choose = (memory: SessionMemory) => {
    open.set(false);
    void changeSessionMemory(memory);
  };
  return (
    <If when={incognitoAvailable()}>
      <View>
        <View
          ref={(el) => { anchor = el; }}
          testID="memory-picker-btn"
          role="button"
          accessibilityLabel={t("harness.memoryPicker")}
          class={`${CHIP_CLASS} gap-1.5`}
          disabled={activeSessionExpired()}
          onPress={() => open.update((v) => !v)}
        >
          <If when={composerMemory() === "off"} else={<MemoryIcon size={14} />}>
            <IncognitoIcon size={14} />
            <Text testID="memory-incognito-label" class="text-[12px] font-medium text-foreground">
              {t("harness.memory.off")}
            </Text>
          </If>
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
            <View testID="memory-picker-popover" class="w-[330px] rounded-2xl border border-border bg-popover p-3 gap-1 shadow-lg">
              <OptionRow
                testID="memory-option-on"
                title={t("harness.memory.on")}
                hint={t("harness.memory.onHint")}
                current={composerMemory() === "profile"}
                disabled={activeSession()?.head.memory === false}
                onPress={() => choose("profile")}
              />
              <OptionRow
                testID="memory-option-off"
                title={t("harness.memory.off")}
                hint={t("harness.memory.offHint")}
                current={composerMemory() === "off"}
                onPress={() => choose("off")}
              />
              <Text class="text-[11px] text-muted-foreground px-1 pt-2">{t("harness.memoryForkHint")}</Text>
            </View>
          </Overlay>
        </If>
      </View>
    </If>
  );
}

export function AgentOptionPickers() {
  return (
    <Each of={agentOptions()?.options ?? []} key={opt => `${activeSession()?.head.id}:${opt.id}`}>
      {opt => <AgentOptionPicker option={opt()} />}
    </Each>
  );
}

function AgentOptionPicker(props: { option: AgentOption }) {
  const open = signal(false);
  let anchor: ViewRef | undefined;
  const chosen = () => {
    const values = activeSession()?.agentOptions;
    return values && Object.hasOwn(values, props.option.id) ? values[props.option.id] : undefined;
  };
  const label = () => shownOptionValue(props.option, chosen(), optionLabels());
  const close = () => open.set(false);
  const choose = (value: AgentOptionValue | null) => {
    close();
    void setAgentOption(props.option.id, value);
  };
  const rows = (): { id: string; title: string; current: boolean; value: AgentOptionValue }[] => {
    const current = chosen();
    if ("toggle" in props.option.value) {
      return [true, false].map(toggle => ({
        id: String(toggle), title: toggle ? optionLabels().on : optionLabels().off,
        current: !!current && "toggle" in current && current.toggle === toggle,
        value: { toggle },
      }));
    }
    return props.option.choices.map(({ value, name }) => ({
      id: value, title: name, current: !!current && "choice" in current && current.choice === value,
      value: { choice: value },
    }));
  };
  return (
    <View>
      <View ref={el => { anchor = el; }} testID={`agent-option-${props.option.id}`} role="button"
        accessibilityLabel={t("harness.agentOption.a11y", { name: props.option.name, value: label() })}
        class={CHIP_CLASS} disabled={activeSessionExpired()} onPress={() => open.set(!open())}>
        <Text class="text-[12px] font-medium text-foreground line-clamp-1 max-w-[180px]">{label()}</Text>
      </View>
      <If when={open()}>
        <Overlay anchor={anchor} placement="top" align="end" offset={8} margin={12}
          onPressOutside={close} onCancel={close}>
          <View class="w-[330px] rounded-2xl border border-border bg-popover p-3 gap-1 shadow-lg">
            <Text class="text-[13px] font-medium text-foreground">{props.option.name}</Text>
            <Text class="text-[11px] text-muted-foreground">{t("harness.agentOption.hint")}</Text>
            <OptionRow testID={`agent-option-unset-${props.option.id}`} title={t("harness.agentOption.unset")}
              hint={t("harness.agentOption.unsetHint")} current={!chosen()} onPress={() => choose(null)} />
            <Scroll class="max-h-[240px]" scrollbar={true}>
              <Each of={rows()} key={row => row.id}>
                {row => (
                  <OptionRow testID={`agent-option-choice-${props.option.id}-${row().id}`}
                    title={row().title} current={row().current} onPress={() => choose(row().value)} />
                )}
              </Each>
            </Scroll>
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
