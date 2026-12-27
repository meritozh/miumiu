import { dispatch } from "../commands/registry";
import { Text, View } from "nsh";
import { titleBar } from "nsh/desktop";
import { t } from "nsh/i18n";
import {
  activeSession,
  inspectorOpen,
  chatOpen,
  memoriesOpen,
  settingsOpen,
  openPurgeConfirmation,
  sidebarOpen,
} from "../store";
import { ComposeIcon, InspectorIcon, MiuMiuIcon, SidebarIcon, TrashIcon } from "./Icons";

export function TopBar() {
  const barHeight = () => Math.max(44, titleBar().height);
  const leftInset = () => Math.max(76, titleBar().left + 10);
  const titleText = () => {
    if (settingsOpen()) return t("settings.title");
    if (memoriesOpen()) return t("memories.title");
    return activeSession()?.title || t("session.untitled");
  };

  return (
    <View
      class="flex-row items-center justify-between pr-3 bg-background"
      style={{ height: barHeight(), paddingLeft: leftInset() }}
    >
      <If when={!sidebarOpen() && !settingsOpen()}>
        <View
          class="flex-row items-center gap-1 pr-2"
        >
          <View
            testID="sidebar-expand-btn"
            role="button"
            accessibilityLabel={t("topBar.showSidebar")}
            class="p-1.5 rounded-md hover:bg-secondary active:bg-secondary"
            onPress={() => dispatch("miumiu::ToggleSessions")}
          >
            <SidebarIcon size={16} />
          </View>
          <View
            testID="topbar-compose-btn"
            role="button"
            accessibilityLabel={t("topBar.newChat")}
            class="p-1.5 rounded-md hover:bg-secondary active:bg-secondary"
            onPress={() => dispatch("miumiu::NewSession")}
          >
            <ComposeIcon size={16} />
          </View>
        </View>
      </If>

      {/* Window drag region + current agent/session title */}
      <View
        desktop={{ windowDrag: true }}
        class={`flex-1 flex-row items-center gap-2 h-full ${sidebarOpen() ? "pl-5" : "pl-2"}`}
      >
        <MiuMiuIcon size={18} />
        <Text
          class="line-clamp-1 text-[13px] font-medium text-foreground"
        >
          {titleText()}
        </Text>
      </View>

      {/* Session actions and the inspector drawer toggle */}
      <View class="flex-row items-center gap-1">
        <If when={chatOpen() ? activeSession() : null}>
          {(session) => (
            <View
              testID="purge-session-btn"
              role="button"
              accessibilityLabel={t("topBar.purgeSession")}
              tooltip={t("topBar.purgeSession")}
              class="p-1.5 rounded-md hover:bg-secondary active:bg-secondary"
              onPress={() => void openPurgeConfirmation(session().session_id, session().title || t("session.untitled"))}
            >
              <TrashIcon size={16} />
            </View>
          )}
        </If>
        <If when={!settingsOpen()}>
          <View
            testID="inspector-toggle-btn"
            role="button"
            accessibilityLabel={t("topBar.toggleInspector")}
            class={`p-1.5 rounded-md ${
              inspectorOpen()
                ? "bg-secondary"
                : "hover:bg-secondary active:bg-secondary"
            }`}
            onPress={() => dispatch("miumiu::ToggleInspector")}
          >
            <InspectorIcon size={16} />
          </View>
        </If>
      </View>
    </View>
  );
}
