import { type JSX, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { bridge } from "../bridge";
import {
  activeProject,
  activeWorkspaceRoot,
  focusTopicId,
  inspectorOpen,
  isStreamingActive,
  openArtifact,
  refreshWorkspaceFiles,
  replyToTopic,
  selectedTopicFilterId,
  selectTopicFilter,
  sessionArtifacts,
  sessionRunActivity,
  sessionTopics,
  streamingElapsedSec,
  updateTopic,
  workspaceFileQuery,
  workspaceFiles,
} from "../store";
import type { TopicRecord, TopicStatus } from "../types";
import { FileDocIcon } from "./Icons";
import { accentBlue, Button } from "./ui";

const TOPIC_STATUS_LABELS: Record<TopicStatus, string> = {
  active: "Active",
  waiting_user: "Needs reply",
  suspended: "Suspended",
  resolved: "Resolved",
};

function resolveWorkspacePath(file: string): string {
  if (file.startsWith("/")) return file;
  const root = activeWorkspaceRoot().replace(/\/+$/, "");
  return root && root !== "." ? `${root}/${file}` : file;
}

function Section(props: { title: string; class?: string; children?: JSX.Element }) {
  return (
    <View class={props.class ?? "gap-1.5"}>
      <Text class="text-[11px] font-semibold text-muted-foreground">{props.title}</Text>
      {props.children}
    </View>
  );
}

function TopicInspectorCard(props: { topic: TopicRecord }) {
  const editingWs = signal(false);
  const wsDraft = signal(props.topic.workspaceRoot ?? "");
  const isFocus = () => focusTopicId() === props.topic.topicId;
  const isFiltered = () => selectedTopicFilterId() === props.topic.topicId;
  const statusLabel = () => TOPIC_STATUS_LABELS[props.topic.status] ?? props.topic.status;

  const openWsEditor = () => {
    wsDraft.set(props.topic.workspaceRoot ?? "");
    editingWs.set(true);
  };

  const saveWorkspace = async (nextRoot: string | null) => {
    const trimmed = nextRoot?.trim() || null;
    const saved = await updateTopic(props.topic.topicId, { workspaceRoot: trimmed });
    if (saved) editingWs.set(false);
  };

  const pickWorkspaceFolder = async () => {
    const picked = await bridge.pickFolder();
    if (picked) {
      wsDraft.set(picked);
      await saveWorkspace(picked);
    }
  };

  const nextStatusAction = (): { label: string; status: TopicStatus } =>
    props.topic.status === "suspended" || props.topic.status === "resolved"
      ? { label: "Resume", status: "active" }
      : { label: "Suspend", status: "suspended" };

  return (
    <View
      testID={`inspector-topic-card-${props.topic.topicId}`}
      class={`rounded-lg border px-2.5 py-2 gap-1.5 ${
        isFiltered()
          ? "border-primary bg-primary/10"
          : "border-border bg-background/70"
      }`}
    >
      <View class="flex-row items-center justify-between gap-2">
        <Text class="line-clamp-1 text-[12px] font-medium text-foreground flex-1">
          {props.topic.title}
        </Text>
        <Text
          testID={
            isFocus()
              ? `inspector-topic-focused-${props.topic.topicId}`
              : `inspector-topic-unfocused-${props.topic.topicId}`
          }
          class="text-[10px] text-muted-foreground"
        >
          {isFocus() ? `${statusLabel()} • Focus` : statusLabel()}
        </Text>
      </View>

      <If when={props.topic.pendingAttention}>
        {(attn) => (
          <Text class="line-clamp-2 text-[11px] text-primary">
            Attention: {attn().prompt}
          </Text>
        )}
      </If>

      <If when={(props.topic.linkedWorks?.length ?? 0) > 0}>
        <Text class="text-[10px] text-muted-foreground">
          Linked works: {props.topic.linkedWorks?.length ?? 0}
        </Text>
      </If>

      <If when={props.topic.workspaceRoot}>
        {(ws) => (
          <Text
            testID={`inspector-topic-ws-label-${props.topic.topicId}`}
            class="line-clamp-1 text-[10px] text-muted-foreground"
          >
            Workspace: {ws()}
          </Text>
        )}
      </If>

      <View class="flex-row flex-wrap items-center gap-1 pt-0.5">
        <Button
          testID={`inspector-topic-filter-${props.topic.topicId}`}
          label={isFiltered() ? "All" : "Filter"}
          accessibilityLabel={`Filter topic ${props.topic.title}`}
          class="rounded border border-border bg-background px-1.5 py-0.5 hover:bg-secondary"
          textClass="text-[10px] text-foreground"
          onPress={() => selectTopicFilter(props.topic.topicId)}
        />
        <Button
          testID={`inspector-topic-reply-${props.topic.topicId}`}
          label="Reply"
          accessibilityLabel={`Reply to topic ${props.topic.title}`}
          class="rounded border border-border bg-background px-1.5 py-0.5 hover:bg-secondary"
          textClass="text-[10px] text-foreground"
          onPress={() => replyToTopic(props.topic.topicId, null, props.topic.title)}
        />
        <Button
          testID={`inspector-topic-ws-toggle-${props.topic.topicId}`}
          label="Workspace"
          accessibilityLabel={`Set workspace for ${props.topic.title}`}
          class="rounded border border-border bg-background px-1.5 py-0.5 hover:bg-secondary"
          textClass="text-[10px] text-foreground"
          onPress={() => (editingWs() ? editingWs.set(false) : openWsEditor())}
        />
        <Button
          testID={`inspector-topic-status-${props.topic.topicId}`}
          label={nextStatusAction().label}
          accessibilityLabel={`${nextStatusAction().label} topic ${props.topic.title}`}
          class="rounded border border-border bg-background px-1.5 py-0.5 hover:bg-secondary"
          textClass="text-[10px] text-muted-foreground"
          onPress={() => void updateTopic(props.topic.topicId, { status: nextStatusAction().status })}
        />
      </View>

      <If when={editingWs()}>
        <View class="gap-1.5 pt-1 border-t border-border">
          <Input
            testID={`inspector-topic-ws-input-${props.topic.topicId}`}
            placeholder="/path/to/workspace (empty clears)"
            value={wsDraft()}
            onChange={(e) => wsDraft.set(e.value)}
            onSubmit={() => void saveWorkspace(wsDraft())}
            class="rounded border border-input bg-background px-2 py-1 text-[11px] text-foreground"
          />
          <View class="flex-row items-center gap-1">
            <Button
              testID={`inspector-topic-ws-save-${props.topic.topicId}`}
              label="Save"
              class="rounded bg-primary px-2 py-0.5"
              textClass="text-[10px] font-medium text-white"
              onPress={() => void saveWorkspace(wsDraft())}
            />
            <Button
              testID={`inspector-topic-ws-pick-${props.topic.topicId}`}
              label="Browse"
              class="rounded border border-border bg-background px-2 py-0.5 hover:bg-secondary"
              textClass="text-[10px] text-foreground"
              onPress={() => void pickWorkspaceFolder()}
            />
            <If when={Boolean(props.topic.workspaceRoot)}>
              <Button
                testID={`inspector-topic-ws-clear-${props.topic.topicId}`}
                label="Clear"
                class="rounded border border-border bg-background px-2 py-0.5 hover:bg-secondary"
                textClass="text-[10px] text-muted-foreground"
                onPress={() => void saveWorkspace(null)}
              />
            </If>
          </View>
        </View>
      </If>
    </View>
  );
}

export function InspectorDrawer() {
  return (
    <If when={inspectorOpen()}>
      <View
        testID="inspector-drawer"
        class="w-[300px] h-full bg-sidebar border-l border-sidebar-border flex-col"
      >
        <View class="px-4 py-3 border-b border-sidebar-border">
          <Text class="text-[13px] font-semibold text-sidebar-foreground">Inspector</Text>
          <Text class="line-clamp-1 text-[11px] text-muted-foreground mt-0.5">
            {activeProject() ? `Project: ${activeProject()!.name}` : activeWorkspaceRoot()}
          </Text>
        </View>

        <Scroll class="flex-1 px-3.5 py-3" scrollbar={true}>
          <View class="gap-5">
            <Section title="Topics">
              <View testID="inspector-topics-section" class="gap-1.5">
                <If
                  when={sessionTopics().length > 0}
                  else={<Text class="text-[12px] text-muted-foreground">No topics yet.</Text>}
                >
                  <Each of={sessionTopics()} key={(t) => t.topicId}>
                    {(topic) => <TopicInspectorCard topic={topic()} />}
                  </Each>
                </If>
              </View>
            </Section>

            <Section title="Session Artifacts">
              <If
                when={sessionArtifacts().length > 0}
                else={<Text class="text-[12px] text-muted-foreground">No files generated yet.</Text>}
              >
                <View class="gap-1">
                  <Each of={sessionArtifacts()} key={(a) => a.path}>
                    {(art) => (
                      <View class="flex-row items-center gap-2 rounded-lg px-2 py-1.5 hover:bg-sidebar-accent">
                        <View
                          testID={`inspector-artifact-${art().name}`}
                          role="button"
                          accessibilityLabel={`Open ${art().name}`}
                          class="flex-1 flex-row items-center gap-2"
                          onPress={() => void openArtifact(art().path, false)}
                        >
                          <FileDocIcon size={14} color={accentBlue()} />
                          <Text class="line-clamp-1 text-[12px] text-sidebar-foreground flex-1">
                            {art().name}
                          </Text>
                        </View>
                        <View
                          role="button"
                          accessibilityLabel={`Reveal ${art().name}`}
                          class="px-1.5 py-0.5 rounded bg-background/70 hover:bg-background"
                          onPress={() => void openArtifact(art().path, true)}
                        >
                          <Text class="text-[10px] text-muted-foreground">Reveal</Text>
                        </View>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </Section>

            <Section title="Workspace Files" class="gap-2">
              <Input
                testID="inspector-file-search"
                placeholder="Filter workspace files..."
                value={workspaceFileQuery()}
                onChange={(e) => void refreshWorkspaceFiles(e.value)}
                class="rounded-lg border border-input bg-background px-2.5 py-1.5 text-[12px] text-foreground"
              />
              <If
                when={workspaceFiles().length > 0}
                else={<Text class="text-[12px] text-muted-foreground">No matching files.</Text>}
              >
                <View class="gap-0.5">
                  <Each of={workspaceFiles()} key={(file) => file}>
                    {(file) => (
                      <View
                        testID={`workspace-file-${file()}`}
                        role="button"
                        accessibilityLabel={file()}
                        class="rounded-md px-2 py-1 hover:bg-sidebar-accent"
                        onPress={() => void openArtifact(resolveWorkspacePath(file()), true)}
                      >
                        <Text class="line-clamp-1 text-[12px] text-sidebar-foreground">
                          {file()}
                        </Text>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </Section>

            <Section title="Run Activity">
              <If when={isStreamingActive()}>
                <View class="rounded-lg border border-primary/40 bg-primary/10 px-2.5 py-2">
                  <Text class="text-[12px] font-medium text-foreground">
                    Running active turn ({streamingElapsedSec()}s)
                  </Text>
                </View>
              </If>
              <If
                when={sessionRunActivity().length > 0}
                else={
                  <If when={!isStreamingActive()}>
                    <Text class="text-[12px] text-muted-foreground">
                      No recent tool or command runs.
                    </Text>
                  </If>
                }
              >
                <View class="gap-1">
                  <Each of={sessionRunActivity()} key={(row, i) => `${row.runId}-${i}`}>
                    {(row) => (
                      <View class="rounded-lg border border-border bg-background/70 px-2.5 py-1.5">
                        <Text class="line-clamp-2 text-[12px] text-foreground">{row().label}</Text>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </Section>
          </View>
        </Scroll>
      </View>
    </If>
  );
}
