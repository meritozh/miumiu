import { dispatch } from "../commands/registry";
import { Image, type JSX, Scroll, signal, Text, View } from "nsh";
import { Input, TextView } from "nsh/base";
import { t } from "nsh/i18n";
import {
  activeSessionExpired,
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
  formatSeconds,
  hasConfiguredProvider,
  imageDataUrls,
  isStreamingActive,
  openArtifact,
  replyToTopic,
  selectedTopicFilterId,
  selectTopicFilter,
  startEditTurn,
  streamingAttachments,
  streamingElapsedSec,
  streamingPromptText,
  streamingReasoning,
  streamingText,
  streamingTools,
  streamingWait,
  submitEditTurn,
  toggleWorkedRun,
  topicById,
  turns,
  visibleTurns,
} from "../store";
import type {
  ArtifactRef,
  AttachmentRef,
  ConversationItemRecord,
  EnrichedTurn,
  StreamingToolEntry,
} from "../types";
import {
  CheckIcon,
  ChevronDownIcon,
  ChevronRightIcon,
  CopyIcon,
  EditIcon,
  FileDocIcon,
  ForkIcon,
  MiuMiuIcon,
} from "./Icons";
import { waitLabel } from "../harnessLabels";
import { ApprovalCards } from "./ApprovalCards";
import { ProjectionCard } from "./ProjectionCard";
import { QueuedInputs } from "./QueuedInputs";
import { ReconcileCard } from "./ReconcileCard";
import { accentBlue, Button, IconButton } from "./ui";

function userPromptOf(turn: EnrichedTurn): { text: string; attachments: AttachmentRef[] } {
  const user = turn.items.find((it) => it.content.type === "user_message");
  return user?.content.type === "user_message"
    ? { text: user.content.text, attachments: user.content.attachments ?? [] }
    : { text: "", attachments: [] };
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

function matchArtifactForUrl(rawUrl: string, artifacts: ArtifactRef[]): ArtifactRef | undefined {
  const raw = rawUrl.trim();
  const clean = raw.replace(/^file:\/\//i, "").split("#")[0];
  let decoded = clean;
  try {
    decoded = decodeURIComponent(clean);
  } catch {
    decoded = clean.replace(/%20/g, " ");
  }
  const wsRoot = activeWorkspaceRoot().replace(/\/+$/, "");
  const wsResolved = !decoded.startsWith("/") && wsRoot && wsRoot !== "." ? `${wsRoot}/${decoded}` : null;
  return artifacts.find(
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
}

/** A live "working" row: the model's step, or a tool call with what it touches. */
function streamingRowText(row: StreamingToolEntry): string {
  if (row.step !== undefined) return t("chat.streaming.progress", { step: row.step });
  const name = row.name ?? t("chat.streaming.unnamedTool");
  const text = row.summary ? t("chat.streaming.tool", { name, summary: row.summary }) : name;
  return row.failed ? t("chat.streaming.failed", { row: text }) : text;
}

function UserPromptBubble(props: { text: string; attachments: AttachmentRef[]; testID?: string }) {
  return (
    <View testID={props.testID} class="rounded-2xl bg-secondary px-4 py-2.5 gap-2">
      <If when={props.attachments.length > 0}>
        <View class="flex-row flex-wrap gap-1.5">
          <Each of={props.attachments} key={(att) => att.path}>
            {(att) => (
              <View class="flex-row items-center gap-1 rounded-md border border-border bg-background/80 px-2 py-0.5">
                <FileDocIcon size={12} />
                <Text class="text-[11px] text-foreground">{att().name || att().path}</Text>
              </View>
            )}
          </Each>
        </View>
      </If>
      <If when={props.text.length > 0}>
        <Text class="text-[14px] leading-[1.45] text-foreground">{props.text}</Text>
      </If>
    </View>
  );
}

function CopyIconButton(props: { testID: string; copyKey: string; text: string; label: string; size: number }) {
  return (
    <IconButton
      testID={props.testID}
      accessibilityLabel={props.label}
      onPress={() => void copyMessageText(props.copyKey, props.text)}
    >
      <If when={copiedId() === props.copyKey} else={<CopyIcon size={props.size} />}>
        <CheckIcon size={props.size} color={accentBlue()} />
      </If>
    </IconButton>
  );
}

function WorkedSection(props: {
  toggleTestID: string;
  detailsTestID?: string;
  label: string;
  expanded: boolean;
  onToggle: () => void;
  children?: JSX.Element;
}) {
  return (
    <View class="gap-1.5 w-full">
      <View
        testID={props.toggleTestID}
        role="button"
        accessibilityLabel={props.label}
        class="flex-row items-center gap-1 py-0.5 self-start"
        onPress={props.onToggle}
      >
        <Text class="text-[12px] font-medium text-muted-foreground">{props.label}</Text>
        <If when={props.expanded} else={<ChevronRightIcon size={12} />}>
          <ChevronDownIcon size={12} />
        </If>
      </View>
      <If when={props.expanded}>
        <View
          testID={props.detailsTestID}
          class="rounded-xl border border-border bg-secondary/50 px-3.5 py-2.5 gap-2 w-full"
        >
          {props.children}
        </View>
      </If>
    </View>
  );
}

function ProcessItemRow(props: { item: ConversationItemRecord }) {
  const c = props.item.content;
  if (c.type === "reasoning") {
    return <Text class="text-[12px] text-muted-foreground leading-[1.45]">{c.text}</Text>;
  }
  if (c.type === "tool_call") {
    return (
      <View class="flex-row items-center gap-2">
        <Text class="text-[12px] font-medium text-foreground">{c.tool_name}</Text>
        <If when={c.summary.length > 0}>
          <Text class="line-clamp-1 text-[12px] text-muted-foreground flex-1">{c.summary}</Text>
        </If>
      </View>
    );
  }
  if (c.type === "notice") {
    return <Text class="text-[12px] text-muted-foreground">{c.text}</Text>;
  }
  return <View />;
}

function ImageArtifactCard(props: { artifact: ArtifactRef; testID: string }) {
  const dataUrl = () => imageDataUrls()[props.artifact.path] ?? null;
  return (
    <View
      testID={props.testID}
      role="button"
      accessibilityLabel={t("chat.turn.previewImage", { name: props.artifact.name })}
      class="rounded-2xl overflow-hidden border border-border bg-secondary/40 self-start max-w-[340px]"
      onPress={() => void openArtifact(props.artifact.path, false)}
    >
      <If
        when={dataUrl()}
        else={
          <View class="w-[320px] h-[160px] items-center justify-center px-4">
            <Text class="text-[12px] text-muted-foreground">{props.artifact.name}</Text>
          </View>
        }
      >
        {(src) => <Image src={src()} style={{ width: 320, height: 210, objectFit: "cover" }} />}
      </If>
    </View>
  );
}

function TurnTopicBadge(props: { runId: string; topicId: string }) {
  const label = () => {
    const t = topicById()[props.topicId];
    return t?.title || props.topicId;
  };
  const active = () => selectedTopicFilterId() === props.topicId;
  return (
    <View
      testID={`turn-topic-badge-${props.runId}`}
      role="button"
      accessibilityLabel={t("chat.turn.topicBadgeA11y", { title: label() })}
      class={`flex-row items-center gap-1 rounded-full border px-2 py-0.5 self-start ${
        active()
          ? "border-primary bg-primary/15"
          : "border-border bg-secondary/70 hover:bg-secondary"
      }`}
      onPress={() => selectTopicFilter(props.topicId)}
    >
      <Text class="text-[11px] font-medium text-foreground">{label()}</Text>
    </View>
  );
}

function TurnRow(props: { turn: EnrichedTurn }) {
  const user = () => userPromptOf(props.turn);
  const userItem = () => props.turn.items.find((it) => it.content.type === "user_message");
  const assistantItem = () =>
    [...props.turn.items].reverse().find((it) => it.content.type === "assistant_message");
  const assistantText = () => assistantTextOf(props.turn);
  const noticeItems = () =>
    props.turn.items.filter(
      (it): it is ConversationItemRecord & {
        content: { type: "notice"; level: "info" | "warning" | "error"; text: string };
      } => it.content.type === "notice",
    );
  const processItems = () =>
    props.turn.items.filter(
      (it) =>
        it.content.type !== "user_message" &&
        it.content.type !== "assistant_message" &&
        it.content.type !== "notice",
    );
  const fileArtifacts = () => (props.turn.artifacts ?? []).filter((a) => !a.isImage);
  const imageArtifacts = () => (props.turn.artifacts ?? []).filter((a) => a.isImage);
  const isEditing = () => editingRunId() === props.turn.runId;
  const workedLabel = () => {
    const duration = formatElapsedSeconds(props.turn.elapsedMs);
    if (duration) return t("chat.worked.for", { duration });
    return processItems().length > 0 ? t("chat.worked.details") : "";
  };

  return (
    <View class="gap-4">
      <If when={props.turn.topicId}>
        {(tid) => <TurnTopicBadge runId={props.turn.runId} topicId={tid()} />}
      </If>

      <If when={user().text.length > 0 || user().attachments.length > 0}>
        <View class="items-end gap-1.5">
          <If
            when={isEditing()}
            else={
              <View class="items-end gap-1.5 max-w-[80%]">
                <UserPromptBubble
                  testID={`user-bubble-${props.turn.runId}`}
                  text={user().text}
                  attachments={user().attachments}
                />
                <View class="flex-row items-center gap-1 pr-1">
                  <If when={props.turn.topicId || userItem()}>
                    <Button
                      testID={`reply-user-${props.turn.runId}`}
                      label={t("chat.turn.reply")}
                      accessibilityLabel={t("chat.turn.replyA11y")}
                      class="rounded-md px-1.5 py-0.5 hover:bg-secondary"
                      textClass="text-[11px] text-muted-foreground"
                      onPress={() =>
                        replyToTopic(
                          props.turn.topicId,
                          userItem()?.itemId,
                          user().text.slice(0, 32),
                        )
                      }
                    />
                  </If>
                  <IconButton
                    testID={`edit-turn-${props.turn.runId}`}
                    accessibilityLabel={t("chat.turn.edit")}
                    onPress={() => startEditTurn(props.turn, user().text)}
                  >
                    <EditIcon size={13} />
                  </IconButton>
                  <CopyIconButton
                    testID={`copy-user-${props.turn.runId}`}
                    copyKey={`user:${props.turn.runId}`}
                    text={user().text}
                    label={t("chat.turn.copyMessage")}
                    size={13}
                  />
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
                <Button
                  testID="edit-cancel-btn"
                  label={t("common.cancel")}
                  accessibilityLabel={t("chat.turn.cancelEditA11y")}
                  class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
                  textClass="text-[12px] text-foreground"
                  onPress={() => cancelEditTurn()}
                />
                <Button
                  testID="edit-resubmit-btn"
                  label={t("chat.turn.resubmit")}
                  accessibilityLabel={t("chat.turn.resubmitA11y")}
                  class="rounded-lg bg-primary px-3 py-1.5"
                  textClass="text-[12px] font-medium text-white"
                  onPress={() => void submitEditTurn(props.turn)}
                />
              </View>
            </View>
          </If>
        </View>
      </If>

      <If when={noticeItems().length > 0}>
        <View class="gap-2 w-full">
          <Each of={noticeItems()} key={(it) => it.itemId}>
            {(notice) => (
              <View
                testID={`notice-card-${notice().itemId}`}
                class="rounded-xl border border-border bg-secondary/60 px-3.5 py-2.5 gap-2"
              >
                <Text class="text-[13px] leading-[1.45] text-foreground">
                  {notice().content.text}
                </Text>
                <View class="flex-row items-center justify-end">
                  <Button
                    testID={`reply-notice-${notice().itemId}`}
                    label={t("chat.turn.replyToTopic")}
                    accessibilityLabel={t("chat.turn.noticeReplyA11y")}
                    class="rounded-md border border-border bg-background px-2 py-0.5 hover:bg-secondary"
                    textClass="text-[11px] font-medium text-foreground"
                    onPress={() =>
                      replyToTopic(
                        props.turn.topicId,
                        notice().itemId,
                        notice().content.text.slice(0, 32),
                      )
                    }
                  />
                </View>
              </View>
            )}
          </Each>
        </View>
      </If>

      <If
        when={
          workedLabel().length > 0 ||
          assistantText().length > 0 ||
          (props.turn.artifacts?.length ?? 0) > 0 ||
          Boolean(props.turn.error)
        }
      >
        <View class="items-start gap-2.5 w-full">
          <If when={workedLabel().length > 0}>
            <WorkedSection
              toggleTestID={`worked-toggle-${props.turn.runId}`}
              detailsTestID={`worked-details-${props.turn.runId}`}
              label={workedLabel()}
              expanded={Boolean(expandedWorkedRuns()[props.turn.runId])}
              onToggle={() => toggleWorkedRun(props.turn.runId)}
            >
              <If when={processItems().length === 0}>
                <Text class="text-[12px] text-muted-foreground">
                  {t("chat.worked.completedIn", { duration: formatElapsedSeconds(props.turn.elapsedMs ?? 0) })}
                </Text>
              </If>
              <Each of={processItems()} key={(it) => it.itemId}>
                {(item) => <ProcessItemRow item={item()} />}
              </Each>
            </WorkedSection>
          </If>

          <If when={assistantText().length > 0}>
            <View class="w-full">
              <TextView
                markdown={assistantText()}
                options={{ streaming: false }}
                selectable={true}
                links="report"
                onLinkPress={(e) => {
                  const match = matchArtifactForUrl(e.url, props.turn.artifacts ?? []);
                  if (match) void openArtifact(match.path, false);
                }}
              />
            </View>
          </If>

          <If when={props.turn.error}>
            {(err) => (
              <View class="rounded-lg border border-destructive/40 bg-destructive/10 px-3 py-2">
                <Text class="text-[12px] text-destructive">{err()}</Text>
              </View>
            )}
          </If>

          <If when={fileArtifacts().length > 0}>
            <View class="flex-row flex-wrap items-center gap-2">
              <Each of={fileArtifacts()} key={(art) => art.path}>
                {(art, idx) => (
                  <View
                    testID={`artifact-file-${props.turn.runId}-${idx()}`}
                    role="button"
                    accessibilityLabel={t("common.open", { name: art().name })}
                    class="flex-row items-center gap-1.5 rounded-lg px-2 py-1 hover:bg-secondary active:bg-secondary self-start"
                    onPress={() => void openArtifact(art().path, false)}
                  >
                    <FileDocIcon size={14} color={accentBlue()} />
                    <Text class="text-[13px] font-medium text-primary">{art().name}</Text>
                  </View>
                )}
              </Each>
            </View>
          </If>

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

          <View class="flex-row items-center gap-1 pt-0.5">
            <CopyIconButton
              testID={`copy-assistant-${props.turn.runId}`}
              copyKey={`assistant:${props.turn.runId}`}
              text={assistantText()}
              label={t("chat.turn.copyResponse")}
              size={14}
            />
            <IconButton
              testID={`fork-turn-${props.turn.runId}`}
              accessibilityLabel={t("chat.turn.fork")}
              onPress={() => void forkFromTurn(props.turn)}
            >
              <ForkIcon size={14} />
            </IconButton>
            <If when={props.turn.topicId || assistantItem()}>
              <Button
                testID={`reply-assistant-${props.turn.runId}`}
                label={t("chat.turn.replyToTopic")}
                accessibilityLabel={t("chat.turn.replyAssistantA11y")}
                class="rounded-md px-2 py-0.5 hover:bg-secondary"
                textClass="text-[11px] text-muted-foreground"
                onPress={() =>
                  replyToTopic(
                    props.turn.topicId,
                    assistantItem()?.itemId,
                    assistantText().slice(0, 32),
                  )
                }
              />
            </If>
          </View>
        </View>
      </If>
    </View>
  );
}

function LiveStreamingTurn() {
  const detailsExpanded = signal(false);
  // While the session's queue holds the message, the label says what it waits for.
  const label = () => {
    const waits = streamingWait();
    return waits ? waitLabel(waits) : t("chat.streaming.working", { duration: formatSeconds(streamingElapsedSec()) });
  };
  return (
    <If when={isStreamingActive()}>
      <View class="gap-4">
        <View class="items-end">
          <View class="max-w-[80%]">
            <UserPromptBubble text={streamingPromptText()} attachments={streamingAttachments()} />
          </View>
        </View>

        <View class="items-start gap-2.5 w-full">
          <WorkedSection
            toggleTestID="worked-streaming-toggle"
            label={label()}
            expanded={detailsExpanded()}
            onToggle={() => detailsExpanded.update((v) => !v)}
          >
            <If when={streamingReasoning().length > 0}>
              <Text class="text-[12px] text-muted-foreground leading-[1.45]">
                {streamingReasoning()}
              </Text>
            </If>
            <Each of={streamingTools()} key={(t, idx) => `${t.id}-${idx}`}>
              {(tool) => (
                <Text class={tool().failed ? "text-[12px] text-destructive" : "text-[12px] text-foreground"}>
                  {streamingRowText(tool())}
                </Text>
              )}
            </Each>
          </WorkedSection>

          <If when={streamingText().length > 0}>
            <View class="w-full">
              <TextView markdown={streamingText()} options={{ streaming: true }} selectable={true} />
            </View>
          </If>
        </View>
      </View>
    </If>
  );
}

export function MessageList() {
  const emptySubtitle = () => {
    if (chatRoute()) {
      return activeSessionId() ? t("chat.empty.sendBelow") : t("chat.empty.createOrSelect");
    }
    return hasConfiguredProvider() ? t("chat.empty.noModel") : t("chat.empty.noProvider");
  };

  return (
    <Scroll class="flex-1 bg-background" contentClass="px-8 py-6" scrollbar={true}>
      <View class="w-full max-w-[760px] self-center gap-6">
        <If when={selectedTopicFilterId()}>
          {(filterId) => (
            <View
              testID="topic-filter-banner"
              class="flex-row items-center justify-between rounded-xl border border-primary/30 bg-primary/10 px-3.5 py-2"
            >
              <Text class="text-[12px] font-medium text-foreground">
                {t("chat.topicFilter.viewing", { title: topicById()[filterId()]?.title ?? filterId() })}
              </Text>
              <Button
                testID="clear-topic-filter-btn"
                label={t("chat.topicFilter.showAll")}
                class="rounded-md border border-border bg-background px-2 py-0.5 hover:bg-secondary"
                textClass="text-[11px] text-foreground"
                onPress={() => selectTopicFilter(null)}
              />
            </View>
          )}
        </If>

        <If when={activeSessionExpired()}>
          <View testID="expired-session-placeholder" class="py-20 items-center justify-center gap-2">
            <Text class="text-[16px] font-semibold text-foreground">{t("chat.expired.title")}</Text>
            <Text class="text-[13px] text-muted-foreground">{t("chat.expired.body")}</Text>
          </View>
        </If>

        <If when={!activeSessionExpired() && visibleTurns().length === 0 && !isStreamingActive()}>
          <View class="py-20 items-center justify-center gap-3">
            <MiuMiuIcon size={56} />
            <Text class="text-[18px] font-semibold text-foreground">{t("chat.empty.title")}</Text>
            <Text class="text-[13px] text-muted-foreground">{emptySubtitle()}</Text>
            <If when={!chatRoute()}>
              <Button
                testID="open-settings-cta"
                label={t("chat.empty.openSettings")}
                class="rounded-xl bg-primary px-4 py-2 mt-1"
                textClass="text-[13px] font-semibold text-white"
                onPress={() => dispatch("miumiu::OpenSettings")}
              />
            </If>
          </View>
        </If>

        <If when={!activeSessionExpired()}>
          <Each of={visibleTurns()} key={(t) => t.runId}>
            {(turn) => <TurnRow turn={turn()} />}
          </Each>

          <LiveStreamingTurn />
          <QueuedInputs />
          <ApprovalCards />
          <ReconcileCard />
          <ProjectionCard />
        </If>
      </View>
    </Scroll>
  );
}
