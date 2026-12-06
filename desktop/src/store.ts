import { batch, computed, setColorScheme, signal } from "nsh";
import { bridge } from "./bridge";
import type {
  AppearanceMode,
  ArtifactRef,
  AttachmentRef,
  ChatSessionSummary,
  ChatStreamEvent,
  ConversationEvent,
  EnrichedTurn,
  ModelSummary,
  ProjectRecord,
  ProviderSettingsPatch,
  ProviderSummary,
  ReasoningEffort,
  RouteConfig,
  RuntimeBridgeEvent,
  SettingsSnapshot,
  SetupProviderOption,
  StreamingToolEntry,
  UpdateSettingsRequest,
} from "./types";

export type AppPhase = "loading" | "onboarding" | "ready" | "error";

export type ProjectModalState =
  | { mode: "create" }
  | { mode: "edit"; project: ProjectRecord }
  | null;

const VALID_APPEARANCES: readonly AppearanceMode[] = ["system", "light", "dark"];

function normalizeAppearance(raw: string | undefined | null): AppearanceMode {
  if (raw && (VALID_APPEARANCES as readonly string[]).includes(raw)) {
    return raw as AppearanceMode;
  }
  return "system";
}

function asRecord(val: unknown): Record<string, unknown> | null {
  return val !== null && typeof val === "object" ? (val as Record<string, unknown>) : null;
}

function extractString(obj: Record<string, unknown> | null, ...keys: string[]): string | null {
  if (!obj) return null;
  for (const key of keys) {
    const v = obj[key];
    if (typeof v === "string" && v.length > 0) return v;
  }
  return null;
}

export function formatReasoningEffort(effort?: ReasoningEffort | null): string {
  switch (effort) {
    case "low":
      return "Low";
    case "medium":
      return "Medium";
    case "high":
      return "High";
    case "max":
      return "Max";
    default:
      return "Auto";
  }
}

export function formatElapsedSeconds(ms?: number | null): string {
  if (ms == null || ms < 0) return "";
  if (ms < 500) return "<1s";
  return `${Math.max(1, Math.round(ms / 1000))}s`;
}

// ── Reactive application state ────────────────────────────────────────

export const phase = signal<AppPhase>("loading");
export const bootError = signal<string | null>(null);
export const toastError = signal<string | null>(null);

export const dataRoot = signal<string>("");
export const workspaceRoot = signal<string>("");
export const appearance = signal<AppearanceMode>("system");
export const setupProviders = signal<SetupProviderOption[]>([]);

export const projects = signal<ProjectRecord[]>([]);
export const sessions = signal<ChatSessionSummary[]>([]);
export const providers = signal<ProviderSummary[]>([]);
export const models = signal<ModelSummary[]>([]);
export const chatRoute = signal<RouteConfig | null>(null);
export const settingsSnapshot = signal<SettingsSnapshot | null>(null);

export const activeSessionId = signal<string | null>(null);
export const turns = signal<EnrichedTurn[]>([]);
export const toolsCatalog = signal<unknown[]>([]);
export const imageDataUrls = signal<Record<string, string | null>>({});

// Streaming turn state (active when sending / editing in active session)
export const streamingSessionId = signal<string | null>(null);
export const activeRequestId = signal<string | null>(null);
export const streamingRunId = signal<string | null>(null);
export const streamingPromptText = signal<string>("");
export const streamingAttachments = signal<AttachmentRef[]>([]);
export const streamingText = signal<string>("");
export const streamingReasoning = signal<string>("");
export const streamingTools = signal<StreamingToolEntry[]>([]);
export const streamingElapsedSec = signal<number>(0);

// Composer & inline edit state
export const composerText = signal<string>("");
export const pendingAttachments = signal<AttachmentRef[]>([]);
export const editingRunId = signal<string | null>(null);
export const editingText = signal<string>("");

// Layout & drawers
export const sidebarOpen = signal<boolean>(true);
export const inspectorOpen = signal<boolean>(false);
export const settingsOpen = signal<boolean>(false);
export const projectModal = signal<ProjectModalState>(null);
export const expandedProjects = signal<Record<string, boolean>>({});
export const chatsExpanded = signal<boolean>(true);
export const expandedWorkedRuns = signal<Record<string, boolean>>({});
export const copiedId = signal<string | null>(null);

// Workspace inspector data
export const workspaceFiles = signal<string[]>([]);
export const workspaceFileQuery = signal<string>("");

// Derived selectors
export const activeSession = computed<ChatSessionSummary | null>(() => {
  const sid = activeSessionId();
  if (!sid) return null;
  return sessions().find((s) => s.session_id === sid) ?? null;
});

export const activeProject = computed<ProjectRecord | null>(() => {
  const sess = activeSession();
  if (!sess?.project_id) return null;
  return projects().find((p) => p.id === sess.project_id) ?? null;
});

export const activeWorkspaceRoot = computed<string>(() => {
  return activeProject()?.workspaceRoot || workspaceRoot() || ".";
});

export const ungroupedSessions = computed<ChatSessionSummary[]>(() => {
  return sessions().filter((s) => !s.project_id);
});

export const selectableModels = computed<ModelSummary[]>(() => {
  return models().filter((m) => m.selectable);
});

export const hasConfiguredProvider = computed<boolean>(() => {
  return (
    providers().some((p) => p.enabled && p.authenticated) ||
    selectableModels().length > 0
  );
});

export const selectedModelSummary = computed<ModelSummary | null>(() => {
  const route = chatRoute();
  if (!route) return null;
  const list = models();
  return (
    list.find(
      (m) => m.info.provider === route.provider && m.info.id === route.model,
    ) ?? null
  );
});

export function missingChatRouteError(): string | null {
  if (chatRoute()) return null;
  return hasConfiguredProvider()
    ? "No chat model selected yet. Choose a model below or set a default in Settings."
    : "No model provider configured yet. Open Settings to configure a provider.";
}

export const selectedModelSupportsReasoning = computed<boolean>(() => {
  return Boolean(selectedModelSummary()?.info.capabilities.reasoning);
});

export const isStreamingActive = computed<boolean>(() => {
  return streamingSessionId() !== null && streamingSessionId() === activeSessionId();
});

export const sessionArtifacts = computed<ArtifactRef[]>(() => {
  const out: ArtifactRef[] = [];
  const seen = new Set<string>();
  for (const turn of turns()) {
    for (const art of turn.artifacts ?? []) {
      if (!seen.has(art.path)) {
        seen.add(art.path);
        out.push(art);
      }
    }
  }
  return out;
});

export const sessionRunActivity = computed<
  { runId: string; status: string; label: string; elapsedMs?: number | null }[]
>(() => {
  const rows: { runId: string; status: string; label: string; elapsedMs?: number | null }[] = [];
  for (const turn of turns()) {
    const calls = turn.items.filter(
      (it) => it.content.type === "tool_call" || it.content.type === "command",
    );
    for (const call of calls) {
      if (call.content.type === "tool_call") {
        rows.push({
          runId: turn.runId,
          status: call.status,
          label: `${call.content.tool_name}: ${call.content.summary}`.trim(),
          elapsedMs: turn.elapsedMs,
        });
      } else if (call.content.type === "command") {
        rows.push({
          runId: turn.runId,
          status: call.status,
          label: `$ ${call.content.command}`.trim(),
          elapsedMs: turn.elapsedMs,
        });
      }
    }
  }
  return rows;
});

// Internal non-reactive tracking
let sessionLoadSeq = 0;
let stopEventStream: (() => void) | null = null;
let elapsedTimer: number | null = null;
let copyResetTimer: number | null = null;
let toastTimer: number | null = null;
const imageLoadingPaths = new Set<string>();

function showError(err: unknown): void {
  const msg = err instanceof Error ? err.message : String(err);
  toastError.set(msg);
  if (toastTimer !== null) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    toastError.set(null);
    toastTimer = null;
  }, 5000);
}

export function dismissError(): void {
  toastError.set(null);
}

function stopElapsedTicker(): void {
  if (elapsedTimer !== null) {
    clearInterval(elapsedTimer);
    elapsedTimer = null;
  }
}

function startElapsedTicker(): void {
  stopElapsedTicker();
  const startedAt = Date.now();
  streamingElapsedSec.set(0);
  elapsedTimer = setInterval(() => {
    const sec = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
    streamingElapsedSec.set(sec);
  }, 1000);
}

function resetStreamingState(): void {
  stopElapsedTicker();
  batch(() => {
    streamingSessionId.set(null);
    activeRequestId.set(null);
    streamingRunId.set(null);
    streamingPromptText.set("");
    streamingAttachments.set([]);
    streamingText.set("");
    streamingReasoning.set("");
    streamingTools.set([]);
    streamingElapsedSec.set(0);
  });
}

function sortSessions(list: ChatSessionSummary[]): ChatSessionSummary[] {
  return [...list].sort((a, b) => (b.updated_at_ts || 0) - (a.updated_at_ts || 0));
}

function sortProjects(list: ProjectRecord[]): ProjectRecord[] {
  return [...list].sort((a, b) => (b.updatedAtTs || 0) - (a.updatedAtTs || 0));
}

async function ensureImageDataUrlsForTurns(
  turnList: EnrichedTurn[],
  wsRoot: string,
): Promise<void> {
  const paths: string[] = [];
  for (const turn of turnList) {
    for (const art of turn.artifacts ?? []) {
      if (art.isImage && art.exists) paths.push(art.path);
    }
  }
  const cache = imageDataUrls();
  for (const path of paths) {
    if (path in cache || imageLoadingPaths.has(path)) continue;
    imageLoadingPaths.add(path);
    bridge
      .readImageDataUrl(path, wsRoot)
      .then((url) => {
        imageDataUrls.update((prev) => ({ ...prev, [path]: url }));
      })
      .catch(() => {
        imageDataUrls.update((prev) => ({ ...prev, [path]: null }));
      })
      .finally(() => {
        imageLoadingPaths.delete(path);
      });
  }
}

function handleRuntimeBridgeEvent(msg: RuntimeBridgeEvent): void {
  if (msg.type !== "runtime") return;
  const payload = msg.data?.payload;
  if (!payload) return;

  if (payload.event === "projects_changed" && Array.isArray(payload.value)) {
    projects.set(sortProjects(payload.value as ProjectRecord[]));
    return;
  }
  if (payload.event === "sessions_changed" && Array.isArray(payload.value)) {
    sessions.set(sortSessions(payload.value as ChatSessionSummary[]));
    return;
  }
  if (payload.event === "resync_required") {
    const sid = activeSessionId();
    if (sid) void loadSessionTurns(sid);
    return;
  }
  if (payload.event === "conversation" && payload.value) {
    const conv = payload.value as ConversationEvent;
    if (conv.session_id !== activeSessionId()) return;
    if (conv.event === "turn_completed" && streamingSessionId() !== conv.session_id) {
      void loadSessionTurns(conv.session_id);
    }
  }
}

function subscribeToSessionEvents(sessionId: string): void {
  if (stopEventStream) {
    stopEventStream();
    stopEventStream = null;
  }
  stopEventStream = bridge.subscribeEvents(sessionId, handleRuntimeBridgeEvent);
}

async function loadSessionTurns(sessionId: string): Promise<void> {
  const seq = ++sessionLoadSeq;
  const wsRoot = activeWorkspaceRoot();
  const res = await bridge.loadSession(sessionId, wsRoot);
  if (seq !== sessionLoadSeq || activeSessionId() !== sessionId) return;
  turns.set(res.turns ?? []);
  toolsCatalog.set(res.tools ?? []);
  void ensureImageDataUrlsForTurns(res.turns ?? [], wsRoot);
}

export function cleanupStore(): void {
  stopElapsedTicker();
  if (stopEventStream) {
    stopEventStream();
    stopEventStream = null;
  }
}

export async function initApp(): Promise<void> {
  try {
    phase.set("loading");
    bootError.set(null);
    const launch = await bridge.getLaunchState();
    const initialMode = normalizeAppearance(launch.appearance);
    batch(() => {
      appearance.set(initialMode);
      dataRoot.set(launch.dataRoot);
      setupProviders.set(launch.setupProviders ?? []);
    });
    setColorScheme(initialMode);

    if (launch.needsSetup) {
      phase.set("onboarding");
      return;
    }

    await connectAndLoadWorkspace();
  } catch (err) {
    bootError.set(err instanceof Error ? err.message : String(err));
    phase.set("error");
  }
}

export async function connectAndLoadWorkspace(): Promise<void> {
  const { bootstrap, settings } = await bridge.connectBootstrap();
  const mode = normalizeAppearance(settings?.appearance);
  setColorScheme(mode);

  const sortedProjects = sortProjects(bootstrap.projects ?? []);
  const sortedSessions = sortSessions(bootstrap.sessions ?? []);
  const initialSessionId =
    sortedSessions.find((s) => s.session_id === bootstrap.defaultSessionId)?.session_id ??
    sortedSessions[0]?.session_id ??
    bootstrap.defaultSessionId;

  batch(() => {
    appearance.set(mode);
    dataRoot.set(bootstrap.dataRoot);
    workspaceRoot.set(settings?.workspaceRoot || bootstrap.workspaceRoot);
    projects.set(sortedProjects);
    sessions.set(sortedSessions);
    providers.set(bootstrap.providers ?? []);
    models.set(bootstrap.models ?? []);
    chatRoute.set(bootstrap.chatRoute ?? settings?.chatRoute ?? null);
    settingsSnapshot.set(settings ?? null);
    activeSessionId.set(initialSessionId);
    settingsOpen.set(false);
    phase.set("ready");
  });

  if (initialSessionId) {
    subscribeToSessionEvents(initialSessionId);
    await loadSessionTurns(initialSessionId);
  }
}

export async function completeOnboarding(input: {
  provider: string;
  apiKey: string;
  baseUrl: string;
  model: string;
}): Promise<void> {
  try {
    phase.set("loading");
    bootError.set(null);
    toastError.set(null);
    await bridge.submitSetup({
      provider: input.provider,
      apiKey: input.apiKey,
      baseUrl: input.baseUrl,
      model: input.model,
    });
    await connectAndLoadWorkspace();
  } catch (err) {
    showError(err);
    phase.set("onboarding");
  }
}

export async function skipOnboarding(): Promise<void> {
  try {
    phase.set("loading");
    bootError.set(null);
    toastError.set(null);
    await bridge.skipSetup();
    await connectAndLoadWorkspace();
  } catch (err) {
    showError(err);
    phase.set("onboarding");
  }
}

export async function selectSession(sessionId: string): Promise<void> {
  if (!sessionId) return;
  const changed = activeSessionId() !== sessionId;
  batch(() => {
    activeSessionId.set(sessionId);
    settingsOpen.set(false);
    editingRunId.set(null);
    editingText.set("");
    if (changed) {
      turns.set([]);
    }
  });
  if (changed) {
    subscribeToSessionEvents(sessionId);
  }
  try {
    await loadSessionTurns(sessionId);
    if (inspectorOpen()) {
      await refreshWorkspaceFiles();
    }
  } catch (err) {
    showError(err);
  }
}

export async function createNewChat(projectId?: string | null): Promise<void> {
  try {
    const res = await bridge.createSession({ projectId: projectId ?? null });
    const created = res.session;
    if (projectId) {
      expandedProjects.update((prev) => ({ ...prev, [projectId]: true }));
    }
    sessions.update((prev) => {
      const rest = prev.filter((s) => s.session_id !== created.session_id);
      return sortSessions([created, ...rest]);
    });
    await selectSession(created.session_id);
  } catch (err) {
    showError(err);
  }
}

export async function renameSession(sessionId: string, title: string): Promise<void> {
  try {
    const updated = await bridge.updateSession(sessionId, { title });
    sessions.update((prev) =>
      sortSessions(prev.map((s) => (s.session_id === sessionId ? updated : s))),
    );
  } catch (err) {
    showError(err);
  }
}

export async function deleteSession(sessionId: string): Promise<void> {
  try {
    await bridge.deleteSession(sessionId);
    const remaining = sessions().filter((s) => s.session_id !== sessionId);
    sessions.set(remaining);
    if (activeSessionId() === sessionId) {
      const next = remaining[0]?.session_id ?? null;
      if (next) {
        await selectSession(next);
      } else {
        await createNewChat(null);
      }
    }
  } catch (err) {
    showError(err);
  }
}

export async function createProject(input: {
  name: string;
  workspaceRoot?: string | null;
  instructions?: string | null;
}): Promise<ProjectRecord | null> {
  try {
    const created = await bridge.createProject({
      name: input.name.trim(),
      workspaceRoot: input.workspaceRoot?.trim() || null,
      instructions: input.instructions?.trim() || null,
    });
    projects.update((prev) => sortProjects([created, ...prev]));
    expandedProjects.update((prev) => ({ ...prev, [created.id]: true }));
    projectModal.set(null);
    return created;
  } catch (err) {
    showError(err);
    return null;
  }
}

export async function updateProject(
  projectId: string,
  input: {
    name?: string;
    workspaceRoot?: string | null;
    instructions?: string | null;
  },
): Promise<ProjectRecord | null> {
  try {
    const updated = await bridge.updateProject(projectId, {
      name: input.name?.trim(),
      workspaceRoot:
        input.workspaceRoot !== undefined ? input.workspaceRoot?.trim() || null : undefined,
      instructions:
        input.instructions !== undefined ? input.instructions?.trim() || null : undefined,
    });
    projects.update((prev) =>
      sortProjects(prev.map((p) => (p.id === projectId ? updated : p))),
    );
    projectModal.set(null);
    if (inspectorOpen() && activeProject()?.id === projectId) {
      await refreshWorkspaceFiles();
    }
    return updated;
  } catch (err) {
    showError(err);
    return null;
  }
}

export async function deleteProject(projectId: string): Promise<void> {
  try {
    await bridge.deleteProject(projectId);
    projects.update((prev) => prev.filter((p) => p.id !== projectId));
    sessions.update((prev) =>
      prev.map((s) => (s.project_id === projectId ? { ...s, project_id: null } : s)),
    );
    projectModal.set(null);
  } catch (err) {
    showError(err);
  }
}

export function toggleProjectExpanded(projectId: string): void {
  expandedProjects.update((prev) => {
    const currentlyOpen = prev[projectId] !== false;
    return { ...prev, [projectId]: !currentlyOpen };
  });
}

export function isProjectExpanded(projectId: string): boolean {
  return expandedProjects()[projectId] !== false;
}

export function toggleWorkedRun(runId: string): void {
  expandedWorkedRuns.update((prev) => ({ ...prev, [runId]: !prev[runId] }));
}

function handleChatStreamEvent(ev: ChatStreamEvent): void {
  if (ev.sessionId !== streamingSessionId()) return;

  switch (ev.type) {
    case "request_started":
      activeRequestId.set(ev.requestId);
      break;
    case "turn_start": {
      const obj = asRecord(ev.data);
      const runId = extractString(obj, "runId", "run_id");
      if (runId) streamingRunId.set(runId);
      break;
    }
    case "text_delta":
      if (typeof ev.data === "string") {
        streamingText.update((t) => t + ev.data);
      }
      break;
    case "reasoning":
      if (typeof ev.data === "string") {
        streamingReasoning.update((r) => r + ev.data);
      }
      break;
    case "tool_start": {
      const obj = asRecord(ev.data);
      const id = extractString(obj, "toolCallId", "tool_call_id", "id") ?? `tool-${Date.now()}`;
      const name = extractString(obj, "toolName", "tool_name", "name") ?? "Tool";
      const summary = extractString(obj, "summary", "text", "message") ?? "";
      streamingTools.update((prev) => [...prev, { id, name, summary, done: false }]);
      break;
    }
    case "tool_end": {
      const obj = asRecord(ev.data);
      const id = extractString(obj, "toolCallId", "tool_call_id", "id");
      const summary = extractString(obj, "summary", "text", "message");
      streamingTools.update((prev) =>
        prev.map((item) =>
          (id ? item.id === id : !item.done)
            ? { ...item, done: true, summary: summary ?? item.summary }
            : item,
        ),
      );
      break;
    }
    case "progress": {
      const obj = asRecord(ev.data);
      const text =
        typeof ev.data === "string"
          ? ev.data
          : extractString(obj, "message", "summary", "stage");
      if (text) {
        streamingTools.update((prev) => {
          if (prev.length > 0 && prev[prev.length - 1].id === "progress") {
            return [...prev.slice(0, -1), { id: "progress", name: "Status", summary: text, done: true }];
          }
          return [...prev, { id: "progress", name: "Status", summary: text, done: true }];
        });
      }
      break;
    }
    case "error": {
      const msg =
        typeof ev.data === "string"
          ? ev.data
          : extractString(asRecord(ev.data), "error", "message") ?? "Stream failed";
      showError(msg);
      break;
    }
    default:
      break;
  }
}

export async function sendMessage(): Promise<void> {
  const sid = activeSessionId();
  const text = composerText().trim();
  const attachments = pendingAttachments();
  if (!sid || (!text && attachments.length === 0) || streamingSessionId() !== null) {
    return;
  }
  const routeError = missingChatRouteError();
  if (routeError) {
    showError(routeError);
    return;
  }

  batch(() => {
    composerText.set("");
    pendingAttachments.set([]);
    streamingSessionId.set(sid);
    streamingPromptText.set(text);
    streamingAttachments.set(attachments);
    streamingText.set("");
    streamingReasoning.set("");
    streamingTools.set([]);
  });
  startElapsedTicker();

  try {
    await bridge.sendMessage(
      sid,
      { text, attachments },
      handleChatStreamEvent,
    );
    const now = Date.now();
    sessions.update((prev) =>
      sortSessions(
        prev.map((s) =>
          s.session_id === sid
            ? {
                ...s,
                preview: text || s.preview,
                turn_count: s.turn_count + 1,
                updated_at_ts: now,
                title:
                  s.title === "New Chat" && text
                    ? text.slice(0, 48)
                    : s.title,
              }
            : s,
        ),
      ),
    );
  } catch (err) {
    showError(err);
  } finally {
    resetStreamingState();
    if (activeSessionId() === sid) {
      try {
        await loadSessionTurns(sid);
        if (inspectorOpen()) {
          await refreshWorkspaceFiles();
        }
      } catch (err) {
        showError(err);
      }
    }
  }
}

export async function cancelActiveRun(): Promise<void> {
  const sid = streamingSessionId();
  const reqId = activeRequestId();
  if (!sid) return;
  try {
    await bridge.cancelTurn(sid, reqId);
  } catch (err) {
    showError(err);
  }
}

export function startEditTurn(turn: EnrichedTurn, existingText: string): void {
  editingRunId.set(turn.runId);
  editingText.set(existingText);
}

export function cancelEditTurn(): void {
  editingRunId.set(null);
  editingText.set("");
}

export async function submitEditTurn(turn: EnrichedTurn): Promise<void> {
  const sid = activeSessionId();
  const nextText = editingText().trim();
  if (!sid || !nextText || streamingSessionId() !== null) return;
  const routeError = missingChatRouteError();
  if (routeError) {
    showError(routeError);
    return;
  }

  const userItem = turn.items.find((it) => it.content.type === "user_message");
  const originalAttachments =
    userItem?.content.type === "user_message" ? userItem.content.attachments ?? [] : [];

  batch(() => {
    editingRunId.set(null);
    editingText.set("");
    turns.update((prev) => {
      const idx = prev.findIndex((t) => t.runId === turn.runId);
      return idx >= 0 ? prev.slice(0, idx) : prev;
    });
    streamingSessionId.set(sid);
    streamingPromptText.set(nextText);
    streamingAttachments.set(originalAttachments);
    streamingText.set("");
    streamingReasoning.set("");
    streamingTools.set([]);
  });
  startElapsedTicker();

  try {
    await bridge.editAndResubmit(
      sid,
      turn.runId,
      { text: nextText, attachments: originalAttachments },
      handleChatStreamEvent,
    );
  } catch (err) {
    showError(err);
  } finally {
    resetStreamingState();
    if (activeSessionId() === sid) {
      try {
        await loadSessionTurns(sid);
      } catch (err) {
        showError(err);
      }
    }
  }
}

export async function forkFromTurn(turn: EnrichedTurn): Promise<void> {
  const sid = activeSessionId();
  if (!sid || streamingSessionId() !== null) return;
  try {
    const forked = await bridge.forkSession(sid, { upToRunId: turn.runId });
    sessions.update((prev) => {
      const rest = prev.filter((s) => s.session_id !== forked.session_id);
      return sortSessions([forked, ...rest]);
    });
    await selectSession(forked.session_id);
  } catch (err) {
    showError(err);
  }
}

export async function setModelAndEffort(
  provider: string,
  modelId: string,
  effort: ReasoningEffort | null | undefined,
): Promise<void> {
  const model = models().find(
    (m) => m.info.provider === provider && m.info.id === modelId,
  );
  const supportsReasoning = Boolean(model?.info.capabilities.reasoning);
  const nextEffort: ReasoningEffort | null = supportsReasoning
    ? effort ?? chatRoute()?.reasoningEffort ?? "high"
    : null;

  const previous = chatRoute();
  chatRoute.set({
    provider,
    model: modelId,
    fallback: previous?.fallback ?? null,
    reasoningEffort: nextEffort,
  });

  try {
    const payload: {
      provider: string;
      model: string;
      reasoningEffort?: ReasoningEffort | null;
    } = {
      provider,
      model: modelId,
    };
    if (supportsReasoning && nextEffort) {
      payload.reasoningEffort = nextEffort;
    }
    const res = await bridge.setChatRoute(payload);
    if (res.route) {
      chatRoute.set(res.route);
    }
  } catch (err) {
    chatRoute.set(previous);
    showError(err);
  }
}

export async function pickAttachments(): Promise<void> {
  try {
    const picked = await bridge.pickFiles(true);
    if (picked.length === 0) return;
    pendingAttachments.update((prev) => {
      const seen = new Set(prev.map((p) => p.path));
      const added = picked.filter((item) => !seen.has(item.path));
      return [...prev, ...added];
    });
  } catch (err) {
    showError(err);
  }
}

export function removePendingAttachment(path: string): void {
  pendingAttachments.update((prev) => prev.filter((a) => a.path !== path));
}

export async function copyMessageText(id: string, text: string): Promise<void> {
  try {
    await bridge.copyText(text);
    copiedId.set(id);
    if (copyResetTimer !== null) clearTimeout(copyResetTimer);
    copyResetTimer = setTimeout(() => {
      if (copiedId() === id) copiedId.set(null);
      copyResetTimer = null;
    }, 1500);
  } catch (err) {
    showError(err);
  }
}

export async function openArtifact(path: string, reveal = false): Promise<void> {
  try {
    await bridge.openPath(path, reveal, activeWorkspaceRoot());
  } catch (err) {
    showError(err);
  }
}

export async function toggleInspector(): Promise<void> {
  const next = !inspectorOpen();
  inspectorOpen.set(next);
  if (next) {
    await refreshWorkspaceFiles();
  }
}

export async function refreshWorkspaceFiles(queryOverride?: string): Promise<void> {
  if (queryOverride !== undefined) {
    workspaceFileQuery.set(queryOverride);
  }
  try {
    const files = await bridge.listWorkspaceFiles(
      activeProject()?.id ?? null,
      activeSessionId(),
      workspaceFileQuery().trim() || null,
    );
    workspaceFiles.set(files);
  } catch (err) {
    showError(err);
  }
}

export async function updateAppearance(mode: AppearanceMode): Promise<void> {
  const prev = appearance();
  appearance.set(mode);
  setColorScheme(mode);
  try {
    const res = await bridge.updateSettings({ appearance: mode });
    settingsSnapshot.set(res.settings);
    const confirmed = normalizeAppearance(res.settings.appearance);
    appearance.set(confirmed);
    setColorScheme(confirmed);
  } catch (err) {
    appearance.set(prev);
    setColorScheme(prev);
    showError(err);
  }
}

export async function saveSettingsPatch(input: {
  appearance?: AppearanceMode;
  workspaceRoot?: string;
  chatRoute?: {
    provider: string;
    model: string;
    reasoningEffort?: ReasoningEffort | null;
  };
  providers?: Record<string, ProviderSettingsPatch>;
}): Promise<{ restartRequired: boolean } | null> {
  try {
    const payload: UpdateSettingsRequest = {
      appearance: input.appearance,
      providers: input.providers,
    };
    if (input.workspaceRoot !== undefined) {
      payload.workspaceRoot = input.workspaceRoot;
    }
    if (input.chatRoute !== undefined) {
      payload.chatRoute = input.chatRoute;
    }
    const res = await bridge.updateSettings(payload);
    const hasProviderOrRouteUpdate =
      Object.keys(input.providers ?? {}).length > 0 || input.chatRoute !== undefined;

    if (hasProviderOrRouteUpdate) {
      const { bootstrap, settings } = await bridge.connectBootstrap();
      const confirmedSettings = settings ?? res.settings;
      const mode = normalizeAppearance(confirmedSettings.appearance);
      setColorScheme(mode);
      batch(() => {
        appearance.set(mode);
        if (confirmedSettings.workspaceRoot || bootstrap.workspaceRoot) {
          workspaceRoot.set(confirmedSettings.workspaceRoot || bootstrap.workspaceRoot);
        }
        providers.set(bootstrap.providers ?? []);
        models.set(bootstrap.models ?? []);
        chatRoute.set(bootstrap.chatRoute ?? confirmedSettings.chatRoute ?? null);
        settingsSnapshot.set(confirmedSettings);
      });
    } else {
      settingsSnapshot.set(res.settings);
      if (res.settings.appearance) {
        const mode = normalizeAppearance(res.settings.appearance);
        appearance.set(mode);
        setColorScheme(mode);
      }
      if (res.settings.workspaceRoot) {
        workspaceRoot.set(res.settings.workspaceRoot);
      }
    }
    return { restartRequired: res.restartRequired };
  } catch (err) {
    showError(err);
    return null;
  }
}
