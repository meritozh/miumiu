import { Scroll, Text, View } from "nsh";
import { titleBar } from "nsh/desktop";
import { t } from "nsh/i18n";
import {
  activeSessionId,
  chatsExpanded,
  createNewChat,
  isProjectExpanded,
  openPendingSession,
  pendingBySession,
  pendingApprovalCount,
  projectModal,
  projects,
  mainPanel,
  selectSession,
  sessions,
  sidebarOpen,
  toggleMainPanel,
  toggleProjectExpanded,
  ungroupedSessions,
} from "../store";
import type { ChatSessionSummary, ProjectRecord } from "../types";
import {
  ChevronDownIcon,
  ChevronRightIcon,
  ComposeIcon,
  FolderIcon,
  MemoryIcon,
  MoreIcon,
  PlusIcon,
  SettingsIcon,
  SidebarIcon,
} from "./Icons";
import { IconButton } from "./ui";

function SessionRow(props: { session: ChatSessionSummary; indented?: boolean }) {
  const isSelected = () => mainPanel() === "chat" && activeSessionId() === props.session.session_id;
  return (
    <View
      testID={`session-row-${props.session.session_id}`}
      role="button"
      accessibilityLabel={props.session.title || t("sidebar.untitledChatA11y")}
      class={`flex-row items-center rounded-lg px-2.5 py-1.5 ${
        props.indented ? "ml-4" : ""
      } ${
        isSelected() ? "bg-primary" : "hover:bg-sidebar-accent active:bg-sidebar-accent"
      }`}
      onPress={() => void selectSession(props.session.session_id)}
    >
      <Text
        class={`line-clamp-1 text-[13px] flex-1 ${
          isSelected() ? "text-white font-medium" : "text-sidebar-foreground"
        }`}
      >
        {props.session.title || t("session.untitled")}
      </Text>
      <If when={pendingBySession()[props.session.session_id]}>
        {(count) => (
          <Text
            testID={`session-pending-${props.session.session_id}`}
            class={`text-[11px] font-semibold pl-2 ${isSelected() ? "text-white" : "text-primary"}`}
          >
            {t("sidebar.sessionPending", { count: count() })}
          </Text>
        )}
      </If>
      <If when={Boolean(props.session.expired_at_ts)}>
        <Text
          testID={`session-expired-${props.session.session_id}`}
          class={`text-[11px] pl-2 ${isSelected() ? "text-white/80" : "text-muted-foreground"}`}
        >
          {t("sidebar.expired")}
        </Text>
      </If>
    </View>
  );
}

function ProjectGroup(props: { project: ProjectRecord }) {
  const projectSessions = () => sessions().filter((s) => s.project_id === props.project.id);
  const btnCls = "p-1 rounded hover:bg-background/60";
  return (
    <View class="gap-0.5 mb-2">
      <View class="flex-row items-center gap-1 rounded-lg px-2 py-1.5 hover:bg-sidebar-accent">
        <View
          testID={`project-toggle-${props.project.id}`}
          role="button"
          accessibilityLabel={t("sidebar.project.toggle", { name: props.project.name })}
          class="flex-1 flex-row items-center gap-2"
          onPress={() => toggleProjectExpanded(props.project.id)}
        >
          <FolderIcon size={15} />
          <Text class="line-clamp-1 text-[13px] font-medium text-sidebar-foreground flex-1">
            {props.project.name}
          </Text>
        </View>
        <IconButton
          testID={`project-new-chat-${props.project.id}`}
          accessibilityLabel={t("sidebar.project.newChat", { name: props.project.name })}
          class={btnCls}
          onPress={() => void createNewChat(props.project.id)}
        >
          <PlusIcon size={12} />
        </IconButton>
        <IconButton
          testID={`project-edit-${props.project.id}`}
          accessibilityLabel={t("sidebar.project.edit", { name: props.project.name })}
          class={btnCls}
          onPress={() => projectModal.set({ mode: "edit", project: props.project })}
        >
          <MoreIcon size={12} />
        </IconButton>
      </View>
      <If when={isProjectExpanded(props.project.id)}>
        <View class="gap-0.5">
          <Each of={projectSessions()} key={(s) => s.session_id}>
            {(sess) => <SessionRow session={sess()} indented />}
          </Each>
        </View>
      </If>
    </View>
  );
}

export function Sidebar(props: { memoriesEnabled: boolean; toggleMemories: () => void }) {
  const barHeight = () => Math.max(44, titleBar().height);
  const leftInset = () => Math.max(76, titleBar().left + 10);
  const topBtnCls = "p-1.5 rounded-md hover:bg-sidebar-accent active:bg-sidebar-accent";

  return (
    <View class="w-[250px] h-full bg-sidebar border-r border-sidebar-border flex-col">
      <View
        class="flex-row items-center justify-between pr-3"
        style={{ height: barHeight(), paddingLeft: leftInset() }}
      >
        <IconButton
          testID="sidebar-collapse-btn"
          accessibilityLabel={t("sidebar.hide")}
          class={topBtnCls}
          onPress={() => sidebarOpen.set(false)}
        >
          <SidebarIcon size={16} />
        </IconButton>
        <IconButton
          testID="sidebar-compose-btn"
          accessibilityLabel={t("sidebar.quickNewChat")}
          class={topBtnCls}
          onPress={() => void createNewChat(null)}
        >
          <ComposeIcon size={16} />
        </IconButton>
      </View>

      <Scroll class="flex-1 px-2.5 py-2" scrollbar={true}>
        <Text class="px-2 pb-1 text-[11px] font-medium text-muted-foreground">{t("sidebar.projects")}</Text>
        <View
          testID="new-project-btn"
          role="button"
          accessibilityLabel={t("sidebar.newProject")}
          class="flex-row items-center gap-2 rounded-lg px-2 py-1.5 mb-1.5 hover:bg-sidebar-accent active:bg-sidebar-accent"
          onPress={() => projectModal.set({ mode: "create" })}
        >
          <PlusIcon size={14} />
          <Text class="text-[13px] text-sidebar-foreground">{t("sidebar.newProject")}</Text>
        </View>

        <Each of={projects()} key={(p) => p.id}>
          {(project) => <ProjectGroup project={project()} />}
        </Each>

        <View class="mt-3 gap-0.5">
          <View
            testID="chats-section-toggle"
            role="button"
            accessibilityLabel={t("sidebar.toggleChats")}
            class="flex-row items-center gap-1 px-2 py-1 rounded-md hover:bg-sidebar-accent"
            onPress={() => chatsExpanded.update((v) => !v)}
          >
            <Text class="text-[11px] font-medium text-muted-foreground">{t("sidebar.chats")}</Text>
            <If when={chatsExpanded()} else={<ChevronRightIcon size={12} />}>
              <ChevronDownIcon size={12} />
            </If>
          </View>

          <If when={chatsExpanded()}>
            <View class="gap-0.5">
              <View
                testID="new-chat-btn"
                role="button"
                accessibilityLabel={t("sidebar.newChat")}
                class="flex-row items-center gap-2 rounded-lg px-2 py-1.5 hover:bg-sidebar-accent active:bg-sidebar-accent"
                onPress={() => void createNewChat(null)}
              >
                <ComposeIcon size={14} />
                <Text class="text-[13px] text-sidebar-foreground">{t("sidebar.newChat")}</Text>
              </View>
              <Each of={ungroupedSessions()} key={(s) => s.session_id}>
                {(sess) => <SessionRow session={sess()} />}
              </Each>
            </View>
          </If>
        </View>
      </Scroll>

      <View class="px-2.5 py-3 border-t border-sidebar-border/60 gap-0.5">
        <If when={pendingApprovalCount() > 0}>
          <View
            testID="sidebar-pending"
            role="button"
            accessibilityLabel={t("sidebar.pendingA11y", { count: pendingApprovalCount() })}
            class="flex-row items-center justify-between rounded-lg px-2.5 py-2 hover:bg-sidebar-accent active:bg-sidebar-accent"
            onPress={() => void openPendingSession()}
          >
            <Text class="text-[13px] font-medium text-sidebar-foreground">{t("sidebar.pending")}</Text>
            <Text testID="sidebar-pending-count" class="text-[12px] font-semibold text-primary">
              {String(pendingApprovalCount())}
            </Text>
          </View>
        </If>
        <If when={props.memoriesEnabled}>
          <View
            testID="memories-btn"
            role="button"
            accessibilityLabel={t("sidebar.memories")}
            class={`flex-row items-center gap-2 rounded-lg px-2.5 py-2 ${
              mainPanel() === "memories"
                ? "bg-sidebar-accent"
                : "hover:bg-sidebar-accent active:bg-sidebar-accent"
            }`}
            onPress={props.toggleMemories}
          >
            <MemoryIcon size={15} />
            <Text class="text-[13px] font-medium text-sidebar-foreground">{t("sidebar.memories")}</Text>
          </View>
        </If>
        <View
          testID="settings-btn"
          role="button"
          accessibilityLabel={t("sidebar.settings")}
          class={`flex-row items-center gap-2 rounded-lg px-2.5 py-2 ${
            mainPanel() === "settings"
              ? "bg-sidebar-accent"
              : "hover:bg-sidebar-accent active:bg-sidebar-accent"
          }`}
          onPress={() => toggleMainPanel("settings")}
        >
          <SettingsIcon size={15} />
          <Text class="text-[13px] font-medium text-sidebar-foreground">{t("sidebar.settings")}</Text>
        </View>
      </View>
    </View>
  );
}
