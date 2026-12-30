import { dispatch, registerComposer } from "../commands/registry";
import { Overlay, Scroll, signal, Text, View, type ViewRef } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import {
  activeProject,
  activeSessionExpired,
  activeSession,
  composerRoute,
  composerText,
  formatReasoningEffort,
  magpie,
  gatewayStatus,
  refreshModels,
  isStreamingActive,
  pendingAttachments,
  pickAttachments,
  removePendingAttachment,
  selectableModels,
  selectedModel,
  selectedModelSupportsReasoning,
  sendMessage,
  sending,
  setModelAndEffort,
} from "../store";
import type { ModelInfo, ReasoningEffort } from "../types";
import {
  ArrowUpIcon,
  CheckIcon,
  CloseIcon,
  CloudModelIcon,
  FileDocIcon,
  PlusIcon,
  StopIcon,
} from "./Icons";
import { AgentOptionPickers, HarnessPicker, MemoryPicker, ModeNotice, ModePicker } from "./HarnessControls";
import { accentBlue, Button, IconButton, PillOption } from "./ui";

export function Composer() {
  const pickerOpen = signal(false);
  let pickerButtonRef: ViewRef | undefined;

  const showPicker = () => !activeSession() || activeSession()?.head.agent === "builtin";
  const displayEffort = () => {
    const effort = composerRoute()?.reasoningEffort;
    return effort && (activeSession() || selectedModel()?.reasoning.includes(effort)) ? effort : null;
  };
  const displayModelName = () =>
    selectedModel()?.name ??
    composerRoute()?.model ??
    (selectableModels().length ? t("composer.selectModel") : t("composer.configureModel"));
  const hasPayload = () =>
    composerText().trim().length > 0 || pendingAttachments().length > 0;

  const handleSelectModel = (m: ModelInfo) => {
    const currentEffort = composerRoute()?.reasoningEffort ?? null;
    const nextEffort = !activeSession() && currentEffort && !m.reasoning.includes(currentEffort)
      ? null
      : currentEffort;
    void setModelAndEffort(m.id, nextEffort);
  };

  const handleSelectEffort = (effort: ReasoningEffort) => {
    const activeModel = selectedModel();
    if (activeModel) void setModelAndEffort(activeModel.id, effort);
    pickerOpen.set(false);
  };

  return (
    <View class="px-8 pb-5 pt-2 bg-background items-center">
      <View class="w-full max-w-[760px]">
        <View class="rounded-2xl border border-border bg-card px-4 py-3 gap-3 shadow-sm">
          <If when={activeSessionExpired()}>
            <Text testID="composer-blocked-reason" class="text-[12px] text-muted-foreground">
              {t("composer.expired")}
            </Text>
          </If>

          <If when={pendingAttachments().length > 0}>
            <View class="flex-row flex-wrap gap-1.5">
              <Each of={pendingAttachments()} key={(a) => a.path}>
                {(att) => (
                  <View
                    testID={`pending-attachment-${att().name}`}
                    class="flex-row items-center gap-1.5 rounded-lg border border-border bg-secondary px-2.5 py-1"
                  >
                    <FileDocIcon size={12} />
                    <Text class="text-[12px] text-foreground">{att().name}</Text>
                    <IconButton
                      accessibilityLabel={t("composer.removeAttachment", { name: att().name })}
                      class="p-0.5 rounded hover:bg-background"
                      onPress={() => removePendingAttachment(att().path)}
                    >
                      <CloseIcon size={11} />
                    </IconButton>
                  </View>
                )}
              </Each>
            </View>
          </If>

          <Input
            ref={registerComposer}
            testID="composer-input"
            placeholder={t("composer.placeholder")}
            disabled={activeSessionExpired()}
            multiline={true}
            submitBehavior="submit"
            value={composerText()}
            onChange={(e) => composerText.set(e.value)}
            onSubmit={() => void sendMessage()}
            class="min-h-[38px] max-h-[160px] text-[14px] text-foreground"
          />

          <View class="flex-row items-center justify-between pt-0.5">
            <IconButton
              testID="attach-btn"
              accessibilityLabel={t("composer.attach")}
              class="w-7 h-7 rounded-full items-center justify-center hover:bg-secondary active:bg-secondary disabled:opacity-50"
              disabled={activeSessionExpired()}
              onPress={() => void pickAttachments()}
            >
              <PlusIcon size={16} />
            </IconButton>

            <View class="flex-row flex-wrap flex-1 justify-end items-center gap-2">
              <ModePicker />
              <HarnessPicker />
              <AgentOptionPickers />
              <MemoryPicker />
              <If when={showPicker()}>
                <View
                  ref={(el) => {
                    pickerButtonRef = el;
                  }}
                  testID="model-picker-btn"
                  role="button"
                  accessibilityLabel={t("composer.modelPicker")}
                  class="flex-row items-center gap-1.5 rounded-full border border-border bg-background px-3 py-1.5 hover:bg-secondary active:bg-secondary"
                  onPress={() => pickerOpen.update((open) => !open)}
                >
                  <CloudModelIcon size={14} />
                  <Text class="text-[12px] font-medium text-foreground">{displayModelName()}</Text>
                  <If when={selectedModelSupportsReasoning()}>
                    <Text testID="composer-effort-label" class="text-[12px] text-muted-foreground">
                      {formatReasoningEffort(displayEffort())}
                    </Text>
                  </If>
                </View>
              </If>

              <If
                when={isStreamingActive()}
                else={
                  <IconButton
                    testID="send-btn"
                    accessibilityLabel={t("composer.send")}
                    class={`w-8 h-8 rounded-full items-center justify-center ${
                      hasPayload() && !activeSessionExpired() ? "bg-primary" : "bg-[#93B4FA] dark:bg-[#1E3A5F]"
                    }`}
                    disabled={activeSessionExpired() || sending()}
                    onPress={() => void sendMessage()}
                  >
                    <ArrowUpIcon size={15} color="#ffffff" />
                  </IconButton>
                }
              >
                <IconButton
                  testID="stop-btn"
                  accessibilityLabel={t("composer.stop")}
                  class="w-8 h-8 rounded-full bg-destructive items-center justify-center"
                  onPress={() => dispatch("miumiu::Stop")}
                >
                  <StopIcon size={13} color="#ffffff" />
                </IconButton>
              </If>
            </View>
          </View>
        </View>

        <View class="flex-row items-center justify-end min-h-[18px] mt-1.5 pl-1 pr-1">
          <ModeNotice />
          <If when={activeProject()}>
            {(proj) => (
              <Text testID="active-project-caption" class="text-[11px] text-muted-foreground">
                {proj().name}
              </Text>
            )}
          </If>
        </View>
      </View>

      <If when={showPicker() && pickerOpen()}>
        <Overlay
          anchor={pickerButtonRef}
          placement="top"
          align="end"
          offset={8}
          margin={12}
          onPressOutside={() => pickerOpen.set(false)}
          onCancel={() => pickerOpen.set(false)}
        >
          <View
            testID="model-picker-popover"
            class="w-[310px] rounded-2xl border border-border bg-popover p-3 gap-3 shadow-lg"
          >
            <If when={selectedModelSupportsReasoning()}>
              <View class="gap-1.5 pb-2 border-b border-border">
                <Text class="text-[11px] font-medium text-muted-foreground px-1">
                  {t("composer.reasoningEffort")}
                </Text>
                <View class="flex-row items-center gap-1 rounded-lg bg-secondary p-1">
                  <Each of={selectedModel()?.reasoning ?? []} key={(opt) => opt}>
                    {(opt) => {
                      const label = () => formatReasoningEffort(opt());
                      return (
                        <PillOption
                          testID={`effort-${opt()}`}
                          label={label()}
                          accessibilityLabel={t("composer.effortA11y", { effort: label() })}
                          active={composerRoute()?.reasoningEffort === opt()}
                          class="flex-1 items-center py-1 rounded-md"
                          idleClass="hover:bg-background/60"
                          onPress={() => handleSelectEffort(opt())}
                        />
                      );
                    }}
                  </Each>
                </View>
              </View>
            </If>

            <View class="gap-1">
              <View class="flex-row items-center justify-between px-1">
                <Text class="text-[11px] font-medium text-muted-foreground">{t("composer.models")}</Text>
                <Button testID="model-refresh" label={t("magpie.refresh")} onPress={() => void refreshModels()} />
              </View>
              <If when={magpie()?.connection !== "online" || !selectableModels().length}>
                <Text class="text-[12px] text-muted-foreground">{gatewayStatus(magpie())}</Text>
              </If>
              <If
                when={selectableModels().length > 0}
                else={
                  <View class="gap-2.5 p-1">
                    <Button
                      testID="model-picker-open-settings-btn"
                      label={t("composer.configureInSettings")}
                      class="rounded-lg bg-primary px-3 py-1.5 items-center"
                      textClass="text-[12px] font-medium text-white"
                      onPress={() => {
                        pickerOpen.set(false);
                        dispatch("miumiu::OpenSettings");
                      }}
                    />
                  </View>
                }
              >
                <Scroll class="max-h-[240px]" scrollbar={true}>
                  <View class="gap-1">
                    <Each of={selectableModels()} key={(m) => m.id}>
                      {(m) => {
                        const isCurrent = () =>
                          selectedModel()?.id === m().id;
                        return (
                          <View
                            testID={`model-option-${m().id}`}
                            role="button"
                            accessibilityLabel={m().name}
                            class={`flex-row items-center justify-between rounded-lg px-2.5 py-2 ${
                              isCurrent() ? "bg-secondary" : "hover:bg-secondary/70"
                            }`}
                            onPress={() => {
                              handleSelectModel(m());
                              pickerOpen.set(false);
                            }}
                          >
                            <View class="flex-1 pr-2">
                              <Text class="text-[13px] font-medium text-foreground">
                                {m().name}
                              </Text>
                              <Text class="text-[11px] text-muted-foreground">
                                {m().owner}
                              </Text>
                            </View>
                            <If when={isCurrent()}>
                              <CheckIcon size={14} color={accentBlue()} />
                            </If>
                          </View>
                        );
                      }}
                    </Each>
                  </View>
                </Scroll>
              </If>
            </View>
          </View>
        </Overlay>
      </If>
    </View>
  );
}
