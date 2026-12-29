import { View } from "nsh";
import { BranchOrigin } from "../components/BranchOrigin";
import { Composer } from "../components/Composer";
import { InspectorDrawer } from "../components/InspectorDrawer";
import { MemoriesView } from "../components/MemoriesView";
import { MessageList } from "../components/MessageList";
import { Sidebar } from "../components/Sidebar";
import type { PanelContext } from "./context";

export function sessions(cx: PanelContext) {
  return <Sidebar memoriesEnabled={cx.memoriesEnabled()} toggleMemories={cx.toggleMemories} />;
}

export function chat() {
  return (
    <View class="flex-1 flex-col">
      <BranchOrigin />
      <MessageList />
      <Composer />
    </View>
  );
}

export function inspector() {
  return <InspectorDrawer />;
}

export function memories(cx: PanelContext) {
  return <MemoriesView showChat={cx.showChat} />;
}
