import { dispatch } from "../commands/registry";
import { bridge } from "../bridge";
import { Image, type JSX, resource, Scroll, Text, View } from "nsh";
import { Input, TextView } from "nsh/base";
import { t } from "nsh/i18n";
import {
  activeSessionExpired,
  activeSession,
  activeSessionId,
  activeWorkspaceRoot,
  cancelEditTurn,
  copiedId,
  copyMessageText,
  editingRunId,
  editingText,
  expandedWorkedRuns,
  forkFromTurn,
  formatElapsedSeconds,
  formatSeconds,
  gatewayStatus,
  magpie,
  selectableModels,
  selectedModel,
  imageDataUrls,
  isStreamingActive,
  openArtifact,
  startEditTurn,
  streamingElapsedSec,
  streamingText,
  loadOlder,
  olderBefore,
  submitEditTurn,
  toggleWorkedRun,
  turns,
} from "../store";
import type {
  ArtifactRef,
  SessionImage,
  ConversationItemRecord,
  EnrichedTurn,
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
import { ApprovalCards } from "./ApprovalCards";
import { QueuedInputs } from "./QueuedInputs";
import { accentBlue, Button, IconButton } from "./ui";

function userPromptOf(turn: EnrichedTurn) {
  const inputs = turn.items.flatMap(it => it.content.type === "user_message" ? [it.content] : []);
  const images = new Map<string, SessionImage>();
  for (const input of inputs) {
    for (const image of input.attachments) images.set(image.blob, image);
  }
  return { text: inputs.map(item => item.text).join("\n"), attachments: [...images.values()] };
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
      (a.path === raw ||
        a.path === clean ||
        a.path === decoded ||
        (wsResolved !== null && a.path === wsResolved) ||
        a.name === raw ||
        a.name === decoded ||
        (!decoded.startsWith("/") && a.path.endsWith(`/${decoded}`))),
  );
}

function SentImage(props: { image: SessionImage }) {
  const src = resource<string, string | null>(activeSessionId, id => bridge.sessionImage(id, props.image));
  return (
    <If
      when={src.state() === "ready" ? src() : null}
      else={
        <Text class="text-[12px] text-muted-foreground">
          {src.loading() ? t("chat.turn.attachedImage") : t("errors.imagePreview")}
        </Text>
      }
    >
      {(url) => (
        <Image
          testID={`sent-image-${props.image.blob}`}
          accessibilityLabel={t("chat.turn.attachedImage")}
          src={url()}
          onError={() => src.mutate(null)}
          style={{ width: 280, height: 184, objectFit: "contain" }}
        />
      )}
    </If>
  );
}

function UserPromptBubble(props: { text: string; attachments: SessionImage[]; testID?: string }) {
  return (
    <View testID={props.testID} class="rounded-2xl bg-secondary px-4 py-2.5 gap-2">
      <Each of={props.attachments} key={(image) => image.blob}>
        {(image) => <SentImage image={image()} />}
      </Each>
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

function TurnRow(props: { turn: EnrichedTurn }) {
  const user = () => userPromptOf(props.turn);
  const assistantText = () => assistantTextOf(props.turn);
  const noticeItems = () =>
    props.turn.items.filter(
      (it): it is ConversationItemRecord & {
        content: { type: "notice"; text: string };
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
                  <IconButton
                    testID={`edit-turn-${props.turn.runId}`}
                    accessibilityLabel={t("chat.turn.edit")}
                    disabled={props.turn.before === null || user().attachments.length > 0}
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

          <If when={props.turn.interruption}>
            {(reason) => <Text class="text-[12px] text-muted-foreground">{t(`chat.turn.${reason()}`)}</Text>}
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
              disabled={props.turn.end === null}
              onPress={() => void forkFromTurn(props.turn)}
            >
              <ForkIcon size={14} />
            </IconButton>
          </View>
        </View>
      </If>
    </View>
  );
}

function LiveStreamingTurn() {
  return (
    <If when={isStreamingActive() || streamingText().length > 0}>
      <View class="gap-4">
        <View class="items-start gap-2.5 w-full">
          <Text class="text-[12px] text-muted-foreground">
            {t("chat.streaming.working", { duration: formatSeconds(streamingElapsedSec()) })}
          </Text>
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
    if (selectedModel() || (activeSession() && activeSession()?.head.agent !== "builtin")) {
      return activeSessionId() ? t("chat.empty.sendBelow") : t("chat.empty.createOrSelect");
    }
    return selectableModels().length ? t("chat.empty.noModel") : gatewayStatus(magpie());
  };

  return (
    <Scroll class="flex-1 bg-background" contentClass="px-8 py-6" scrollbar={true}>
      <View class="w-full max-w-[760px] self-center gap-6">
        <If when={activeSessionExpired()}>
          <View testID="expired-session-placeholder" class="py-20 items-center justify-center gap-2">
            <Text class="text-[16px] font-semibold text-foreground">{t("chat.expired.title")}</Text>
            <Text class="text-[13px] text-muted-foreground">{t("chat.expired.body")}</Text>
          </View>
        </If>

        <If when={!activeSessionExpired() && turns().length === 0 && !isStreamingActive()}>
          <View class="py-20 items-center justify-center gap-3">
            <MiuMiuIcon size={56} />
            <Text class="text-[18px] font-semibold text-foreground">{t("chat.empty.title")}</Text>
            <Text class="text-[13px] text-muted-foreground">{emptySubtitle()}</Text>
            <If when={!selectedModel() && (!activeSession() || activeSession()?.head.agent === "builtin")}>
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
          <If when={olderBefore() !== null}>
            <Button testID="load-older" label={t("chat.older")} onPress={() => void loadOlder()} />
          </If>
          <Each of={turns()} key={(t) => t.runId}>
            {(turn) => <TurnRow turn={turn()} />}
          </Each>

          <LiveStreamingTurn />
          <QueuedInputs />
          <ApprovalCards />
        </If>
      </View>
    </Scroll>
  );
}
