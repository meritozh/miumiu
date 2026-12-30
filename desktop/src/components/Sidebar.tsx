import { dispatch } from "../commands/registry";
import { Input } from "nsh/base";
import { Scroll, Text, View } from "nsh";
import { t } from "nsh/i18n";
import {
  activeSessionId,
  attentionSectionList,
  chatsExpanded,
  incognitoAvailable,
  isProjectExpanded,
  openNextGate,
  sessionAttention,
  pendingGateCount,
  projectModal,
  projects,
  chatOpen,
  memoriesOpen,
  searchRows,
  searchSessions,
  sessionQuery,
  sessionSearch,
  selectSession,
  sessions,
  toggleProjectExpanded,
  ungroupedSessions,
} from "../store";
import { orderLineage } from "../sessionLineage";
import type { AttentionSection } from "../sessionAttention";
import type { Session } from "../watch";
import type { ProjectRecord } from "../types";
import {
  ChevronDownIcon,
  ChevronRightIcon,
  CloseIcon,
  ComposeIcon,
  FolderIcon,
  IncognitoIcon,
  MemoryIcon,
  MoreIcon,
  PlusIcon,
  SidebarIcon,
} from "./Icons";
import { IconButton, INPUT_CLASS } from "./ui";

const BRANCH_INSET = ["", "", "ml-3", "ml-6"] as const;

function SessionRow(props: { session: Session; place: "attention" | "list" | "search"; excerpt?: string | null; indented?: boolean; depth?: number }) {
  const id = () => props.session.head.id;
  const prefix = props.place === "attention" ? "sidebar-attention" : props.place === "search" ? "search" : "session";
  const title = () => props.session.title || t("sidebar.untitledChatA11y");
  const project = () => props.place !== "list" && props.session.head.projectId
    ? projects().find(p => p.id === props.session.head.projectId) : undefined;
  const isSelected = () => chatOpen() && activeSessionId() === id();
  const badge = () => {
    const state = sessionAttention()[id()];
    switch (state?.kind) {
      case "needsOwner":
        return { key: "pending", label: t("sidebar.sessionPending", { count: state.gates }), color: "text-primary" };
      case "working":
        return { key: "status", label: t("sidebar.status.working"), color: "text-muted-foreground" };
      case "failedUnseen":
        return { key: "status", label: t("sidebar.status.failed"), color: "text-destructive" };
      case "finishedUnseen":
        return { key: "status", label: t("sidebar.status.new"), color: "text-primary" };
      case "expired":
        return { key: "expired", label: t("sidebar.expired"), color: "text-muted-foreground" };
      default:
        return null;
    }
  };
  return (
    <View
      testID={`${prefix}-row-${id()}`}
      role="button"
      accessibilityLabel={props.place === "attention"
        ? t("sidebar.attention.rowA11y", { title: title(), status: badge()?.label ?? "" })
        : props.excerpt ? t("sidebar.search.rowA11y", { title: title(), excerpt: props.excerpt }) : title()}
      class={`flex-row items-center rounded-lg px-2.5 py-1.5 ${
        props.indented ? "ml-4" : ""
      } ${
        isSelected() ? "bg-primary" : "hover:bg-sidebar-accent active:bg-sidebar-accent"
      }`}
      onPress={() => void selectSession(id())}
    >
      <If when={props.place === "list" && (props.depth ?? 0) > 0}>
        <View testID={`session-branch-${id()}`}
          class={`${BRANCH_INSET[props.depth ?? 0]} mr-2 w-[2px] self-stretch rounded-full bg-sidebar-border`} />
      </If>
      <If when={incognitoAvailable() && !props.session.head.memory}>
        <View testID={`${prefix}-incognito-${id()}`} accessibilityLabel={t("sidebar.incognito")} class="mr-1.5">
          <IncognitoIcon size={12} color={isSelected() ? "#e5e7eb" : undefined} />
        </View>
      </If>
      <View class="flex-1">
        <Text class={`line-clamp-1 text-[13px] ${isSelected() ? "text-white font-medium" : "text-sidebar-foreground"}`}>
          {props.session.title || t("session.untitled")}
        </Text>
        <If when={props.excerpt}>
          <Text testID={`search-excerpt-${id()}`}
            class={`line-clamp-1 text-[11px] ${isSelected() ? "text-white/80" : "text-muted-foreground"}`}>
            {props.excerpt}
          </Text>
        </If>
      </View>
      <If when={project()}>
        {(p) => (
          <Text
            testID={`${prefix}-project-${id()}`}
            class={`line-clamp-1 max-w-[78px] ml-1 rounded px-1 text-[10px] ${
              isSelected() ? "bg-white/10 text-white/80" : "bg-sidebar-accent text-muted-foreground"
            }`}
          >
            {p().name}
          </Text>
        )}
      </If>
      <If when={badge()}>
        {(status) => (
          <Text
            testID={`${prefix}-${status().key}-${id()}`}
            class={`text-[11px] font-medium pl-2 ${isSelected() ? "text-white" : status().color}`}
          >
            {status().label}
          </Text>
        )}
      </If>
    </View>
  );
}

function ProjectGroup(props: { project: ProjectRecord }) {
  const projectSessions = () => sessions().filter((s) => s.head.projectId === props.project.id);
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
          onPress={() => dispatch("miumiu::NewSession", props.project.id)}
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
          <Each of={orderLineage(projectSessions())} key={(r) => r.session.head.id}>
            {(row) => <SessionRow place="list" session={row().session} depth={row().depth} indented />}
          </Each>
        </View>
      </If>
    </View>
  );
}

function attentionHeading(kind: AttentionSection["kind"]): string {
  switch (kind) {
    case "needsOwner": return t("sidebar.attention.needsOwner");
    case "working": return t("sidebar.attention.working");
    case "failedUnseen": return t("sidebar.attention.failedUnseen");
    case "finishedUnseen": return t("sidebar.attention.finishedUnseen");
  }
}

function SearchResults() {
  return (
    <View class="gap-0.5">
      <Each of={searchRows()} key={row => row.session.head.id}>
        {row => <SessionRow place="search" session={row().session} excerpt={row().excerpt} />}
      </Each>
      <If when={sessionSearch()?.query === sessionQuery() && searchRows().length === 0}>
        <Text testID="sidebar-search-empty" class="px-2 py-2 text-[12px] text-muted-foreground">
          {t("sidebar.search.empty", { query: sessionQuery() })}
        </Text>
      </If>
      <If when={sessionSearch()?.query === sessionQuery() && sessionSearch()?.truncated}>
        <Text testID="sidebar-search-truncated" class="px-2 py-2 text-[12px] text-muted-foreground">
          {t("sidebar.search.truncated")}
        </Text>
      </If>
    </View>
  );
}

export function Sidebar(props: { memoriesEnabled: boolean; toggleMemories: () => void }) {
  const topBtnCls = "p-1.5 rounded-md hover:bg-sidebar-accent active:bg-sidebar-accent";

  return (
    <View class="flex-1 h-full bg-sidebar border-r border-sidebar-border flex-col">
      <View
        class="flex-row items-center justify-between px-3 h-[44px]"
      >
        <IconButton
          testID="sidebar-collapse-btn"
          accessibilityLabel={t("sidebar.hide")}
          class={topBtnCls}
          onPress={() => dispatch("miumiu::ToggleSessions")}
        >
          <SidebarIcon size={16} />
        </IconButton>
        <IconButton
          testID="sidebar-compose-btn"
          accessibilityLabel={t("sidebar.quickNewChat")}
          class={topBtnCls}
          onPress={() => dispatch("miumiu::NewSession")}
        >
          <ComposeIcon size={16} />
        </IconButton>
      </View>

      <View class="flex-row items-center gap-1 px-2.5 pb-1">
        <Input testID="sidebar-search" placeholder={t("sidebar.search.placeholder")}
          value={sessionQuery()} onChange={e => void searchSessions(e.value)} class={`flex-1 ${INPUT_CLASS}`} />
        <If when={sessionQuery().length > 0}>
          <IconButton testID="sidebar-search-clear" accessibilityLabel={t("sidebar.search.clear")}
            class={topBtnCls} onPress={() => void searchSessions("")}>
            <CloseIcon size={13} />
          </IconButton>
        </If>
      </View>
      <Scroll class="flex-1 px-2.5 py-2" scrollbar={true}>
        <If when={!sessionQuery().trim()} else={<SearchResults />}>
          <View>
            <If when={attentionSectionList().length > 0}>
              <View testID="sidebar-attention">
                <Each of={attentionSectionList()} key={(sec) => sec.kind}>
                  {(sec) => (
                    <View class="gap-0.5 mb-3">
                      <Text
                        testID={`sidebar-attention-${sec().kind}`}
                        class="px-2 pb-1 text-[11px] font-medium text-muted-foreground"
                      >
                        {attentionHeading(sec().kind)}
                      </Text>
                      <Each of={sec().sessions} key={(s) => s.head.id}>
                        {(sess) => <SessionRow place="attention" session={sess()} />}
                      </Each>
                    </View>
                  )}
                </Each>
              </View>
            </If>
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
                    onPress={() => dispatch("miumiu::NewSession")}
                  >
                    <ComposeIcon size={14} />
                    <Text class="text-[13px] text-sidebar-foreground">{t("sidebar.newChat")}</Text>
                  </View>
                  <Each of={orderLineage(ungroupedSessions())} key={(r) => r.session.head.id}>
                    {(row) => <SessionRow place="list" session={row().session} depth={row().depth} />}
                  </Each>
                </View>
              </If>
            </View>
          </View>
        </If>
      </Scroll>

      <View class="px-2.5 py-3 border-t border-sidebar-border/60 gap-0.5">
        <If when={pendingGateCount() > 0}>
          <View
            testID="sidebar-pending"
            role="button"
            accessibilityLabel={t("sidebar.pendingA11y", { count: pendingGateCount() })}
            class="flex-row items-center justify-between rounded-lg px-2.5 py-2 hover:bg-sidebar-accent active:bg-sidebar-accent"
            onPress={() => void openNextGate()}
          >
            <Text class="text-[13px] font-medium text-sidebar-foreground">{t("sidebar.pending")}</Text>
            <Text testID="sidebar-pending-count" class="text-[12px] font-semibold text-primary">
              {String(pendingGateCount())}
            </Text>
          </View>
        </If>
        <If when={props.memoriesEnabled}>
          <View
            testID="memories-btn"
            role="button"
            accessibilityLabel={t("sidebar.memories")}
            class={`flex-row items-center gap-2 rounded-lg px-2.5 py-2 ${
              memoriesOpen()
                ? "bg-sidebar-accent"
                : "hover:bg-sidebar-accent active:bg-sidebar-accent"
            }`}
            onPress={props.toggleMemories}
          >
            <MemoryIcon size={15} />
            <Text class="text-[13px] font-medium text-sidebar-foreground">{t("sidebar.memories")}</Text>
          </View>
        </If>
      </View>
    </View>
  );
}
