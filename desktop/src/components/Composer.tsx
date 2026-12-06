import { Overlay, Scroll, signal, Text, View, type ViewRef } from "nsh";
import { Input } from "nsh/base";
import {
  activeProject,
  cancelActiveRun,
  chatRoute,
  composerText,
  formatReasoningEffort,
  hasConfiguredProvider,
  isStreamingActive,
  pendingAttachments,
  pickAttachments,
  removePendingAttachment,
  selectableModels,
  selectedModelSummary,
  selectedModelSupportsReasoning,
  sendMessage,
  setModelAndEffort,
  settingsOpen,
} from "../store";
import type { ModelSummary, ReasoningEffort } from "../types";
import {
  ArrowUpIcon,
  CheckIcon,
  CloseIcon,
  CloudModelIcon,
  FileDocIcon,
  PlusIcon,
  StopIcon,
} from "./Icons";

const EFFORT_OPTIONS: { value: ReasoningEffort; label: string }[] = [
  { value: "low", label: "Low" },
  { value: "medium", label: "Medium" },
  { value: "high", label: "High" },
  { value: "max", label: "Max" },
];

export function Composer() {
  const pickerOpen = signal(false);
  let pickerButtonRef: ViewRef | undefined;

  const displayModelName = () =>
    selectedModelSummary()?.info.name ??
    chatRoute()?.model ??
    (hasConfiguredProvider() ? "Select model" : "Configure model");
  const hasPayload = () =>
    composerText().trim().length > 0 || pendingAttachments().length > 0;

  const handleSelectModel = (m: ModelSummary) => {
    const effort = m.info.capabilities.reasoning
      ? chatRoute()?.reasoningEffort ?? "high"
      : null;
    void setModelAndEffort(m.info.provider, m.info.id, effort);
  };

  const handleSelectEffort = (effort: ReasoningEffort) => {
    const activeModel = selectedModelSummary();
    if (!activeModel) return;
    void setModelAndEffort(activeModel.info.provider, activeModel.info.id, effort);
  };

  return (
    <View class="px-8 pb-5 pt-2 bg-background items-center">
      <View class="w-full max-w-[760px]">
        {/* Floating Composer Card */}
        <View class="rounded-2xl border border-border bg-card px-4 py-3 gap-3 shadow-sm">
          {/* Pending Attachments */}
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
                    <View
                      role="button"
                      accessibilityLabel={`Remove ${att().name}`}
                      class="p-0.5 rounded hover:bg-background"
                      onPress={() => removePendingAttachment(att().path)}
                    >
                      <CloseIcon size={11} />
                    </View>
                  </View>
                )}
              </Each>
            </View>
          </If>

          {/* Multiline Prompt Input */}
          <Input
            testID="composer-input"
            placeholder="Ask MiuMiu to do something"
            multiline={true}
            submitBehavior="submit"
            value={composerText()}
            onChange={(e) => composerText.set(e.value)}
            onSubmit={() => void sendMessage()}
            class="min-h-[38px] max-h-[160px] text-[14px] text-foreground"
          />

          {/* Composer Footer Row (+ attach on left; Model+Effort & Send/Stop on right; NO microphone) */}
          <View class="flex-row items-center justify-between pt-0.5">
            <View
              testID="attach-btn"
              role="button"
              accessibilityLabel="Attach files"
              class="w-7 h-7 rounded-full items-center justify-center hover:bg-secondary active:bg-secondary"
              onPress={() => void pickAttachments()}
            >
              <PlusIcon size={16} />
            </View>

            <View class="flex-row items-center gap-2">
              {/* Model & ReasoningEffort Pill */}
              <View
                ref={(el) => {
                  pickerButtonRef = el;
                }}
                testID="model-picker-btn"
                role="button"
                accessibilityLabel="Select model and reasoning effort"
                class="flex-row items-center gap-1.5 rounded-full border border-border bg-background px-3 py-1.5 hover:bg-secondary active:bg-secondary"
                onPress={() => pickerOpen.update((open) => !open)}
              >
                <CloudModelIcon size={14} />
                <Text class="text-[12px] font-medium text-foreground">
                  {displayModelName()}
                </Text>
                <If when={selectedModelSupportsReasoning()}>
                  <Text
                    testID="composer-effort-label"
                    class="text-[12px] text-muted-foreground"
                  >
                    {formatReasoningEffort(chatRoute()?.reasoningEffort)}
                  </Text>
                </If>
              </View>

              {/* Send or Stop Circular Button */}
              <If
                when={isStreamingActive()}
                else={
                  <View
                    testID="send-btn"
                    role="button"
                    accessibilityLabel="Send message"
                    class={`w-8 h-8 rounded-full items-center justify-center ${
                      hasPayload()
                        ? "bg-[#007AFF] dark:bg-[#0A84FF]"
                        : "bg-[#93B4FA] dark:bg-[#1E3A5F]"
                    }`}
                    onPress={() => void sendMessage()}
                  >
                    <ArrowUpIcon size={15} color="#ffffff" />
                  </View>
                }
              >
                <View
                  testID="stop-btn"
                  role="button"
                  accessibilityLabel="Stop response"
                  class="w-8 h-8 rounded-full bg-destructive items-center justify-center"
                  onPress={() => void cancelActiveRun()}
                >
                  <StopIcon size={13} color="#ffffff" />
                </View>
              </If>
            </View>
          </View>
        </View>

        {/* Active Project Caption below bottom-right corner of composer */}
        <View class="flex-row items-center justify-end min-h-[18px] mt-1.5 pr-1">
          <If when={activeProject()}>
            {(proj) => (
              <Text
                testID="active-project-caption"
                class="text-[11px] text-muted-foreground"
              >
                {proj().name}
              </Text>
            )}
          </If>
        </View>
      </View>

      {/* Model & ReasoningEffort Popover Overlay */}
      <If when={pickerOpen()}>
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
                  Reasoning Effort
                </Text>
                <View class="flex-row items-center gap-1 rounded-lg bg-secondary p-1">
                  <Each of={EFFORT_OPTIONS} key={(opt) => opt.value}>
                    {(opt) => {
                      const active = () =>
                        chatRoute()?.reasoningEffort === opt().value;
                      return (
                        <View
                          testID={`effort-${opt().value}`}
                          role="button"
                          accessibilityLabel={`Reasoning effort ${opt().label}`}
                          class={`flex-1 items-center py-1 rounded-md ${
                            active()
                              ? "bg-[#007AFF] dark:bg-[#0A84FF]"
                              : "hover:bg-background/60"
                          }`}
                          onPress={() => handleSelectEffort(opt().value)}
                        >
                          <Text
                            class={`text-[12px] font-medium ${
                              active() ? "text-white" : "text-foreground"
                            }`}
                          >
                            {opt().label}
                          </Text>
                        </View>
                      );
                    }}
                  </Each>
                </View>
              </View>
            </If>

            <View class="gap-1">
              <Text class="text-[11px] font-medium text-muted-foreground px-1">
                Models
              </Text>
              <If
                when={selectableModels().length > 0}
                else={
                  <View class="gap-2.5 p-1">
                    <Text class="text-[12px] text-muted-foreground">
                      No model providers configured yet.
                    </Text>
                    <View
                      testID="model-picker-open-settings-btn"
                      role="button"
                      accessibilityLabel="Configure in Settings"
                      class="rounded-lg bg-[#007AFF] dark:bg-[#0A84FF] px-3 py-1.5 items-center"
                      onPress={() => {
                        pickerOpen.set(false);
                        settingsOpen.set(true);
                      }}
                    >
                      <Text class="text-[12px] font-medium text-white">
                        Configure in Settings
                      </Text>
                    </View>
                  </View>
                }
              >
                <Scroll class="max-h-[240px]" scrollbar={true}>
                  <View class="gap-1">
                    <Each
                      of={selectableModels()}
                      key={(m) => `${m.info.provider}:${m.info.id}`}
                    >
                      {(m) => {
                        const isCurrent = () =>
                          selectedModelSummary()?.info.provider === m().info.provider &&
                          selectedModelSummary()?.info.id === m().info.id;
                        return (
                          <View
                            testID={`model-option-${m().info.id}`}
                            role="button"
                            accessibilityLabel={m().info.name}
                            class={`flex-row items-center justify-between rounded-lg px-2.5 py-2 ${
                              isCurrent()
                                ? "bg-secondary"
                                : "hover:bg-secondary/70"
                            }`}
                            onPress={() => {
                              handleSelectModel(m());
                              pickerOpen.set(false);
                            }}
                          >
                            <View class="flex-1 pr-2">
                              <Text class="text-[13px] font-medium text-foreground">
                                {m().info.name}
                              </Text>
                              <Text class="text-[11px] text-muted-foreground">
                                {m().info.provider}
                              </Text>
                            </View>
                            <If when={isCurrent()}>
                              <CheckIcon size={14} color="#007AFF" />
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
