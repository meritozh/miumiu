import { Scroll, Text, View } from "nsh";
import { titleBar } from "nsh/desktop";
import {
  activeSessionId,
  chatsExpanded,
  createNewChat,
  isProjectExpanded,
  projectModal,
  projects,
  selectSession,
  sessions,
  settingsOpen,
  sidebarOpen,
  toggleProjectExpanded,
  ungroupedSessions,
} from "../store";
import type { ChatSessionSummary, ProjectRecord } from "../types";
import {
  ChevronDownIcon,
  ChevronRightIcon,
  ComposeIcon,
  FolderIcon,
  MoreIcon,
  PlusIcon,
  SettingsIcon,
  SidebarIcon,
} from "./Icons";

function SessionRow(props: { session: ChatSessionSummary; indented?: boolean }) {
  const isSelected = () => !settingsOpen() && activeSessionId() === props.session.session_id;
  return (
    <View
      testID={`session-row-${props.session.session_id}`}
      role="button"
      accessibilityLabel={props.session.title || "Untitled Chat"}
      class={`flex-row items-center rounded-lg px-2.5 py-1.5 ${
        props.indented ? "ml-4" : ""
      } ${
        isSelected()
          ? "bg-[#007AFF] dark:bg-[#0A84FF]"
          : "hover:bg-sidebar-accent active:bg-sidebar-accent"
      }`}
      onPress={() => void selectSession(props.session.session_id)}
    >
      <Text
        numberOfLines={1}
        class={`text-[13px] flex-1 ${
          isSelected() ? "text-white font-medium" : "text-sidebar-foreground"
        }`}
      >
        {props.session.title || "New Chat"}
      </Text>
    </View>
  );
}

function ProjectGroup(props: { project: ProjectRecord }) {
  const projectSessions = () =>
    sessions().filter((s) => s.project_id === props.project.id);

  return (
    <View class="gap-0.5 mb-2">
      <View class="flex-row items-center gap-1 rounded-lg px-2 py-1.5 hover:bg-sidebar-accent">
        <View
          testID={`project-toggle-${props.project.id}`}
          role="button"
          accessibilityLabel={`Toggle project ${props.project.name}`}
          class="flex-1 flex-row items-center gap-2"
          onPress={() => toggleProjectExpanded(props.project.id)}
        >
          <FolderIcon size={15} />
          <Text
            numberOfLines={1}
            class="text-[13px] font-medium text-sidebar-foreground flex-1"
          >
            {props.project.name}
          </Text>
        </View>
        <View
          testID={`project-new-chat-${props.project.id}`}
          role="button"
          accessibilityLabel={`New chat in ${props.project.name}`}
          class="p-1 rounded hover:bg-background/60"
          onPress={() => void createNewChat(props.project.id)}
        >
          <PlusIcon size={12} />
        </View>
        <View
          testID={`project-edit-${props.project.id}`}
          role="button"
          accessibilityLabel={`Edit project ${props.project.name}`}
          class="p-1 rounded hover:bg-background/60"
          onPress={() => projectModal.set({ mode: "edit", project: props.project })}
        >
          <MoreIcon size={12} />
        </View>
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

export function Sidebar() {
  const barHeight = () => Math.max(44, titleBar().height);
  const leftInset = () => Math.max(76, titleBar().left + 10);

  return (
    <View class="w-[250px] h-full bg-sidebar border-r border-sidebar-border flex-col">
      {/* Top window controls spacing + sidebar collapse & quick compose */}
      <View
        class="flex-row items-center justify-between pr-3"
        style={{ height: barHeight(), paddingLeft: leftInset() }}
      >
        <View
          testID="sidebar-collapse-btn"
          role="button"
          accessibilityLabel="Hide sidebar"
          class="p-1.5 rounded-md hover:bg-sidebar-accent active:bg-sidebar-accent"
          onPress={() => sidebarOpen.set(false)}
        >
          <SidebarIcon size={16} />
        </View>
        <View
          testID="sidebar-compose-btn"
          role="button"
          accessibilityLabel="Quick new chat"
          class="p-1.5 rounded-md hover:bg-sidebar-accent active:bg-sidebar-accent"
          onPress={() => void createNewChat(null)}
        >
          <ComposeIcon size={16} />
        </View>
      </View>

      <Scroll class="flex-1 px-2.5 py-2" scrollbar={true}>
        {/* Projects section */}
        <Text class="px-2 pb-1 text-[11px] font-medium text-muted-foreground">
          Projects
        </Text>

        <View
          testID="new-project-btn"
          role="button"
          accessibilityLabel="New Project"
          class="flex-row items-center gap-2 rounded-lg px-2 py-1.5 mb-1.5 hover:bg-sidebar-accent active:bg-sidebar-accent"
          onPress={() => projectModal.set({ mode: "create" })}
        >
          <PlusIcon size={14} />
          <Text class="text-[13px] text-sidebar-foreground">New Project</Text>
        </View>

        <Each of={projects()} key={(p) => p.id}>
          {(project) => <ProjectGroup project={project()} />}
        </Each>

        {/* Chats section */}
        <View class="mt-3 gap-0.5">
          <View
            testID="chats-section-toggle"
            role="button"
            accessibilityLabel="Toggle Chats section"
            class="flex-row items-center gap-1 px-2 py-1 rounded-md hover:bg-sidebar-accent"
            onPress={() => chatsExpanded.update((v) => !v)}
          >
            <Text class="text-[11px] font-medium text-muted-foreground">
              Chats
            </Text>
            <If when={chatsExpanded()} else={<ChevronRightIcon size={12} />}>
              <ChevronDownIcon size={12} />
            </If>
          </View>

          <If when={chatsExpanded()}>
            <View class="gap-0.5">
              <View
                testID="new-chat-btn"
                role="button"
                accessibilityLabel="New Chat"
                class="flex-row items-center gap-2 rounded-lg px-2 py-1.5 hover:bg-sidebar-accent active:bg-sidebar-accent"
                onPress={() => void createNewChat(null)}
              >
                <ComposeIcon size={14} />
                <Text class="text-[13px] text-sidebar-foreground">New Chat</Text>
              </View>

              <Each of={ungroupedSessions()} key={(s) => s.session_id}>
                {(sess) => <SessionRow session={sess()} />}
              </Each>
            </View>
          </If>
        </View>
      </Scroll>

      {/* Bottom pinned Settings button */}
      <View class="px-2.5 py-3 border-t border-sidebar-border/60">
        <View
          testID="settings-btn"
          role="button"
          accessibilityLabel="Settings"
          class={`flex-row items-center gap-2 rounded-lg px-2.5 py-2 ${
            settingsOpen()
              ? "bg-sidebar-accent"
              : "hover:bg-sidebar-accent active:bg-sidebar-accent"
          }`}
          onPress={() => settingsOpen.update((open) => !open)}
        >
          <SettingsIcon size={15} />
          <Text class="text-[13px] font-medium text-sidebar-foreground">
            Settings
          </Text>
        </View>
      </View>
    </View>
  );
}
