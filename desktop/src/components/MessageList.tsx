import { colorScheme, Image, Scroll, signal, Text, View } from "nsh";
import { Input, TextView } from "nsh/base";
import {
  activeSessionId,
  activeWorkspaceRoot,
  cancelEditTurn,
  chatRoute,
  copiedId,
  copyMessageText,
  editingRunId,
  editingText,
  expandedWorkedRuns,
  forkFromTurn,
  formatElapsedSeconds,
  hasConfiguredProvider,
  imageDataUrls,
  isStreamingActive,
  openArtifact,
  settingsOpen,
  startEditTurn,
  streamingAttachments,
  streamingElapsedSec,
  streamingPromptText,
  streamingReasoning,
  streamingText,
  streamingTools,
  submitEditTurn,
  toggleWorkedRun,
  turns,
} from "../store";
import type { ArtifactRef, AttachmentRef, ConversationItemRecord, EnrichedTurn } from "../types";
import {
  CheckIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CopyIcon,
  EditIcon,
  FileDocIcon,
  ForkIcon,
} from "./Icons";

function accentBlue(): string {
  return colorScheme() === "dark" ? "#0A84FF" : "#007AFF";
}

function userPromptOf(turn: EnrichedTurn): { text: string; attachments: AttachmentRef[] } {
  for (const item of turn.items) {
    if (item.content.type === "user_message") {
      return {
        text: item.content.text,
        attachments: item.content.attachments ?? [],
      };
    }
  }
  return { text: "", attachments: [] };
}

function assistantTextOf(turn: EnrichedTurn): string {
  return turn.items
    .filter(
      (it): it is ConversationItemRecord & { content: { type: "assistant_message"; text: string } } =>
        it.content.type === "assistant_message",
    )
    .map((it) => it.content.text)
    .join("\n\n");
}

function processItemsOf(turn: EnrichedTurn): ConversationItemRecord[] {
  return turn.items.filter(
    (it) => it.content.type !== "user_message" && it.content.type !== "assistant_message",
  );
}

function AttachmentBadge(props: { att: AttachmentRef }) {
  return (
    <View class="flex-row items-center gap-1 rounded-md border border-border bg-background/80 px-2 py-0.5">
      <FileDocIcon size={12} />
      <Text class="text-[11px] text-foreground">{props.att.name || props.att.path}</Text>
    </View>
  );
}

function ArtifactChip(props: { artifact: ArtifactRef; testID: string }) {
  return (
    <View
      testID={props.testID}
      role="button"
      accessibilityLabel={`Open ${props.artifact.name}`}
      class="flex-row items-center gap-1.5 rounded-lg px-2 py-1 hover:bg-secondary active:bg-secondary self-start"
      onPress={() => void openArtifact(props.artifact.path, false)}
    >
      <FileDocIcon size={14} color={accentBlue()} />
      <Text class="text-[13px] font-medium text-[#007AFF] dark:text-[#0A84FF]">
        {props.artifact.name}
      </Text>
    </View>
  );
}

function ImageArtifactCard(props: { artifact: ArtifactRef; testID: string }) {
  const dataUrl = () => imageDataUrls()[props.artifact.path] ?? null;

  return (
    <View
      testID={props.testID}
      role="button"
      accessibilityLabel={`Preview ${props.artifact.name}`}
      class="rounded-2xl overflow-hidden border border-border bg-secondary/40 self-start max-w-[340px]"
      onPress={() => void openArtifact(props.artifact.path, false)}
    >
      <If
        when={dataUrl()}
        else={
          <View class="w-[320px] h-[160px] items-center justify-center px-4">
            <Text class="text-[12px] text-muted-foreground">
              {props.artifact.name}
            </Text>
          </View>
        }
      >
        {(src) => (
          <Image
            src={src()}
            style={{ width: 320, height: 210, objectFit: "cover" }}
          />
        )}
      </If>
    </View>
  );
}

function TurnRow(props: { turn: EnrichedTurn }) {
  const user = () => userPromptOf(props.turn);
  const assistantText = () => assistantTextOf(props.turn);
  const processItems = () => processItemsOf(props.turn);
  const fileArtifacts = () => (props.turn.artifacts ?? []).filter((a) => !a.isImage);
  const imageArtifacts = () => (props.turn.artifacts ?? []).filter((a) => a.isImage);
  const isEditing = () => editingRunId() === props.turn.runId;
  const workedLabel = () => {
    const sec = formatElapsedSeconds(props.turn.elapsedMs);
    if (sec) return `Worked for ${sec}`;
    return processItems().length > 0 ? "Work details" : "";
  };
  const workedExpanded = () => Boolean(expandedWorkedRuns()[props.turn.runId]);
  const copyUserKey = () => `user:${props.turn.runId}`;
  const copyAssistantKey = () => `assistant:${props.turn.runId}`;

  return (
    <View class="gap-4">
      {/* User Prompt Section (Right-aligned) */}
      <If when={user().text.length > 0 || user().attachments.length > 0}>
        <View class="items-end gap-1.5">
          <If
            when={isEditing()}
            else={
              <View class="items-end gap-1.5 max-w-[80%]">
                <View
                  testID={`user-bubble-${props.turn.runId}`}
                  class="rounded-2xl bg-secondary px-4 py-2.5 gap-2"
                >
                  <If when={user().attachments.length > 0}>
                    <View class="flex-row flex-wrap gap-1.5">
                      <Each of={user().attachments} key={(att) => att.path}>
                        {(att) => <AttachmentBadge att={att()} />}
                      </Each>
                    </View>
                  </If>
                  <If when={user().text.length > 0}>
                    <Text class="text-[14px] leading-[1.45] text-foreground">
                      {user().text}
                    </Text>
                  </If>
                </View>

                <View class="flex-row items-center gap-1 pr-1">
                  <View
                    testID={`edit-turn-${props.turn.runId}`}
                    role="button"
                    accessibilityLabel="Edit message"
                    class="p-1.5 rounded-md hover:bg-secondary active:bg-secondary"
                    onPress={() => startEditTurn(props.turn, user().text)}
                  >
                    <EditIcon size={13} />
                  </View>
                  <View
                    testID={`copy-user-${props.turn.runId}`}
                    role="button"
                    accessibilityLabel="Copy message"
                    class="p-1.5 rounded-md hover:bg-secondary active:bg-secondary"
                    onPress={() => void copyMessageText(copyUserKey(), user().text)}
                  >
                    <If when={copiedId() === copyUserKey()} else={<CopyIcon size={13} />}>
                      <CheckIcon size={13} color={accentBlue()} />
                    </If>
                  </View>
                </View>
              </View>
            }
          >
            <View class="w-full max-w-[620px] rounded-2xl border border-ring bg-card p-3 gap-2.5">
              <Input
                testID="edit-turn-input"
                multiline={true}
                value={editingText()}
                onChange={(e) => editingText.set(e.value)}
                onSubmit={() => void submitEditTurn(props.turn)}
                class="min-h-[64px] text-[14px] text-foreground"
              />
              <View class="flex-row items-center justify-end gap-2">
                <View
                  testID="edit-cancel-btn"
                  role="button"
                  accessibilityLabel="Cancel edit"
                  class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
                  onPress={() => cancelEditTurn()}
                >
                  <Text class="text-[12px] text-foreground">Cancel</Text>
                </View>
                <View
                  testID="edit-resubmit-btn"
                  role="button"
                  accessibilityLabel="Save and Resubmit"
                  class="rounded-lg bg-[#007AFF] dark:bg-[#0A84FF] px-3 py-1.5"
                  onPress={() => void submitEditTurn(props.turn)}
                >
                  <Text class="text-[12px] font-medium text-white">
                    Save & Resubmit
                  </Text>
                </View>
              </View>
            </View>
          </If>
        </View>
      </If>

      {/* Assistant Turn Section (Left-aligned) */}
      <If
        when={
          workedLabel().length > 0 ||
          assistantText().length > 0 ||
          (props.turn.artifacts?.length ?? 0) > 0 ||
          Boolean(props.turn.error)
        }
      >
        <View class="items-start gap-2.5 w-full">
          {/* Worked for Xs > collapsible toggle */}
          <If when={workedLabel().length > 0}>
            <View class="gap-1.5 w-full">
              <View
                testID={`worked-toggle-${props.turn.runId}`}
                role="button"
                accessibilityLabel={workedLabel()}
                class="flex-row items-center gap-1 py-0.5 self-start"
                onPress={() => toggleWorkedRun(props.turn.runId)}
              >
                <Text class="text-[12px] font-medium text-muted-foreground">
                  {workedLabel()}
                </Text>
                <If when={workedExpanded()} else={<ChevronRightIcon size={12} />}>
                  <ChevronDownIcon size={12} />
                </If>
              </View>

              <If when={workedExpanded()}>
                <View
                  testID={`worked-details-${props.turn.runId}`}
                  class="rounded-xl border border-border bg-secondary/50 px-3.5 py-2.5 gap-2 w-full"
                >
                  <If when={processItems().length === 0}>
                    <Text class="text-[12px] text-muted-foreground">
                      Completed in {formatElapsedSeconds(props.turn.elapsedMs) || "<1s"}
                    </Text>
                  </If>
                  <Each of={processItems()} key={(it) => it.itemId}>
                    {(item) => {
                      const c = item().content;
                      if (c.type === "reasoning") {
                        return (
                          <Text class="text-[12px] text-muted-foreground leading-[1.45]">
                            {c.text}
                          </Text>
                        );
                      }
                      if (c.type === "tool_call") {
                        return (
                          <View class="flex-row items-center gap-2">
                            <Text class="text-[12px] font-medium text-foreground">
                              {c.tool_name}
                            </Text>
                            <If when={c.summary.length > 0}>
                              <Text class="line-clamp-1 text-[12px] text-muted-foreground flex-1">
                                {c.summary}
                              </Text>
                            </If>
                          </View>
                        );
                      }
                      if (c.type === "command") {
                        return (
                          <Text class="text-[12px] font-mono text-muted-foreground">
                            $ {c.command}
                          </Text>
                        );
                      }
                      if (c.type === "notice") {
                        return (
                          <Text class="text-[12px] text-muted-foreground">
                            {c.text}
                          </Text>
                        );
                      }
                      if (c.type === "workflow") {
                        return (
                          <Text class="text-[12px] text-muted-foreground">
                            Workflow: {c.name}
                          </Text>
                        );
                      }
                      return <View />;
                    }}
                  </Each>
                </View>
              </If>
            </View>
          </If>

          {/* Assistant Markdown Response */}
          <If when={assistantText().length > 0}>
            <View class="w-full">
              <TextView
                markdown={assistantText()}
                options={{ streaming: false }}
                selectable={true}
                links="report"
                onLinkPress={(e) => {
                  const raw = e.url.trim();
                  const withoutScheme = raw.replace(/^file:\/\//i, "");
                  const clean = withoutScheme.split("#")[0];
                  let decoded = clean;
                  try {
                    decoded = decodeURIComponent(clean);
                  } catch {
                    decoded = clean.replace(/%20/g, " ");
                  }
                  const wsRoot = activeWorkspaceRoot().replace(/\/+$/, "");
                  const wsResolved =
                    !decoded.startsWith("/") && wsRoot && wsRoot !== "."
                      ? `${wsRoot}/${decoded}`
                      : null;
                  const match = (props.turn.artifacts ?? []).find(
                    (a) =>
                      a.exists &&
                      (a.path === raw ||
                        a.path === clean ||
                        a.path === decoded ||
                        (wsResolved !== null && a.path === wsResolved) ||
                        a.name === raw ||
                        a.name === decoded ||
                        (!decoded.startsWith("/") && a.path.endsWith(`/${decoded}`))),
                  );
                  if (match) {
                    void openArtifact(match.path, false);
                  }
                }}
              />
            </View>
          </If>

          {/* Error banner if turn failed */}
          <If when={props.turn.error}>
            {(err) => (
              <View class="rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2">
                <Text class="text-[12px] text-destructive">{err()}</Text>
              </View>
            )}
          </If>

          {/* Clickable File Artifact Chips */}
          <If when={fileArtifacts().length > 0}>
            <View class="flex-row flex-wrap items-center gap-2">
              <Each of={fileArtifacts()} key={(art) => art.path}>
                {(art, idx) => (
                  <ArtifactChip
                    artifact={art()}
                    testID={`artifact-file-${props.turn.runId}-${idx()}`}
                  />
                )}
              </Each>
            </View>
          </If>

          {/* Image Preview Cards */}
          <If when={imageArtifacts().length > 0}>
            <View class="gap-2.5 pt-0.5">
              <Each of={imageArtifacts()} key={(art) => art.path}>
                {(art, idx) => (
                  <ImageArtifactCard
                    artifact={art()}
                    testID={`artifact-image-${props.turn.runId}-${idx()}`}
                  />
                )}
              </Each>
            </View>
          </If>

          {/* Bottom-left Assistant Actions: Copy + Fork */}
          <View class="flex-row items-center gap-1 pt-0.5">
            <View
              testID={`copy-assistant-${props.turn.runId}`}
              role="button"
              accessibilityLabel="Copy response"
              class="p-1.5 rounded-md hover:bg-secondary active:bg-secondary"
              onPress={() => void copyMessageText(copyAssistantKey(), assistantText())}
            >
              <If when={copiedId() === copyAssistantKey()} else={<CopyIcon size={14} />}>
                <CheckIcon size={14} color={accentBlue()} />
              </If>
            </View>
            <View
              testID={`fork-turn-${props.turn.runId}`}
              role="button"
              accessibilityLabel="Fork conversation"
              class="p-1.5 rounded-md hover:bg-secondary active:bg-secondary"
              onPress={() => void forkFromTurn(props.turn)}
            >
              <ForkIcon size={14} />
            </View>
          </View>
        </View>
      </If>
    </View>
  );
}

function LiveStreamingTurn() {
  const detailsExpanded = signal(false);

  return (
    <If when={isStreamingActive()}>
      <View class="gap-4">
        <View class="items-end">
          <View class="rounded-2xl bg-secondary px-4 py-2.5 max-w-[80%] gap-2">
            <If when={streamingAttachments().length > 0}>
              <View class="flex-row flex-wrap gap-1.5">
                <Each of={streamingAttachments()} key={(att) => att.path}>
                  {(att) => <AttachmentBadge att={att()} />}
                </Each>
              </View>
            </If>
            <If when={streamingPromptText().length > 0}>
              <Text class="text-[14px] leading-[1.45] text-foreground">
                {streamingPromptText()}
              </Text>
            </If>
          </View>
        </View>

        <View class="items-start gap-2.5 w-full">
          <View
            testID="worked-streaming-toggle"
            role="button"
            accessibilityLabel="Working status"
            class="flex-row items-center gap-1 py-0.5"
            onPress={() => detailsExpanded.update((v) => !v)}
          >
            <Text class="text-[12px] font-medium text-muted-foreground">
              {`Working... ${streamingElapsedSec()}s`}
            </Text>
            <If when={detailsExpanded()} else={<ChevronRightIcon size={12} />}>
              <ChevronDownIcon size={12} />
            </If>
          </View>

          <If when={detailsExpanded()}>
            <View class="rounded-xl border border-border bg-secondary/50 px-3.5 py-2.5 gap-2 w-full">
              <If when={streamingReasoning().length > 0}>
                <Text class="text-[12px] text-muted-foreground leading-[1.45]">
                  {streamingReasoning()}
                </Text>
              </If>
              <Each of={streamingTools()} key={(t, idx) => `${t.id}-${idx}`}>
                {(tool) => (
                  <Text class="text-[12px] text-foreground">
                    {tool().name}{tool().summary ? `: ${tool().summary}` : ""}
                  </Text>
                )}
              </Each>
            </View>
          </If>

          <If when={streamingText().length > 0}>
            <View class="w-full">
              <TextView
                markdown={streamingText()}
                options={{ streaming: true }}
                selectable={true}
              />
            </View>
          </If>
        </View>
      </View>
    </If>
  );
}

export function MessageList() {
  return (
    <Scroll
      class="flex-1 bg-background"
      contentClass="px-8 py-6"
      scrollbar={true}
    >
      <View class="w-full max-w-[760px] self-center gap-6">
        <If when={turns().length === 0 && !isStreamingActive()}>
          <If
            when={Boolean(chatRoute())}
            else={
              <View class="py-20 items-center justify-center gap-3">
                <Text class="text-[18px] font-semibold text-foreground">
                  How can MiuMiu help?
                </Text>
                <Text class="text-[13px] text-muted-foreground">
                  {hasConfiguredProvider()
                    ? "No chat model selected yet. Pick a model below or set a default in Settings."
                    : "No model provider configured yet. Set one up in Settings to start chatting."}
                </Text>
                <View
                  testID="open-settings-cta"
                  role="button"
                  accessibilityLabel="Open Settings"
                  class="rounded-xl bg-[#007AFF] dark:bg-[#0A84FF] px-4 py-2 mt-1"
                  onPress={() => settingsOpen.set(true)}
                >
                  <Text class="text-[13px] font-semibold text-white">
                    Open Settings
                  </Text>
                </View>
              </View>
            }
          >
            <View class="py-20 items-center justify-center gap-2">
              <Text class="text-[18px] font-semibold text-foreground">
                How can MiuMiu help?
              </Text>
              <Text class="text-[13px] text-muted-foreground">
                {activeSessionId() ? "Send a message below to begin." : "Create or select a chat."}
              </Text>
            </View>
          </If>
        </If>

        <Each of={turns()} key={(t) => t.runId}>
          {(turn) => <TurnRow turn={turn()} />}
        </Each>

        <LiveStreamingTurn />
      </View>
    </Scroll>
  );
}
