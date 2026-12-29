import { cleanup, computed, type ViewRef, keymap, linkedSignal, signal, untracked, type KeymapSection } from "nsh";
import { t } from "nsh/i18n";
import { available } from "../panels/registry";
import {
  cancelActiveRun, closeSettings, grantedFeatures, createNewChat, isStreamingActive, memoriesOpen,
  openNextGate, pendingGateCount, resetLayout, saveSettingsPatch, settingsOpen, settingsSnapshot, showChat,
  showError, toggleInspector, toggleMemoriesPanel, toggleSidebar,
} from "../store";

export const paletteOpen = signal(false);
const canOpenInbox = computed(() => pendingGateCount() > 1);
export const inboxOpen = linkedSignal(() => {
  canOpenInbox();
  return false;
});

export function openInbox(toggle = false): void {
  if (canOpenInbox()) {
    inboxOpen.update(open => (toggle ? !open : true));
    return;
  }
  inboxOpen.set(false);
  if (!openNextGate()) showChat();
}

let composer: ViewRef | undefined;

export function registerComposer(node: ViewRef) {
  composer = node;
  cleanup(() => {
    if (composer === node) composer = undefined;
  });
}

function focusChat() {
  showChat();
  // The input may mount only after the dock or settings route changes.
  setTimeout(() => composer?.focus(), 0);
}

function openMemories() {
  if (!memoriesOpen()) toggleMemoriesPanel();
  closeSettings();
}

async function clearCustomKeymap() {
  if (await saveSettingsPatch({ keymap: null })) disableOverlay();
}

export const COMMANDS = [
  { id: "miumiu::ToggleSessions", titleKey: "commands.sessions", run: toggleSidebar, enabled: () => !settingsOpen() },
  { id: "miumiu::ToggleInspector", titleKey: "topBar.toggleInspector", run: toggleInspector, enabled: () => !settingsOpen() },
  { id: "miumiu::FocusChat", titleKey: "commands.chat", run: focusChat },
  { id: "miumiu::OpenMemories", titleKey: "commands.memories", run: openMemories,
    enabled: () => available("memories", grantedFeatures()) },
  { id: "miumiu::CloseMemories", titleKey: "commands.closeMemories", run: toggleMemoriesPanel,
    enabled: () => !settingsOpen() && memoriesOpen() },
  { id: "miumiu::OpenSettings", titleKey: "chat.empty.openSettings", run: () => settingsOpen.set(true), enabled: () => !settingsOpen() },
  { id: "miumiu::CloseSettings", titleKey: "commands.closeSettings", run: closeSettings, enabled: settingsOpen },
  { id: "miumiu::NewSession", titleKey: "topBar.newChat", run: createNewChat },
  { id: "miumiu::Stop", titleKey: "composer.stop", run: cancelActiveRun, enabled: isStreamingActive },
  { id: "miumiu::OpenInbox", titleKey: "commands.inbox", run: () => openInbox(), enabled: () => pendingGateCount() > 0 },
  { id: "miumiu::OpenPalette", titleKey: "commands.palette", run: () => paletteOpen.set(true) },
  { id: "miumiu::ResetLayout", titleKey: "attention.reset", run: () => {
    disableOverlay();
    resetLayout();
  } },
  { id: "miumiu::ClearCustomKeymap", titleKey: "commands.clear", run: clearCustomKeymap },
] as const;

type CommandId = typeof COMMANDS[number]["id"];

export function dispatch(id: string, projectId?: string) {
  const command = COMMANDS.find(c => c.id === id);
  if (!command || ("enabled" in command && !command.enabled())) return;
  paletteOpen.set(false);
  void command.run(projectId);
}

export const DEFAULT_KEYMAP = [{ bindings: {
  "mod+k": "miumiu::OpenPalette",
  "mod+b": "miumiu::ToggleSessions",
  "mod+shift+i": "miumiu::ToggleInspector",
  "mod+,": "miumiu::OpenSettings",
  "mod+n": "miumiu::NewSession",
} satisfies Record<string, CommandId> }];

let overlay: KeymapSection[] = [];
let suspended = false;

function disableOverlay() {
  suspended = true;
  if (!overlay.length) return;
  // NSH tables accumulate. Remove even user-only keys in their original contexts.
  keymap.load(overlay.map(section => ({
    ...section,
    bindings: Object.fromEntries(Object.keys(section.bindings).map(key => [key, null])),
  })));
  overlay = [];
  keymap.load(DEFAULT_KEYMAP);
}

export function installCommands() {
  for (const { id } of COMMANDS) keymap.onAction(id, () => dispatch(id));
  keymap.load(DEFAULT_KEYMAP);
  const custom = untracked(() => settingsSnapshot()?.keymap);
  if (!suspended && custom?.length) {
    try {
      keymap.load(custom);
      overlay = custom;
    } catch {
      setTimeout(() => showError(t("commands.invalid")), 0);
    }
  }
  keymap.bind("mod+shift+0", () => dispatch("miumiu::ResetLayout"), { when: "always", overFocused: true });
}
