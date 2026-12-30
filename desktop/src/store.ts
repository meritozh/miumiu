import {
  appendPage, emptySections, firstSlice, MEMORY_SECTIONS, sectionQuery,
  type MemorySectionKey, type MemorySlice,
} from "./memoryPages";
import type { NotifySnapshot, PressTarget } from "./desktopNotifications";
import { gateKey, nextRequest, resolveGate, triage, type GateLocator } from "./inboxTriage";
import { layoutPersistence } from "./layout/persistence";
import { defaultLayout, openPanel, togglePanel, visible, type LayoutDoc } from "./layout/doc";
import { batch, computed, lifecycle as appLifecycle, linkedSignal, locale, setColorScheme, signal } from "nsh";
import { setLocale, t } from "nsh/i18n";
import { bridge, type Agent, type CoreStatus, type Options, type SessionMemory } from "./bridge";
import {
  attentionOf, attentionSections, markSeen, reconcileSeen, type SeenTurns, type SessionAttention,
} from "./sessionAttention";
import { latestAgentOptions } from "./agentOptions";
import { liveUsage, turnUsage } from "./usage";
import { branchOrigin } from "./sessionLineage";
import { rpcCode } from "./daemonError";
import {
  displayTurns, openGates, type AgentOptionValue, type Entry, type Gate, type GateCommand, type Hints, type InboxFrame,
  type Mode, type Session, type SessionFrame,
} from "./watch";
import type {
  AppearanceMode, ArtifactRef, AttachmentRef, DaemonBootstrap, DistillationFailure, DistillationHealth,
  DistillationState, EnrichedTurn,
  LanguageSetting, MemoryClass, MemoryDetail, MemoryView, ModelInfo, ProjectRecord,
  Gateway, ReasoningEffort, RouteConfig, SessionCapabilities, SessionPurgePreview, SessionSearch, SettingsSnapshot,
  SubmitSetupRequest, UpdateSettingsRequest,
} from "./types";

export type AppPhase = "stopping" | "restarting" | "failed" | "recovery" | "loading" | "onboarding" | "ready" | "error";

/**
 * A purge the owner is confirming: the session's preview once fetched, and
 * whether the daemon refused the last confirmation because the session changed
 * (the preview shown was then fetched again).
 */
export interface PurgeConfirmation {
  sessionId: string;
  title: string;
  preview: SessionPurgePreview | null;
  changedSincePreview: boolean;
  busy: boolean;
}

/** Why the memories cannot be shown: this daemon has no `knowledge/memory`, or the fetch failed. */
export type MemoryListError = { kind: "disabled" } | { kind: "failed"; message: string };

export type ProjectModalState = { mode: "create" } | { mode: "edit"; project: ProjectRecord } | null;

const VALID_APPEARANCES: readonly AppearanceMode[] = ["system", "light", "dark"];
export const LANGUAGE_SETTINGS: readonly LanguageSetting[] = ["system", "zh", "en"];

function normalizeAppearance(raw?: string | null): AppearanceMode {
  return raw && (VALID_APPEARANCES as readonly string[]).includes(raw)
    ? (raw as AppearanceMode)
    : "system";
}

function normalizeLanguage(raw?: string | null): LanguageSetting {
  return raw && (LANGUAGE_SETTINGS as readonly string[]).includes(raw)
    ? (raw as LanguageSetting)
    : "system";
}

export function formatReasoningEffort(effort?: ReasoningEffort | null): string {
  return t(`effort.${effort ?? "auto"}`);
}

/** Whole seconds, as the language writes them briefly ("9s", "9秒"). */
export function formatSeconds(seconds: number): string {
  return new Intl.NumberFormat(locale(), { style: "unit", unit: "second", unitDisplay: "narrow" }).format(
    seconds,
  );
}

export function formatElapsedSeconds(ms?: number | null): string {
  if (ms == null || ms < 0) return "";
  return ms < 500
    ? t("time.underOneSecond", { duration: formatSeconds(1) })
    : formatSeconds(Math.max(1, Math.round(ms / 1000)));
}

// ── Reactive application state ────────────────────────────────────────

export const phase = signal<AppPhase>("loading");
export const bootError = signal<string | null>(null);
export const toastError = signal<string | null>(null);

export const dataRoot = signal("");
export const workspaceRoot = signal("");
export const appearance = signal<AppearanceMode>("system");
export const language = signal<LanguageSetting>("system");

export const projects = signal<ProjectRecord[]>([]);
export const sessions = signal<Session[]>([]);
export const magpie = signal<Gateway | null>(null);
export const chatRoute = signal<RouteConfig | null>(null);
export const settingsSnapshot = signal<SettingsSnapshot | null>(null);

export const activeSessionId = signal<string | null>(null);
export const turns = signal<EnrichedTurn[]>([]);
export const imageDataUrls = signal<Record<string, string | null>>({});

export const streamingText = signal("");
export const streamingElapsedSec = signal(0);
export const olderBefore = signal<number | null>(null);
export const sending = signal(false);

// Composer & inline edit state
export const composerText = signal("");
export const pendingAttachments = signal<AttachmentRef[]>([]);
export const editingRunId = signal<string | null>(null);
export const editingText = signal("");

export const grantedFeatures = signal<readonly string[]>([]);
export const incognitoAvailable = computed(() => grantedFeatures().includes("knowledge/memory"));

// Layout & drawers
export const layout = signal(defaultLayout([]));
export const settingsOpen = signal(false);
export const sidebarOpen = computed(() => visible(layout(), "sessions"));
export const inspectorOpen = computed(() => visible(layout(), "inspector"));
export const memoriesOpen = computed(() => visible(layout(), "memories"));
export const chatOpen = computed(() => visible(layout(), "chat"));

const persistence = layoutPersistence(bridge, grantedFeatures, adoptLayout, showError);

export function changeLayout(next: LayoutDoc): void {
  if (JSON.stringify(next) === JSON.stringify(layout())) return;
  adoptLayout(next);
  persistence.edit(next);
}

function adoptLayout(next: LayoutDoc): void {
  const loadMemory = !memoriesOpen() && visible(next, "memories");
  const loadInspector = !inspectorOpen() && visible(next, "inspector");
  batch(() => {
    layout.set(next);
    markReading();
  });
  if (loadMemory) void loadMemories();
  if (loadInspector) refreshInspector();
}

export function resetLayout(): void {
  batch(() => {
    settingsOpen.set(false);
    adoptLayout(defaultLayout(grantedFeatures()));
  });
  persistence.reset();
}

export function closeSettings(): void {
  batch(() => {
    settingsOpen.set(false);
    markReading();
  });
}

export function showChat(): void {
  closeSettings();
  changeLayout(openPanel(layout(), "chat", grantedFeatures()));
}

export function toggleSidebar(): void {
  changeLayout(togglePanel(layout(), "sessions", grantedFeatures()));
}

export const projectModal = signal<ProjectModalState>(null);
export const purgeConfirmation = signal<PurgeConfirmation | null>(null);

// The memories view: loaded pages and continuation state for each section.
export const memorySections = signal<Record<MemorySectionKey, MemorySlice>>(emptySections());
export const memoryListEmpty = computed(() =>
  MEMORY_SECTIONS.every(key => memorySections()[key].items.length === 0),
);
/** What the last memory list said about distillation; `null` until it loads. */
export const memoryDistillation = signal<DistillationState | null>(null);
export const distillationHealth = computed<DistillationHealth | null>(() => {
  const state = memoryDistillation();
  return state && typeof state === "object" ? state.active : null;
});
export const distillationFailure = computed<DistillationFailure | null>(() => distillationHealth()?.failure ?? null);
export const dismissedDistillationStreak = signal<number | null>(null);

export function dismissDistillationFailure(sinceMs: number): void {
  dismissedDistillationStreak.set(sinceMs);
}

export const memoryListError = signal<MemoryListError | null>(null);
export const memoryListLoading = signal(false);
export const expandedProjects = signal<Record<string, boolean>>({});
export const chatsExpanded = signal(true);
export const expandedWorkedRuns = signal<Record<string, boolean>>({});
export const copiedId = signal<string | null>(null);
export const workspaceFiles = signal<string[]>([]);
export const workspaceFileQuery = signal("");

const inboxQuiet = signal(true);
const inbox = signal<{ era: string | null; gates: Gate[] }>({ era: null, gates: [] });
export const gateReveal = signal<{ key: string } | null>(null);
export const inboxTriage = computed(() => triage(inbox().era, inbox().gates, sessions(), projects()));
export const answering = signal<Record<string, boolean>>({});
export const runtimeModes = signal<Mode["runtime"][]>([]);
export const candidates = signal<{ id: string }[]>([]);

// Derived selectors
export const activeSession = computed<Session | null>(() => {
  const sid = activeSessionId();
  return sid ? sessions().find((s) => s.head.id === sid) ?? null : null;
});

/** The open session expired: its originals are gone, so it shows no turns and takes no message. */
export const activeSessionExpired = computed(() => Boolean(activeSession()?.expiredAtMs));

export const activeProject = computed<ProjectRecord | null>(() => {
  const pid = activeSession()?.head.projectId;
  return pid ? projects().find((p) => p.id === pid) ?? null : null;
});

export const activeWorkspaceRoot = computed(() => {
  return activeSession()?.head.workspaceRoot || activeProject()?.workspaceRoot || workspaceRoot() || ".";
});
export const sessionQuery = signal("");
export const sessionSearch = signal<(SessionSearch & { query: string }) | null>(null);
export const searchRows = computed(() => {
  const result = sessionSearch();
  if (!result || result.query !== sessionQuery()) return [];
  const byId = new Map(sessions().map(s => [s.head.id, s]));
  return result.hits.flatMap(({ sessionId, excerpt }) => {
    const session = byId.get(sessionId);
    return session ? [{ session, excerpt }] : [];
  });
});

export const ungroupedSessions = computed(() => sessions().filter((s) => !projects().some(p => p.id === s.head.projectId)));
export const selectableModels = computed(() => magpie()?.models ?? []);
export const activeBranchOrigin = computed(() => {
  const session = activeSession();
  return session ? branchOrigin(session, sessions(), selectableModels()) : null;
});
const pendingRoute = linkedSignal<RouteConfig | null>(() => {
  activeSessionId();
  return null;
});
const pendingMemory = linkedSignal<SessionMemory>(() => {
  activeSessionId();
  return "profile";
});

function sessionMemory(session: Session | null): SessionMemory {
  if (!session) return pendingMemory();
  return session.head.memory ? "profile" : "off";
}

export const composerMemory = computed(() => sessionMemory(activeSession()));

export const composerRoute = computed<RouteConfig | null>(() => {
  const session = activeSession();
  return session ? session.head.route : pendingRoute() ?? chatRoute();
});

export const defaultFollowers = computed(() => {
  const route = chatRoute();
  const followers = sessions().filter(({ head, expiredAtMs }) =>
    expiredAtMs == null && head.route?.binding === "default" &&
    head.route.model === route?.model && head.route.reasoningEffort === (route?.reasoningEffort ?? null),
  );
  return {
    count: followers.length,
    running: followers.filter(s => s.state === "running" || s.state === "stopping").length,
  };
});

export const selectedModel = computed<ModelInfo | null>(() =>
  selectableModels().find((m) => m.id === composerRoute()?.model) ?? null,
);

export function gatewayStatus(report: Gateway | null): string {
  if (!report) return t("magpie.detecting");
  if (report.connection === "online" && !report.models.length) return t("magpie.empty");
  return t(`magpie.${report.connection}`);
}

export function missingChatRouteError(): string | null {
  if (activeSession() && activeSession()?.head.agent !== "builtin") return null;
  if (selectedModel()) return null;
  return selectableModels().length ? t("errors.noChatModel") : gatewayStatus(magpie());
}

export const selectedModelSupportsReasoning = computed(() => Boolean(selectedModel()?.reasoning.length));

export async function refreshModels() {
  const read = settingsRead;
  await withErrorToast(async () => {
    const report = await bridge.refreshModels();
    if (read === settingsRead) magpie.set(report);
  });
}

export const anyTurnActive = signal(false);
export const isStreamingActive = computed(() => {
  const state = activeSession()?.state;
  return state === "running" || state === "stopping";
});

export const activeGates = computed(() => {
  const { era, gates } = inbox();
  return gates.filter(g => g.root === activeSessionId()).map(gate => ({ ...gate, era }));
});
export const sessionQueue = computed(() => activeSession()?.pending ?? []);
export const pendingGateCount = computed(() => inbox().gates.length);
export const pendingBySession = computed(() => {
  const counts: Record<string, number> = {};
  for (const gate of inbox().gates) counts[gate.root] = (counts[gate.root] ?? 0) + 1;
  return counts;
});

const seenTurns = signal<SeenTurns>({});
export const readingId = () => !settingsOpen() && chatOpen() ? activeSessionId() : null;
export const notifySnapshot = computed<NotifySnapshot>(() => ({
  era: inbox().era, quiet: inboxQuiet(), gates: inbox().gates, sessions: sessions(),
  reading: readingId(), active: appLifecycle() === "active",
}));
export const badgeCount = computed(() => phase() === "ready" ? pendingGateCount() : 0);

function markReading(): void {
  const id = readingId();
  const row = id && sessions().find(s => s.head.id === id);
  if (row) seenTurns.update(prev => markSeen(prev, row));
}

export const sessionAttention = computed<Record<string, SessionAttention>>(() => {
  const counts = pendingBySession();
  const seen = seenTurns();
  return Object.fromEntries(sessions().map(s => {
    const id = s.head.id;
    return [id, attentionOf(s, counts[id] ?? 0, seen[id])];
  }));
});
export const attentionSectionList = computed(() => attentionSections(sessions(), pendingBySession(), seenTurns()));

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

export interface RunActivityRow {
  runId: string;
  status: string;
  tool: string;
  summary: string;
  elapsedMs?: number | null;
}

export const sessionRunActivity = computed<RunActivityRow[]>(() => {
  const rows: RunActivityRow[] = [];
  for (const turn of turns()) {
    for (const call of turn.items) {
      if (call.content.type === "tool_call") {
        rows.push({
          runId: turn.runId,
          status: call.status,
          tool: call.content.tool_name,
          summary: call.content.summary.trim(),
          elapsedMs: turn.elapsedMs,
        });
      }
    }
  }
  return rows;
});

// Internal non-reactive tracking
let stopInbox: (() => void) | undefined;
let stopSession: (() => void) | undefined;
let sessionGeneration = 0;
let inboxGeneration = 0;
let sessionRead = 0;
let searchRead = 0;
let projectRead = 0;
let memoryRead = 0;
let settingsRead = 0;
const history = signal<Entry[]>([]);
export const agentOptions = computed(() => {
  const head = activeSession()?.head;
  return head && head.agent !== "builtin" ? latestAgentOptions(history(), head) : null;
});
export const sessionUsage = computed(() => {
  const entries = history();
  const live = isStreamingActive() && liveUsage(entries);
  return live ? { ...live, live: true } : turnUsage(entries);
});
let historyGeneration = 0;
let tickerSession: string | null = null;
let elapsedTimer: number | null = null;
let copyResetTimer: number | null = null;
let toastTimer: number | null = null;
const imageLoadingPaths = new Set<string>();

export function showError(err: unknown): void {
  toastError.set(err instanceof Error ? err.message : String(err));
  if (toastTimer !== null) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    toastError.set(null);
    toastTimer = null;
  }, 5000);
}

export function dismissError(): void {
  toastError.set(null);
}

async function withErrorToast<T>(fn: () => Promise<T>): Promise<T | null> {
  try {
    return await fn();
  } catch (err) {
    showError(err);
    return null;
  }
}

function applyAppearance(raw?: string | null): AppearanceMode {
  const mode = normalizeAppearance(raw);
  appearance.set(mode);
  setColorScheme(mode);
  return mode;
}

/** Shows the desktop in `raw`'s language: `null` for "system" follows the system's. */
function applyLanguage(raw?: string | null): LanguageSetting {
  const choice = normalizeLanguage(raw);
  language.set(choice);
  setLocale(choice === "system" ? null : choice);
  return choice;
}

function applySharedBootstrap(bootstrap: DaemonBootstrap, settings: SettingsSnapshot | null): void {
  const mode = applyAppearance(settings?.appearance);
  if (settings) applyLanguage(settings.language);
  batch(() => {
    appearance.set(mode);
    if (settings?.workspaceRoot || bootstrap.workspaceRoot) {
      workspaceRoot.set(settings?.workspaceRoot || bootstrap.workspaceRoot);
    }
    runtimeModes.set(bootstrap.runtimeModes);
    grantedFeatures.set(bootstrap.features ?? []);
    magpie.set(bootstrap.magpie);
    chatRoute.set(bootstrap.chatRoute);
    // A gateway status notification must not reset unsaved Settings drafts.
    if (JSON.stringify(settingsSnapshot()) !== JSON.stringify(settings)) settingsSnapshot.set(settings);
  });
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
    streamingElapsedSec.set(Math.max(0, Math.floor((Date.now() - startedAt) / 1000)));
  }, 1000);
}

function syncTicker() {
  const id = isStreamingActive() ? activeSessionId() : null;
  if (id === tickerSession) return;
  tickerSession = id;
  if (id) startElapsedTicker();
  else stopElapsedTicker();
}

const sortProjects = (list: ProjectRecord[]) =>
  [...list].sort((a, b) => (b.updatedAtTs || 0) - (a.updatedAtTs || 0));

function upsertSorted<T>(
  sig: { update: (fn: (prev: T[]) => T[]) => void },
  item: T,
  idOf: (x: T) => string,
  sort: (list: T[]) => T[],
): void {
  const id = idOf(item);
  sig.update((prev) => sort([item, ...prev.filter((x) => idOf(x) !== id)]));
}

function ensureImageDataUrlsForTurns(turnList: EnrichedTurn[], wsRoot: string): void {
  const generation = sessionGeneration;
  const cache = imageDataUrls();
  for (const turn of turnList) {
    for (const art of turn.artifacts ?? []) {
      if (!art.isImage || art.path in cache || imageLoadingPaths.has(art.path)) {
        continue;
      }
      imageLoadingPaths.add(art.path);
      bridge
        .readImageDataUrl(art.path, wsRoot)
        .then((url) => generation === sessionGeneration && imageDataUrls.update((prev) => ({ ...prev, [art.path]: url })))
        .catch(() => generation === sessionGeneration && imageDataUrls.update((prev) => ({ ...prev, [art.path]: null })))
        .finally(() => imageLoadingPaths.delete(art.path));
    }
  }
}

function renderHistory() {
  const next = displayTurns(history());
  turns.set(next);
  ensureImageDataUrlsForTurns(next, activeWorkspaceRoot());
}

export async function loadOlder(): Promise<void> {
  const id = activeSessionId();
  const before = olderBefore();
  if (!id || !before) return;
  const generation = historyGeneration;
  await withErrorToast(async () => {
    const page = await bridge.history(id, before);
    if (generation !== historyGeneration || before !== olderBefore()) return;
    history.set([...page.entries, ...history()]);
    olderBefore.set(page.before);
    renderHistory();
  });
}

function applyFrame(frame: SessionFrame) {
  const { entries, draft, head } = frame.data;
  if (frame.previous === null) {
    historyGeneration++;
    history.set(entries);
    const first = entries[0]?.seq;
    olderBefore.set(first && head && first > head.visibleFrom ? first : null);
  } else if (entries.length) {
    history.update(previous => previous.concat(entries));
  }
  batch(() => {
    if (frame.previous === null || entries.length) renderHistory();
    streamingText.set(draft?.text ?? "");
  });
  if (inspectorOpen() && entries.some(e => e.kind === "turnEnd")) refreshInspector();
}

function follow(id: string | null) {
  const generation = ++sessionGeneration;
  stopSession?.();
  stopSession = undefined;
  historyGeneration++;
  history.set([]);
  imageLoadingPaths.clear();
  batch(() => {
    activeSessionId.set(id);
    sessionCapabilities.set(null);
    sessionCapabilitiesLoading.set(false);
    markReading();
    turns.set([]);
    olderBefore.set(null);
    streamingText.set("");
    expandedWorkedRuns.set({});
    imageDataUrls.set({});
    workspaceFiles.set([]);
    cancelEditTurn();
  });
  syncTicker();
  if (!id || activeSessionExpired()) return;
  stopSession = bridge.watchSession(id, frame => {
    if (sessionGeneration !== generation) return;
    if ("type" in frame) {
      void withErrorToast(async () => {
        await refreshSessions();
        if (generation === sessionGeneration) showError(frame.message);
      });
      return;
    }
    applyFrame(frame);
  });
  if (inspectorOpen()) refreshInspector();
}

function roots(rows: Session[]) {
  return rows.filter(s => !s.head.parent).sort((a, b) => b.lastActivityMs - a.lastActivityMs);
}

function adoptSessions(rows: Session[], initial = false) {
  const current = activeSessionId();
  const wasExpired = activeSessionExpired();
  batch(() => {
    anyTurnActive.set(rows.some(row => row.state === "running" || row.state === "stopping"));
    const next = roots(rows);
    sessions.set(next);
    seenTurns.update(prev => reconcileSeen(prev, next, readingId()));
  });
  if (initial || (current && !activeSession())) {
    follow(sessions().find(s => !s.expiredAtMs)?.head.id ?? null);
  } else if (wasExpired !== activeSessionExpired()) {
    follow(current);
  }
  syncTicker();
  for (const id of queuedDrafts.keys()) {
    if (!rows.some(row => row.pending?.includes(id))) queuedDrafts.delete(id);
  }
}

const MAX_SEARCH_BYTES = 256;

function clampUtf8(text: string, maxBytes: number): string {
  let bytes = 0;
  let end = 0;
  for (const ch of text) {
    const cp = ch.codePointAt(0)!;
    const size = cp <= 0x7f ? 1 : cp <= 0x7ff ? 2 : cp <= 0xffff ? 3 : 4;
    if (bytes + size > maxBytes) break;
    bytes += size;
    end += ch.length;
  }
  return text.slice(0, end);
}

export async function searchSessions(raw: string) {
  const text = clampUtf8(raw, MAX_SEARCH_BYTES);
  sessionQuery.set(text);
  const read = ++searchRead;
  if (!text.trim()) {
    sessionSearch.set(null);
    return;
  }
  try {
    const result = await bridge.searchSessions(text);
    if (read === searchRead) sessionSearch.set({ query: text, ...result });
  } catch (err) {
    if (read === searchRead) showError(err);
  }
}

async function refreshSessions() {
  const read = ++sessionRead;
  const rows = await bridge.listSessions();
  if (read === sessionRead) adoptSessions(rows);
}

async function refreshProjects() {
  const read = ++projectRead;
  const rows = await bridge.listProjects();
  if (read === projectRead) projects.set(sortProjects(rows));
}

async function refreshSettings() {
  const read = ++settingsRead;
  const { bootstrap, settings } = await bridge.connectBootstrap();
  if (read === settingsRead) applySharedBootstrap(bootstrap, settings);
}

// miumiu-client validates continuity and reconnects. Every reset invalidates
// command views even when the new process reuses the settings revision.
async function refreshHints(frame: InboxFrame, previous: Hints | undefined) {
  const hints = frame.data.hints;
  const changed = (key: keyof Hints) => frame.previous === null || previous?.[key] !== hints[key];
  const jobs: Promise<unknown>[] = [];
  if (changed("sessions")) {
    jobs.push(refreshSessions());
    if (sessionQuery().trim()) jobs.push(searchSessions(sessionQuery()));
  }
  if (changed("projects")) jobs.push(refreshProjects());
  if (changed("settings")) jobs.push(refreshSettings());
  if (changed("ui")) jobs.push(persistence.read());
  if (changed("memory") && memoriesOpen()) jobs.push(loadMemories());
  await Promise.all(jobs);
}

function watchInbox() {
  const generation = ++inboxGeneration;
  stopInbox?.();
  let reset = 0;
  let previous: Hints | undefined;
  stopInbox = bridge.watchInbox(async frame => {
    if (generation !== inboxGeneration) return;
    if ("type" in frame) return showError(frame.message);
    const baseline = frame.previous === null;
    if (baseline) {
      reset++;
      inboxQuiet.set(true);
    }
    const epoch = reset;
    inbox.update(current => ({ era: frame.era, gates: openGates(current.gates, frame) }));
    try {
      await refreshHints(frame, previous);
      if (epoch === reset) previous = frame.data.hints;
    } catch (err) {
      if (epoch !== reset || generation !== inboxGeneration) return;
      previous = undefined;
      showError(err);
    } finally {
      if (baseline && generation === inboxGeneration && epoch === reset) inboxQuiet.set(false);
    }
  });
}

let pendingPress: PressTarget | null = null;

export function routeNotificationPress(target: PressTarget): void {
  if (phase() !== "ready") {
    pendingPress = target;
    return;
  }
  if (target.kind === "gate") openGate(target.locator);
  else if (sessions().some(s => s.head.id === target.root)) void selectSession(target.root);
}

export function openGate(loc: GateLocator): boolean {
  const { era, gates } = inbox();
  const gate = resolveGate(era, gates, loc);
  if (!gate) {
    gateReveal.set(null);
    showError(t("inbox.stale"));
    return false;
  }
  batch(() => {
    if (loc.root === activeSessionId()) showChat();
    else selectSession(loc.root);
    gateReveal.set({ key: gateKey(gate) });
  });
  return true;
}

export function openNextGate(): boolean {
  const loc = nextRequest(inboxTriage(), activeSessionId());
  return loc ? openGate(loc) : false;
}

export async function submitGate(gate: Gate, command: GateCommand) {
  if (answering()[gate.id]) return;
  answering.update(prev => ({ ...prev, [gate.id]: true }));
  try {
    await bridge.submitGate(gate.id, command);
  } catch (error) {
    const status = rpcCode(error);
    if (status !== "NotFound" && status !== "Conflict") return showError(error);
    showError(t("inbox.changed"));
    // A different owner won. Ask for a new authoritative snapshot, never
    // retry the old choice against a new revision.
    inboxQuiet.set(true);
    inbox.set({ era: null, gates: [] });
    gateReveal.set(null);
    watchInbox();
  } finally {
    answering.update(prev => {
      const next = { ...prev };
      delete next[gate.id];
      return next;
    });
  }
}

let lifecycle = 0;
let generation = 0;
export const service = signal<CoreStatus | null>(null);
export const restartRequired = signal(false);

export function cleanupStore(): void {
  anyTurnActive.set(false);
  lifecycle++;
  persistence.dispose();
  stopElapsedTicker();
  inboxGeneration++;
  sessionGeneration++;
  historyGeneration++;
  sessionRead++;
  searchRead++;
  sessionQuery.set("");
  sessionSearch.set(null);
  projectRead++;
  settingsRead++;
  memoryRead++;
  stopInbox?.();
  stopSession?.();
  stopInbox = stopSession = undefined;
  queuedDrafts.clear();
}

function failed(status: CoreStatus) {
  cleanupStore();
  service.set(status);
  phase.set("failed");
}

export function watchCore() {
  return bridge.watchCore(status => {
    if (phase() === "stopping" || status.generation < generation) return;
    generation = status.generation;
    if (status.phase === "failed") failed(status);
  });
}

export async function shutdownCore() {
  phase.set("stopping");
  cleanupStore();
  await bridge.shutdownCore();
}

export function restartCore() {
  if (phase() !== "failed" && phase() !== "ready") return;
  generation++;
  cleanupStore();
  void start(bridge.restartCore, "restarting");
}

export function resetState() {
  if (phase() === "recovery") void start(bridge.resetState, "loading");
}

export function initApp() {
  return start(bridge.coreStatus, "loading");
}

async function start(open: () => Promise<CoreStatus>, progress: "loading" | "restarting") {
  const current = ++lifecycle;
  try {
    inboxQuiet.set(true);
    phase.set(progress);
    bootError.set(null);
    const status = await open();
    if (current !== lifecycle) return;
    generation = status.generation;
    service.set(status);
    if (status.phase === "failed") return failed(status);
    if (status.phase === "recovery") {
      phase.set("recovery");
      return;
    }
    restartRequired.set(false);
    toastError.set(null);
    inbox.set({ era: null, gates: [] });
    gateReveal.set(null);
    const launch = await bridge.getLaunchState();
    if (current !== lifecycle) return;
    applyAppearance(launch.appearance);
    applyLanguage(launch.language);
    batch(() => {
      dataRoot.set(launch.dataRoot);
    });
    if (launch.needsSetup) {
      magpie.set(null);
      phase.set("onboarding");
      void bridge.probeMagpie({}).then(report => {
        if (current === lifecycle) magpie.set(report);
      }).catch(error => {
        if (current === lifecycle) {
          magpie.set({
            baseUrl: null,
            source: null,
            connection: "unreachable",
            detail: error instanceof Error ? error.message : String(error),
            models: [],
          });
          showError(error);
        }
      });
      return;
    }
    await connectAndLoadWorkspace(current);
  } catch (err) {
    if (current !== lifecycle) return;
    bootError.set(err instanceof Error ? err.message : String(err));
    phase.set("error");
  }
}

async function connectAndLoadWorkspace(current: number): Promise<void> {
  const { bootstrap, settings } = await bridge.connectBootstrap();
  if (current !== lifecycle) return;
  applySharedBootstrap(bootstrap, settings);
  dataRoot.set(bootstrap.dataRoot);
  projects.set(sortProjects(bootstrap.projects));
  adoptSessions(bootstrap.sessions, true);
  closeSettings();
  watchInbox();
  phase.set("ready");
  if (pendingPress) {
    const target = pendingPress;
    pendingPress = null;
    routeNotificationPress(target);
  }
}

async function finishOnboarding(action: () => Promise<unknown>): Promise<void> {
  const current = ++lifecycle;
  try {
    phase.set("loading");
    toastError.set(null);
    await action();
  } catch (err) {
    if (current !== lifecycle) return;
    showError(err);
    phase.set("onboarding");
    return;
  }
  if (current !== lifecycle) return;
  try {
    await connectAndLoadWorkspace(current);
  } catch (err) {
    if (current !== lifecycle) return;
    bootError.set(String(err));
    phase.set("error");
  }
}

export const completeOnboarding = (input: SubmitSetupRequest) =>
  finishOnboarding(() => bridge.submitSetup(input));
export const skipOnboarding = () => finishOnboarding(bridge.skipSetup);

export function selectSession(id: string) {
  follow(id);
  showChat();
}

async function openChat(...args: Parameters<typeof bridge.openSession>) {
  const generation = sessionGeneration;
  const session = await bridge.openSession(...args);
  sessionRead++;
  upsertSorted(sessions, session, s => s.head.id, roots);
  if (generation !== sessionGeneration) return null;
  selectSession(session.head.id);
  return session;
}

function memoryOption(memory: SessionMemory): Pick<Options, "memory"> {
  return memory === "off" ? { memory } : {};
}

function newChatOptions(extra: Partial<Options> = {}): Options {
  const route = pendingRoute();
  return {
    projectId: null, ...extra, ...memoryOption(pendingMemory()),
    ...(route ? { agent: { kind: "pinned", ...route } as const } : {}),
  };
}

export async function createNewChat(projectId?: string | null): Promise<void> {
  if (!(activeSession() ? chatRoute() : composerRoute()) && !projectId) {
    follow(null);
    showChat();
    return;
  }
  await withErrorToast(async () => {
    await openChat(newChatOptions({ projectId: projectId ?? null }));
    if (projectId) expandedProjects.update(prev => ({ ...prev, [projectId]: true }));
  });
}

export function createProject(input: {
  name: string;
  workspaceRoot?: string | null;
  instructions?: string | null;
}): Promise<ProjectRecord | null> {
  return withErrorToast(async () => {
    const created = await bridge.createProject({
      name: input.name.trim(),
      workspaceRoot: input.workspaceRoot?.trim() || null,
      instructions: input.instructions?.trim() || null,
    });
    projectRead++;
    upsertSorted(projects, created, (p) => p.id, sortProjects);
    expandedProjects.update((prev) => ({ ...prev, [created.id]: true }));
    projectModal.set(null);
    return created;
  });
}

export function updateProject(
  project: ProjectRecord,
  input: { name?: string; workspaceRoot?: string | null; instructions?: string | null },
): Promise<ProjectRecord | null> {
  return withErrorToast(async () => {
    const updated = await bridge.updateProject(project, {
      name: input.name?.trim(),
      workspaceRoot: input.workspaceRoot !== undefined ? input.workspaceRoot?.trim() || null : undefined,
      instructions: input.instructions !== undefined ? input.instructions?.trim() || null : undefined,
    });
    projectRead++;
    upsertSorted(projects, updated, (p) => p.id, sortProjects);
    projectModal.set(null);
    if (inspectorOpen() && activeProject()?.id === project.id) await refreshWorkspaceFiles();
    return updated;
  });
}

export async function deleteProject(project: ProjectRecord): Promise<void> {
  await withErrorToast(async () => {
    await bridge.deleteProject(project);
    projectRead++;
    projects.update(prev => prev.filter(p => p.id !== project.id));
    projectModal.set(null);
  });
}

function updatePurgeConfirmation(sessionId: string, patch: Partial<PurgeConfirmation>): void {
  purgeConfirmation.update((prev) => (prev?.sessionId === sessionId ? { ...prev, ...patch } : prev));
}

/** Opens the purge confirmation for a session and fetches what purging it would do. */
export async function openPurgeConfirmation(sessionId: string, title: string): Promise<void> {
  purgeConfirmation.set({ sessionId, title, preview: null, changedSincePreview: false, busy: true });
  try {
    updatePurgeConfirmation(sessionId, { preview: await bridge.purgePreview(sessionId), busy: false });
  } catch (err) {
    closePurgeConfirmation();
    showError(err);
  }
}

export function closePurgeConfirmation(): void {
  purgeConfirmation.set(null);
}

/**
 * Purges the session with the digest of the preview shown. The daemon refuses
 * once the session or its memories changed since: the preview is fetched
 * again for the owner to look over. The list then chooses a surviving chat.
 */
export async function confirmPurge(): Promise<void> {
  const pending = purgeConfirmation();
  if (!pending?.preview || pending.busy || pending.preview.blocked.length > 0) return;
  const { sessionId, preview } = pending;
  updatePurgeConfirmation(sessionId, { busy: true });
  try {
    await bridge.purgeSession(sessionId, preview.digest);
  } catch (err) {
    if (rpcCode(err) !== "Conflict") {
      updatePurgeConfirmation(sessionId, { busy: false });
      showError(err);
      return;
    }
    try {
      const fresh = await bridge.purgePreview(sessionId);
      updatePurgeConfirmation(sessionId, { preview: fresh, changedSincePreview: true, busy: false });
    } catch (refetchErr) {
      closePurgeConfirmation();
      showError(refetchErr);
    }
    return;
  }
  closePurgeConfirmation();
  await withErrorToast(refreshSessions);
}

/** Opens the memories view with the memories as they are now, or closes it. */
export function toggleMemoriesPanel(): void {
  if (memoriesOpen() && !chatOpen()) return showChat();
  changeLayout(togglePanel(layout(), "memories", grantedFeatures()));
}

/** A refresh invalidates every outstanding continuation, even when the refresh fails. */
export async function loadMemories(): Promise<void> {
  const read = ++memoryRead;
  memoryListLoading.set(true);
  try {
    const pages = await Promise.all(MEMORY_SECTIONS.map(key => bridge.listMemories(sectionQuery(key, null))));
    if (read !== memoryRead) return;
    const next = emptySections();
    MEMORY_SECTIONS.forEach((key, i) => { next[key] = firstSlice(key, pages[i]); });
    batch(() => {
      memorySections.set(next);
      memoryDistillation.set(pages[0].distillation ?? null);
      memoryListError.set(null);
    });
  } catch (err) {
    if (read !== memoryRead) return;
    const previous = { ...memorySections() };
    for (const key of MEMORY_SECTIONS) {
      if (previous[key].loading || previous[key].error !== null) {
        previous[key] = { ...previous[key], loading: false, error: null };
      }
    }
    memorySections.set(previous);
    memoryListError.set(
      rpcCode(err) === "Unavailable"
        ? { kind: "disabled" }
        : { kind: "failed", message: err instanceof Error ? err.message : String(err) },
    );
  } finally {
    if (read === memoryRead) memoryListLoading.set(false);
  }
}

export async function loadMoreMemories(key: MemorySectionKey): Promise<void> {
  const slice = memorySections()[key];
  if (!slice.next || slice.loading || memoryListLoading()) return;
  const read = memoryRead;
  const after = slice.next;
  memorySections.set({ ...memorySections(), [key]: { ...slice, loading: true, error: null } });
  try {
    const page = await bridge.listMemories(sectionQuery(key, after));
    if (read !== memoryRead) return;
    const next = appendPage(key, memorySections()[key], page, t("errors.memoryPageRepeated"));
    batch(() => {
      memorySections.set({ ...memorySections(), [key]: next });
      memoryListError.set(null);
      if (page.distillation != null) memoryDistillation.set(page.distillation);
    });
  } catch (err) {
    if (read !== memoryRead) return;
    const error = rpcCode(err) === "Unavailable"
      ? t("errors.memoryNotEnabled")
      : (err instanceof Error ? err.message : String(err));
    const current = memorySections()[key];
    memorySections.set({ ...memorySections(), [key]: { ...current, loading: false, error } });
  }
}

/** Runs a change to one memory; a conflict means it changed meanwhile, so the list is fetched again. */
async function changeMemory(change: () => Promise<unknown>): Promise<boolean> {
  try {
    await change();
  } catch (err) {
    if (rpcCode(err) === "Conflict") {
      await loadMemories();
      showError(t("errors.memoryChanged"));
    } else {
      showError(err);
    }
    return false;
  }
  await loadMemories();
  return true;
}

export const addMemory = (memoryClass: MemoryClass, text: string, scope: MemoryView["scope"]) =>
  changeMemory(() => bridge.addMemory(memoryClass, text.trim(), scope));

export const confirmMemory = (memory: MemoryView, text?: string) =>
  changeMemory(() => bridge.confirmMemory(memory.id, memory.revision, text?.trim()));

export const undoMerge = (memory: MemoryView) =>
  changeMemory(() => bridge.undoMerge(memory.id, memory.revision));

export const editMemory = (memory: MemoryView, text: string) =>
  changeMemory(() => bridge.editMemory(memory.id, text.trim(), memory.revision));

export const forgetMemory = (memory: MemoryView) =>
  changeMemory(() => bridge.forgetMemory(memory.id, memory.revision));

/** Forgets every distilled memory and returns how many; the owner's own stay. */
export function clearDistilledMemories(): Promise<number | null> {
  return withErrorToast(async () => {
    const forgotten = await bridge.clearDistilledMemories();
    await loadMemories();
    return forgotten;
  });
}

/** A memory with where it came from; `null` (and an error shown) when it cannot be read. */
export const memoryDetail = (id: string): Promise<MemoryDetail | null> =>
  withErrorToast(() => bridge.memory(id));

export const toggleProjectExpanded = (projectId: string) =>
  expandedProjects.update((prev) => ({ ...prev, [projectId]: prev[projectId] === false }));

export const isProjectExpanded = (projectId: string) => expandedProjects()[projectId] !== false;

export const toggleWorkedRun = (runId: string) =>
  expandedWorkedRuns.update((prev) => ({ ...prev, [runId]: !prev[runId] }));

interface Draft {
  text: string;
  attachments: AttachmentRef[];
}

// Only the sender can restore local file selections. Other clients get
// receipt ids, never the contents of an uncommitted input.
const queuedDrafts = new Map<string, Draft>();

async function submit(id: string, draft: Draft) {
  const receiptId = crypto.randomUUID();
  const receipt = await bridge.sendInput(id, receiptId, draft.text, draft.attachments);
  if (receipt.status === "pending") {
    queuedDrafts.set(receiptId, draft);
    void withErrorToast(refreshSessions);
  } else if (receipt.status !== "accepted") {
    throw new Error(t("queued.noLongerQueued"));
  }
}

export async function sendMessage(): Promise<void> {
  const text = composerText().trim();
  const attachments = pendingAttachments();
  if (sending() || activeSessionExpired() || (!text && !attachments.length)) return;
  const error = missingChatRouteError();
  if (error) return showError(error);
  sending.set(true);
  try {
    const session = activeSession() ?? await openChat(newChatOptions());
    if (!session) return;
    await submit(session.head.id, { text, attachments });
    if (composerText().trim() === text) composerText.set("");
    pendingAttachments.update(prev => prev.filter(a => !attachments.includes(a)));
  } catch (err) {
    showError(err);
  } finally {
    sending.set(false);
  }
}

export async function withdrawQueued(receipt: string) {
  const sid = activeSessionId();
  if (!sid) return;
  try {
    const draft = queuedDrafts.get(receipt);
    await bridge.withdraw(sid, receipt);
    queuedDrafts.delete(receipt);
    if (draft) restoreToComposer(draft.text, draft.attachments);
  } catch (err) {
    showError(["NotFound", "Conflict"].includes(rpcCode(err) ?? "") ? t("queued.noLongerQueued") : err);
  }
  await withErrorToast(refreshSessions);
}

/**
 * Puts a message that did not go out back into the composer, so it is never lost: in place of a
 * blank draft, or after the draft the owner has written since. Its attachments join the draft's.
 */
function restoreToComposer(text: string, attachments: AttachmentRef[] = []): void {
  const draft = composerText();
  batch(() => {
    composerText.set(draft.trim() === "" ? text : text === "" ? draft : `${draft.trimEnd()}\n\n${text}`);
    attach(attachments);
  });
}

/** Adds `items` to the composer's attachments, each file once. */
function attach(items: AttachmentRef[]): void {
  pendingAttachments.update((prev) => {
    const seen = new Set(prev.map((p) => p.path));
    return [...prev, ...items.filter((item) => !seen.has(item.path))];
  });
}

export async function cancelActiveRun(): Promise<void> {
  const id = activeSessionId();
  if (id && isStreamingActive()) await withErrorToast(() => bridge.stop(id));
}

export function startEditTurn(turn: EnrichedTurn, existingText: string): void {
  editingRunId.set(turn.runId);
  editingText.set(existingText);
}

export function cancelEditTurn(): void {
  editingRunId.set(null);
  editingText.set("");
}

// History is immutable. Editing branches at the preceding closed turn.
export async function submitEditTurn(turn: EnrichedTurn): Promise<void> {
  const session = activeSessionId();
  const text = editingText().trim();
  if (!session || !text || turn.before === null || sending()) return;
  sending.set(true);
  try {
    const fork = await openChat(undefined, { session, at: turn.before });
    if (!fork) return;
    try {
      await submit(fork.head.id, { text, attachments: [] });
    } catch (err) {
      restoreToComposer(text);
      throw err;
    }
  } catch (err) {
    showError(err);
  } finally {
    sending.set(false);
  }
}

export async function forkFromTurn(turn: EnrichedTurn): Promise<void> {
  const session = activeSessionId();
  const at = turn.end;
  if (session && at !== null) await withErrorToast(() => openChat(undefined, { session, at }));
}

function agentOf({ head }: Session): Agent {
  if (head.agent !== "builtin") return { kind: "external", profile: head.agent };
  if (head.route?.binding !== "pinned") return { kind: "builtin" };
  const { model, reasoningEffort } = head.route;
  return { kind: "pinned", model, reasoningEffort };
}

function openBranch(session: Session | null, agent: Agent, mode: Mode | undefined = session?.mode, memory?: "off") {
  return openChat({
    projectId: session?.head.projectId ?? null,
    ...memoryOption(memory ?? sessionMemory(session)),
    agent,
    mode: mode && { runtime: mode.runtime, interaction: mode.interaction },
  }, session ? { session: session.head.id, at: null } : undefined);
}

export async function changeSessionMemory(memory: SessionMemory) {
  if (!incognitoAvailable() || activeSessionExpired()) return;
  const session = activeSession();
  if (!session) {
    pendingMemory.set(memory);
    return;
  }
  if (session.head.memory && memory === "off") {
    await withErrorToast(() => openBranch(session, agentOf(session), session.mode, memory));
  }
}

export async function setAgentOption(option: string, value: AgentOptionValue | null): Promise<void> {
  const session = activeSession();
  if (!session || session.head.agent === "builtin" || activeSessionExpired()) return;
  const generation = sessionGeneration;
  await withErrorToast(async () => {
    await bridge.setAgentOption(session.head.id, option, value);
    if (generation === sessionGeneration) await refreshSessions();
  });
}

export async function changeMode(mode: Partial<Mode>) {
  await withErrorToast(async () => {
    const session = activeSession();
    if (!session) return openChat(newChatOptions({ mode }));
    const generation = sessionGeneration;
    const result = await bridge.changeMode(session.head.id, mode);
    if (generation !== sessionGeneration) return;
    if (result.kind === "needsBranch") return openBranch(session, agentOf(session), result.mode);
    if (inspectorOpen()) void refreshCapabilities();
    await refreshSessions();
  });
}

export async function refreshCandidates() {
  await withErrorToast(async () => candidates.set(await bridge.candidates()));
}

export async function changeAgent(id: string) {
  const session = activeSession();
  if ((session?.head.agent ?? "builtin") === id) return;
  await withErrorToast(() => openBranch(session, id === "builtin" ? { kind: "builtin" } : { kind: "external", profile: id }));
}

export async function setModelAndEffort(
  model: string,
  reasoningEffort: ReasoningEffort | null | undefined,
) {
  const session = activeSession();
  const route = { model, reasoningEffort: reasoningEffort ?? null };
  if (!session) {
    pendingRoute.set(route);
    return;
  }
  if (session.head.agent !== "builtin") return;
  const current = session.head.route;
  const saved = chatRoute();
  const followsCurrentDefault =
    current?.binding === "default" &&
    saved?.model === current.model &&
    (saved.reasoningEffort ?? null) === current.reasoningEffort;
  if (
    current?.model === model &&
    current.reasoningEffort === route.reasoningEffort &&
    (current.binding === "pinned" || followsCurrentDefault)
  ) return;
  await withErrorToast(() => openBranch(session, { kind: "pinned", ...route }));
}

export async function pickAttachments(): Promise<void> {
  const bytes = pendingAttachments().reduce((n, item) => n + (item.isImage ? item.sizeBytes ?? 0 : 0), 0);
  try {
    const picked = await bridge.pickFiles(bytes);
    if (picked.length) attach(picked);
  } catch {
    showError(t("errors.attachFiles"));
  }
}

export const removePendingAttachment = (path: string) =>
  pendingAttachments.update((prev) => prev.filter((a) => a.path !== path));

export async function copyMessageText(id: string, text: string): Promise<void> {
  await withErrorToast(async () => {
    await bridge.copyText(text);
    copiedId.set(id);
    if (copyResetTimer !== null) clearTimeout(copyResetTimer);
    copyResetTimer = setTimeout(() => {
      if (copiedId() === id) copiedId.set(null);
      copyResetTimer = null;
    }, 1500);
  });
}

export const openArtifact = (path: string, reveal = false) =>
  withErrorToast(() => bridge.openPath(path, reveal, activeWorkspaceRoot()));

export function toggleInspector(): void {
  changeLayout(togglePanel(layout(), "inspector", grantedFeatures()));
}

export const sessionCapabilities = signal<SessionCapabilities | null>(null);
export const sessionCapabilitiesLoading = signal(false);
let capabilityRead = 0;

function refreshInspector() {
  void refreshWorkspaceFiles();
  void refreshCapabilities();
}

export async function refreshCapabilities(): Promise<void> {
  const id = activeSessionId();
  if (!id || activeSessionExpired()) return;
  const generation = sessionGeneration;
  const read = ++capabilityRead;
  const current = () => generation === sessionGeneration && read === capabilityRead && id === activeSessionId();
  sessionCapabilitiesLoading.set(true);
  try {
    const view = await bridge.sessionCapabilities(id);
    if (current()) sessionCapabilities.set(view);
  } catch (error) {
    if (!current()) return;
    sessionCapabilities.set(null);
    showError(error);
  } finally {
    if (current()) sessionCapabilitiesLoading.set(false);
  }
}

export async function refreshWorkspaceFiles(queryOverride?: string): Promise<void> {
  if (queryOverride !== undefined) workspaceFileQuery.set(queryOverride);
  await withErrorToast(async () => {
    const generation = sessionGeneration;
    const query = workspaceFileQuery();
    const files = await bridge.listWorkspaceFiles(
        activeProject()?.id ?? null,
        activeSessionId(),
        query.trim() || null,
      );
    if (generation === sessionGeneration && query === workspaceFileQuery()) workspaceFiles.set(files);
  });
}

export async function updateLanguage(choice: LanguageSetting): Promise<void> {
  const prev = language();
  applyLanguage(choice);
  try {
    const res = await updateSettings({ language: choice });
    settingsRead++;
    settingsSnapshot.set(res.settings);
    applyLanguage(res.settings.language);
  } catch (err) {
    applyLanguage(prev);
    showError(err);
  }
}

export async function updateAppearance(mode: AppearanceMode): Promise<void> {
  const prev = appearance();
  applyAppearance(mode);
  try {
    const res = await updateSettings({ appearance: mode });
    settingsRead++;
    settingsSnapshot.set(res.settings);
    applyAppearance(res.settings.appearance);
  } catch (err) {
    applyAppearance(prev);
    showError(err);
  }
}

async function updateSettings(input: UpdateSettingsRequest) {
  const saved = await bridge.updateSettings(input);
  if (saved.restartRequired) restartRequired.set(true);
  return saved;
}

export function saveSettingsPatch(
  input: UpdateSettingsRequest,
): Promise<{ restartRequired: boolean } | null> {
  return withErrorToast(async () => {
    const res = await updateSettings(input);
    const changedRoute = input.magpie !== undefined || input.chatRoute !== undefined;

    if (changedRoute) {
      const { bootstrap, settings } = await bridge.connectBootstrap();
      applySharedBootstrap(bootstrap, settings ?? res.settings);
    } else {
      settingsRead++;
      settingsSnapshot.set(res.settings);
      if (res.settings.appearance) applyAppearance(res.settings.appearance);
      if (res.settings.language) applyLanguage(res.settings.language);
      if (res.settings.workspaceRoot) workspaceRoot.set(res.settings.workspaceRoot);
    }
    return { restartRequired: restartRequired() };
  });
}
