import { layoutPersistence } from "./layout/persistence";
import { defaultLayout, openPanel, togglePanel, visible, type LayoutDoc } from "./layout/doc";
import { batch, computed, locale, setColorScheme, signal } from "nsh";
import { setLocale, t } from "nsh/i18n";
import { bridge } from "./bridge";
import { httpStatus, refusalReason } from "./daemonError";
import {
  approvalRequested,
  approvalResolved,
  harnessView,
  progressed,
  queuedInputs,
  sameSettings,
  toolEnded,
  toolStarted,
  waitingForProjection,
  waitingForReconciliation,
  waitOfSent,
} from "./streamEvents";
import type {
  AppearanceMode,
  ApprovalDecision,
  ApprovalView,
  ArtifactRef,
  AttachmentRef,
  AttemptKey,
  ChatSessionSummary,
  ChatStreamEvent,
  DistillationState,
  ComposerReplyTarget,
  ConversationEvent,
  DaemonBootstrap,
  EnrichedTurn,
  LanguageSetting,
  MemoryClass,
  MemoryDetail,
  MemoryView,
  ModelSummary,
  ProjectRecord,
  ProviderSummary,
  QueuedInput,
  ReasoningEffort,
  ReconcileOutcome,
  RouteConfig,
  RoutingDecision,
  RuntimeBridgeEvent,
  SessionHarness,
  SessionHarnessUpdate,
  SessionHarnessView,
  SessionPurgePreview,
  SettingsSnapshot,
  SetupProviderOption,
  StreamingToolEntry,
  TopicRecord,
  TopicUpdatedEvent,
  UpdateSettingsRequest,
  UpdateTopicRequest,
} from "./types";

export type AppPhase = "loading" | "onboarding" | "ready" | "error";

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
export const setupProviders = signal<SetupProviderOption[]>([]);

export const projects = signal<ProjectRecord[]>([]);
export const sessions = signal<ChatSessionSummary[]>([]);
export const providers = signal<ProviderSummary[]>([]);
export const models = signal<ModelSummary[]>([]);
export const chatRoute = signal<RouteConfig | null>(null);
export const settingsSnapshot = signal<SettingsSnapshot | null>(null);

export const activeSessionId = signal<string | null>(null);
export const turns = signal<EnrichedTurn[]>([]);
export const sessionTopics = signal<TopicRecord[]>([]);
export const focusTopicId = signal<string | null>(null);
export const selectedTopicFilterId = signal<string | null>(null);
export const replyTarget = signal<ComposerReplyTarget | null>(null);
export const imageDataUrls = signal<Record<string, string | null>>({});

// Dedicated streaming signals for fine-grained reactivity during token deltas
export const streamingSessionId = signal<string | null>(null);
export const activeRequestId = signal<string | null>(null);
/** The id the streaming message was sent with: the daemon's view names it while it is queued. */
export const streamingMessageId = signal<string | null>(null);
export const streamingPromptText = signal("");
export const streamingAttachments = signal<AttachmentRef[]>([]);
export const streamingText = signal("");
export const streamingReasoning = signal("");
export const streamingTools = signal<StreamingToolEntry[]>([]);
export const streamingElapsedSec = signal(0);

// Composer & inline edit state
export const composerText = signal("");
export const pendingAttachments = signal<AttachmentRef[]>([]);
export const editingRunId = signal<string | null>(null);
export const editingText = signal("");

export const compiledFeatures = signal<readonly string[]>([]);

// Layout & drawers
export const layout = signal(defaultLayout([]));
export const settingsOpen = signal(false);
export const sidebarOpen = computed(() => visible(layout(), "sessions"));
export const inspectorOpen = computed(() => visible(layout(), "inspector"));
export const memoriesOpen = computed(() => visible(layout(), "memories"));
export const chatOpen = computed(() => visible(layout(), "chat"));

const persistence = layoutPersistence(bridge, compiledFeatures, adoptLayout, showError);

export function changeLayout(next: LayoutDoc): void {
  if (JSON.stringify(next) === JSON.stringify(layout())) return;
  adoptLayout(next);
  persistence.edit(next);
}

function adoptLayout(next: LayoutDoc): void {
  const loadMemory = !memoriesOpen() && visible(next, "memories");
  const loadFiles = !inspectorOpen() && visible(next, "inspector");
  layout.set(next);
  if (loadMemory) void loadMemories();
  if (loadFiles) void refreshWorkspaceFiles();
}

export function resetLayout(): void {
  settingsOpen.set(false);
  adoptLayout(defaultLayout(compiledFeatures()));
  persistence.reset();
}

export function showChat(): void {
  settingsOpen.set(false);
  changeLayout(openPanel(layout(), "chat", compiledFeatures()));
}

export function toggleSidebar(): void {
  changeLayout(togglePanel(layout(), "sessions", compiledFeatures()));
}

export const projectModal = signal<ProjectModalState>(null);
export const purgeConfirmation = signal<PurgeConfirmation | null>(null);

// The memories view: every memory not forgotten, as last fetched.
export const memoryList = signal<MemoryView[]>([]);
/** What the last memory list said about distillation; `null` until it loads. */
export const memoryDistillation = signal<DistillationState | null>(null);
export const memoryListError = signal<MemoryListError | null>(null);
export const memoryListLoading = signal(false);
export const expandedProjects = signal<Record<string, boolean>>({});
export const chatsExpanded = signal(true);
export const expandedWorkedRuns = signal<Record<string, boolean>>({});
export const copiedId = signal<string | null>(null);
export const workspaceFiles = signal<string[]>([]);
export const workspaceFileQuery = signal("");

// Requests that wait for the owner, in every session: as `/v1/approvals` last listed them,
// with the approval events since applied.
export const approvals = signal<ApprovalView[]>([]);
/** Requests whose answer is on its way, by id. */
export const answeringApprovals = signal<Record<string, boolean>>({});

/** The open session's harness view: its own settings and its latest attempt. */
export const sessionHarness = signal<SessionHarnessView | null>(null);
/** What routing chooses for the open session's settings: each harness, its mode, why one cannot run. */
export const harnessDecision = signal<RoutingDecision | null>(null);
/** Whether the owner's account of the open session's turn is on its way. */
export const reconciling = signal(false);
/** Whether the owner's "Try now" or "Stop waiting" for a held reply is on its way. */
export const projectionActing = signal(false);

// Derived selectors
export const activeSession = computed<ChatSessionSummary | null>(() => {
  const sid = activeSessionId();
  return sid ? sessions().find((s) => s.session_id === sid) ?? null : null;
});

/** The open session expired: its originals are gone, so it shows no turns and takes no message. */
export const activeSessionExpired = computed(() => Boolean(activeSession()?.expired_at_ts));

export const activeProject = computed<ProjectRecord | null>(() => {
  const pid = activeSession()?.project_id;
  return pid ? projects().find((p) => p.id === pid) ?? null : null;
});

export const topicById = computed<Record<string, TopicRecord>>(() => {
  const map: Record<string, TopicRecord> = {};
  for (const t of sessionTopics()) map[t.topicId] = t;
  return map;
});

export const activeTopic = computed<TopicRecord | null>(() => {
  const targetId = replyTarget()?.topicId ?? selectedTopicFilterId() ?? focusTopicId();
  return targetId ? topicById()[targetId] ?? null : null;
});

export const visibleTurns = computed<EnrichedTurn[]>(() => {
  const filterId = selectedTopicFilterId();
  if (!filterId) return turns();
  return turns().filter((t) => t.topicId === filterId);
});

export const activeWorkspaceRoot = computed(() => {
  const topic = activeTopic();
  if (topic?.workspaceRoot) return topic.workspaceRoot;
  if (topic?.projectId) {
    const topicProject = projects().find((p) => p.id === topic.projectId);
    if (topicProject?.workspaceRoot) return topicProject.workspaceRoot;
  }
  return activeProject()?.workspaceRoot || workspaceRoot() || ".";
});
export const ungroupedSessions = computed(() => sessions().filter((s) => !s.project_id));
export const selectableModels = computed(() => models().filter((m) => m.selectable));

export const hasConfiguredProvider = computed(
  () => providers().some((p) => p.enabled && p.authenticated) || selectableModels().length > 0,
);

export const selectedModelSummary = computed<ModelSummary | null>(() => {
  const route = chatRoute();
  return route
    ? models().find((m) => m.info.provider === route.provider && m.info.id === route.model) ?? null
    : null;
});

export function missingChatRouteError(): string | null {
  if (chatRoute()) return null;
  return hasConfiguredProvider() ? t("errors.noChatModel") : t("errors.noProvider");
}

export const selectedModelSupportsReasoning = computed(() =>
  Boolean(selectedModelSummary()?.info.capabilities.reasoning),
);

export const isStreamingActive = computed(
  () => streamingSessionId() !== null && streamingSessionId() === activeSessionId(),
);

/** The waiting requests the open session answers: its own and its child sessions'. */
export const activeApprovals = computed(() =>
  approvals().filter((waiting) => waiting.root_session_id === activeSessionId()),
);

/** The open session's attempt that waits for the owner to say how it ended. */
export const awaitingReconciliation = computed(() => waitingForReconciliation(sessionHarness()));

/** The open session's previous turn whose reply waits to be saved, while a message waits behind it. */
export const awaitingProjection = computed(() => waitingForProjection(sessionHarness()));

/** The open session's messages that wait to start a turn, in queue order. */
export const sessionQueue = computed(() => queuedInputs(sessionHarness()));

/** What the message this window streams waits for while the open session's queue holds it. */
export const streamingWait = computed(() =>
  isStreamingActive() ? waitOfSent(sessionQueue(), streamingMessageId()) : null,
);

/**
 * The open session's queued messages this window is not streaming: sent before the app was
 * relaunched, or from elsewhere (`miumiu chat`). Each shows as a row the owner can withdraw.
 */
export const queuedElsewhere = computed(() => {
  const sent = isStreamingActive() ? streamingMessageId() : null;
  return sessionQueue().filter((queued) => queued.receipt.messageId !== sent);
});

/** How many requests wait for the owner, in every session. */
export const pendingApprovalCount = computed(() => approvals().length);

/** How many waiting requests each session answers, by session id. */
export const pendingBySession = computed<Record<string, number>>(() => {
  const counts: Record<string, number> = {};
  for (const waiting of approvals()) {
    counts[waiting.root_session_id] = (counts[waiting.root_session_id] ?? 0) + 1;
  }
  return counts;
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
let sessionLoadSeq = 0;
let approvalsLoadSeq = 0;
let harnessDecisionSeq = 0;
let stopEventStream: (() => void) | null = null;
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
    compiledFeatures.set(bootstrap.compiledFeatures);
    providers.set(bootstrap.providers ?? []);
    models.set(bootstrap.models ?? []);
    chatRoute.set(bootstrap.chatRoute ?? settings?.chatRoute ?? null);
    settingsSnapshot.set(settings);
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

function resetStreamingState(): void {
  stopElapsedTicker();
  batch(() => {
    streamingSessionId.set(null);
    activeRequestId.set(null);
    streamingMessageId.set(null);
    streamingPromptText.set("");
    streamingAttachments.set([]);
    streamingText.set("");
    streamingReasoning.set("");
    streamingTools.set([]);
    streamingElapsedSec.set(0);
  });
}

const sortSessions = (list: ChatSessionSummary[]) =>
  [...list].sort((a, b) => (b.updated_at_ts || 0) - (a.updated_at_ts || 0));

const sortProjects = (list: ProjectRecord[]) =>
  [...list].sort((a, b) => (b.updatedAtTs || 0) - (a.updatedAtTs || 0));

const sortTopics = (list: TopicRecord[]) =>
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
  const cache = imageDataUrls();
  for (const turn of turnList) {
    for (const art of turn.artifacts ?? []) {
      if (!art.isImage || !art.exists || art.path in cache || imageLoadingPaths.has(art.path)) {
        continue;
      }
      imageLoadingPaths.add(art.path);
      bridge
        .readImageDataUrl(art.path, wsRoot)
        .then((url) => imageDataUrls.update((prev) => ({ ...prev, [art.path]: url })))
        .catch(() => imageDataUrls.update((prev) => ({ ...prev, [art.path]: null })))
        .finally(() => imageLoadingPaths.delete(art.path));
    }
  }
}

/** Applies an event of the stream that follows `sessionId`. */
function handleRuntimeBridgeEvent(sessionId: string, msg: RuntimeBridgeEvent): void {
  if (msg.type !== "runtime") return;
  const payload = msg.data?.payload;
  if (!payload) return;

  if (payload.event === "desktop_layout_changed") {
    const value = payload.value;
    const revision = value && typeof value === "object" && "revision" in value
      ? value.revision : undefined;
    void persistence.read(typeof revision === "number" ? revision : undefined);
  } else if (payload.event === "projects_changed" && Array.isArray(payload.value)) {
    projects.set(sortProjects(payload.value as ProjectRecord[]));
  } else if (payload.event === "sessions_changed" && Array.isArray(payload.value)) {
    const listed = payload.value as ChatSessionSummary[];
    sessions.set(sortSessions(listed));
    const sid = activeSessionId();
    if (sid && !listed.some((s) => s.session_id === sid)) void followUnlistedSession(sid);
  } else if (payload.event === "topic_updated" && payload.value) {
    const ev = payload.value as TopicUpdatedEvent;
    if (ev.sessionId === activeSessionId() && ev.topic?.topicId) {
      upsertSorted(sessionTopics, ev.topic, (t) => t.topicId, sortTopics);
      if (ev.focusTopicId !== undefined) {
        focusTopicId.set(ev.focusTopicId);
      } else if (ev.source) {
        focusTopicId.set(ev.topic.topicId);
      }
    }
  } else if (payload.event === "approval_requested") {
    approvals.update((prev) => approvalRequested(prev, payload.value));
  } else if (payload.event === "approval_resolved") {
    approvals.update((prev) => approvalResolved(prev, payload.value));
  } else if (payload.event === "approvals_changed") {
    void loadApprovals();
  } else if (payload.event === "harness_changed") {
    const view = harnessView(payload.value);
    if (view && sessionId === activeSessionId()) applySessionHarness(sessionId, view);
  } else if (payload.event === "resync_required") {
    void persistence.read();
    // A stream that fell behind may have missed approval events too.
    void loadApprovals();
    const sid = activeSessionId();
    if (sid) {
      void loadSessionView(sid);
    }
  } else if (payload.event === "conversation" && payload.value) {
    const conv = payload.value as ConversationEvent;
    if (conv.session_id === activeSessionId() && conv.event === "turn_completed" && streamingSessionId() !== conv.session_id) {
      void loadSessionView(conv.session_id);
    }
  }
}

/** Lists what waits for the owner now; only the latest read applies. */
async function loadApprovals(): Promise<void> {
  const seq = ++approvalsLoadSeq;
  try {
    const listed = await bridge.listApprovals();
    if (seq === approvalsLoadSeq) approvals.set(listed.approvals ?? []);
  } catch (err) {
    if (seq === approvalsLoadSeq) showError(err);
  }
}

/**
 * Answers a waiting request by its id. One that no longer waits (answered elsewhere,
 * expired, or its turn moved on) leaves the list, which is read again.
 */
export async function answerApproval(view: ApprovalView, decision: ApprovalDecision): Promise<void> {
  if (answeringApprovals()[view.id]) return;
  answeringApprovals.update((prev) => ({ ...prev, [view.id]: true }));
  try {
    const resolution = await bridge.answerApproval(view.id, decision);
    approvals.update((prev) => approvalResolved(prev, resolution));
  } catch (err) {
    if (httpStatus(err) === 404) {
      approvals.update((prev) => approvalResolved(prev, { id: view.id }));
      showError(t("approvals.noLongerWaits"));
      void loadApprovals();
    } else {
      showError(err);
    }
  } finally {
    answeringApprovals.update((prev) => {
      const { [view.id]: _done, ...rest } = prev;
      return rest;
    });
  }
}

/** Opens a listed session with a request waiting in it, another than the open one first. */
export async function openPendingSession(): Promise<void> {
  const listed = new Set(sessions().map((s) => s.session_id));
  const waiting = approvals().filter((a) => listed.has(a.root_session_id));
  const next = waiting.find((a) => a.root_session_id !== activeSessionId()) ?? waiting[0];
  if (next) await selectSession(next.root_session_id);
}

/** Shows the open session's harness view; what routing chooses is read again when its settings changed. */
function applySessionHarness(sessionId: string, view: SessionHarnessView): void {
  const before = sessionHarness();
  sessionHarness.set(view);
  if (!before || !sameSettings(before.settings, view.settings)) {
    void loadHarnessDecision(sessionId, view.settings);
  }
}

async function loadSessionHarness(sessionId: string): Promise<void> {
  try {
    const view = await bridge.sessionHarness(sessionId);
    if (activeSessionId() === sessionId) applySessionHarness(sessionId, view);
  } catch (err) {
    if (activeSessionId() === sessionId) showError(err);
  }
}

/** Reads what routing chooses for a turn of the session that asks what its settings say. */
async function loadHarnessDecision(sessionId: string, settings: SessionHarness): Promise<void> {
  const seq = ++harnessDecisionSeq;
  try {
    const decision = await bridge.harnessCandidates(settings);
    if (seq === harnessDecisionSeq && activeSessionId() === sessionId) harnessDecision.set(decision);
  } catch (err) {
    if (seq === harnessDecisionSeq) showError(err);
  }
}

/** Reads again what routing chooses for the open session (each harness probes as it is now). */
export function refreshHarnessDecision(): void {
  const sid = activeSessionId();
  const settings = sessionHarness()?.settings;
  if (sid && settings) void loadHarnessDecision(sid, settings);
}

/**
 * Changes the open session's harness settings the update names (`null` clears one: the turns
 * then take each harness's default). What routing chooses is read again: a mode the daemon
 * saves may still be one no harness runs (above `maxRuntimeMode`, say).
 */
export async function changeSessionHarness(update: SessionHarnessUpdate): Promise<void> {
  const sid = activeSessionId();
  if (!sid) return;
  await withErrorToast(async () => {
    const settings = await bridge.updateSessionHarness(sid, update);
    if (activeSessionId() !== sid) return;
    sessionHarness.update((prev) => ({ ...prev, settings }));
    await loadHarnessDecision(sid, settings);
  });
}

/**
 * Records how `key`, an attempt of the open session that waits for reconciliation, ended, with
 * what the owner checked of it; the session's view is read again either way. The daemon refuses
 * an attempt that no longer waits, and `settled` for one that left no answer to keep.
 */
export async function reconcileAttempt(key: AttemptKey, outcome: ReconcileOutcome, evidence: string): Promise<void> {
  const sid = activeSessionId();
  const checked = evidence.trim();
  if (!sid || !checked || reconciling()) return;
  reconciling.set(true);
  try {
    await bridge.reconcileAttempt({ key, outcome, evidence: checked });
  } catch (err) {
    showError(
      httpStatus(err) === 404
        ? t("reconcile.noLongerWaits")
        : t("reconcile.refused", { reason: refusalReason(err) }),
    );
  } finally {
    reconciling.set(false);
  }
  if (activeSessionId() === sid) await withErrorToast(() => loadSessionView(sid));
}

/**
 * The owner's exit from the open session's previous turn whose reply waits to be saved (`key`):
 * `act` sends "Try now" or "Stop waiting", and the session's view is read again either way. The
 * daemon refuses a reply that no longer waits (404: saved or given up meanwhile), and "Stop
 * waiting" for a turn that already shows its reply (409).
 */
async function actOnHeldReply(act: (key: AttemptKey) => Promise<unknown>, key: AttemptKey): Promise<void> {
  const sid = activeSessionId();
  if (!sid || projectionActing()) return;
  projectionActing.set(true);
  try {
    await act(key);
  } catch (err) {
    const status = httpStatus(err);
    showError(
      status === 404
        ? t("projection.noLongerHeld")
        : status === 409
          ? t("projection.alreadyShown")
          : t("projection.refused", { reason: refusalReason(err) }),
    );
  } finally {
    projectionActing.set(false);
  }
  if (activeSessionId() === sid) await withErrorToast(() => loadSessionView(sid));
}

/** "Try now": the held reply of `key` is tried at once (no sooner than five seconds after the last try). */
export const retryProjection = (key: AttemptKey) => actOnHeldReply((held) => bridge.retryProjection(held), key);

/**
 * "Stop waiting": the held reply of `key` is given up without another try when the retry is already
 * giving it up; any other is tried once more, and its turn ends without it if that fails.
 */
export const abandonProjection = (key: AttemptKey) => actOnHeldReply((held) => bridge.abandonProjection(held), key);

/**
 * Withdraws `queued`, a message of the open session that waits to start a turn: what was typed
 * and attached comes back into the composer, after any draft written since. One that no longer
 * waits (it started, or was withdrawn) is said so.
 */
export async function withdrawQueued(queued: QueuedInput): Promise<void> {
  const sid = activeSessionId();
  if (!sid) return;
  try {
    const withdrawn = await bridge.withdrawInput(sid, queued.receipt.messageId);
    if (withdrawn.status !== "withdrawn") {
      showError(t("queued.noLongerQueued"));
    } else {
      restoreToComposer(withdrawn.text ?? "", withdrawn.attachments ?? []);
    }
  } catch (err) {
    showError(httpStatus(err) === 404 ? t("queued.noLongerQueued") : err);
  }
  if (activeSessionId() === sid) await withErrorToast(() => loadSessionView(sid));
}

async function loadSessionTopics(sessionId: string): Promise<void> {
  try {
    const res = await bridge.listTopics(sessionId);
    if (activeSessionId() !== sessionId) return;
    batch(() => {
      sessionTopics.set(sortTopics(res.topics ?? []));
      focusTopicId.set(res.focusTopicId ?? null);
    });
  } catch {
    // Keep current view if topic snapshot fails transiently
  }
}

/** Topics first: a turn's artifacts resolve against the workspace of the active topic. */
async function loadSessionView(sessionId: string): Promise<void> {
  const harness = loadSessionHarness(sessionId);
  await loadSessionTopics(sessionId);
  await loadSessionTurns(sessionId);
  await harness;
}

async function loadSessionTurns(sessionId: string): Promise<void> {
  const seq = ++sessionLoadSeq;
  const wsRoot = activeWorkspaceRoot();
  const res = await bridge.loadSession(sessionId, wsRoot);
  if (seq !== sessionLoadSeq || activeSessionId() !== sessionId) return;
  const expiredAt = res.expiredAtTs;
  if (expiredAt) {
    sessions.update((prev) =>
      prev.map((s) => (s.session_id === sessionId ? { ...s, expired_at_ts: expiredAt } : s)),
    );
  }
  turns.set(res.turns ?? []);
  ensureImageDataUrlsForTurns(res.turns ?? [], wsRoot);
}

/**
 * Opens the daemon's default session. Once the default session ended (purged or
 * expired) the daemon hands out a fresh one, which the session list then includes.
 */
async function openDefaultSession(): Promise<void> {
  const boot = await bridge.bootstrap();
  sessions.set(sortSessions(boot.sessions ?? []));
  await selectSession(boot.defaultSessionId);
}

/** The open session left the session list: reload it, and leave it for the default once it is gone. */
async function followUnlistedSession(sessionId: string): Promise<void> {
  try {
    await loadSessionView(sessionId);
  } catch (err) {
    if (activeSessionId() !== sessionId) return;
    if (httpStatus(err) === 404) {
      await withErrorToast(openDefaultSession);
    } else {
      showError(err);
    }
  }
}

export function cleanupStore(): void {
  persistence.dispose();
  stopElapsedTicker();
  stopEventStream?.();
  stopEventStream = null;
}

export async function initApp(): Promise<void> {
  try {
    phase.set("loading");
    bootError.set(null);
    const launch = await bridge.getLaunchState();
    applyAppearance(launch.appearance);
    applyLanguage(launch.language);
    batch(() => {
      dataRoot.set(launch.dataRoot);
      setupProviders.set(launch.setupProviders ?? []);
    });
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
  const sortedProjects = sortProjects(bootstrap.projects ?? []);
  const sortedSessions = sortSessions(bootstrap.sessions ?? []);
  const initialSessionId =
    sortedSessions.find((s) => s.session_id === bootstrap.defaultSessionId)?.session_id ??
    sortedSessions[0]?.session_id ??
    bootstrap.defaultSessionId;

  applySharedBootstrap(bootstrap, settings ?? null);
  batch(() => {
    dataRoot.set(bootstrap.dataRoot);
    projects.set(sortedProjects);
    sessions.set(sortedSessions);
    activeSessionId.set(initialSessionId);
    settingsOpen.set(false);
  });

  if (initialSessionId) {
    stopEventStream?.();
    stopEventStream = bridge.subscribeEvents(initialSessionId, (msg) =>
      handleRuntimeBridgeEvent(initialSessionId, msg),
    );
  }
  await persistence.read();
  phase.set("ready");
  void loadApprovals();
  if (initialSessionId) await loadSessionView(initialSessionId);
}

async function finishOnboarding(action: () => Promise<void>): Promise<void> {
  try {
    phase.set("loading");
    bootError.set(null);
    toastError.set(null);
    await action();
    await connectAndLoadWorkspace();
  } catch (err) {
    showError(err);
    phase.set("onboarding");
  }
}

export const completeOnboarding = (input: {
  provider: string;
  apiKey: string;
  baseUrl: string;
  model: string;
}) => finishOnboarding(() => bridge.submitSetup(input));

export const skipOnboarding = () => finishOnboarding(() => bridge.skipSetup());

export async function selectSession(sessionId: string): Promise<void> {
  if (!sessionId) return;
  const changed = activeSessionId() !== sessionId;
  batch(() => {
    activeSessionId.set(sessionId);
    showChat();
    editingRunId.set(null);
    editingText.set("");
    if (changed) {
      turns.set([]);
      sessionTopics.set([]);
      focusTopicId.set(null);
      selectedTopicFilterId.set(null);
      replyTarget.set(null);
      sessionHarness.set(null);
      harnessDecision.set(null);
    }
  });
  if (changed) {
    stopEventStream?.();
    stopEventStream = bridge.subscribeEvents(sessionId, (msg) => handleRuntimeBridgeEvent(sessionId, msg));
  }
  await withErrorToast(async () => {
    await loadSessionView(sessionId);
    if (inspectorOpen()) await refreshWorkspaceFiles();
  });
}

export async function createNewChat(projectId?: string | null): Promise<void> {
  await withErrorToast(async () => {
    const res = await bridge.createSession({ projectId: projectId ?? null });
    if (projectId) expandedProjects.update((prev) => ({ ...prev, [projectId]: true }));
    upsertSorted(sessions, res.session, (s) => s.session_id, sortSessions);
    await selectSession(res.session.session_id);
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
    upsertSorted(projects, created, (p) => p.id, sortProjects);
    expandedProjects.update((prev) => ({ ...prev, [created.id]: true }));
    projectModal.set(null);
    return created;
  });
}

export function updateProject(
  projectId: string,
  input: { name?: string; workspaceRoot?: string | null; instructions?: string | null },
): Promise<ProjectRecord | null> {
  return withErrorToast(async () => {
    const updated = await bridge.updateProject(projectId, {
      name: input.name?.trim(),
      workspaceRoot: input.workspaceRoot !== undefined ? input.workspaceRoot?.trim() || null : undefined,
      instructions: input.instructions !== undefined ? input.instructions?.trim() || null : undefined,
    });
    upsertSorted(projects, updated, (p) => p.id, sortProjects);
    projectModal.set(null);
    if (inspectorOpen() && activeProject()?.id === projectId) await refreshWorkspaceFiles();
    return updated;
  });
}

export async function deleteProject(projectId: string): Promise<void> {
  await withErrorToast(async () => {
    await bridge.deleteProject(projectId);
    projects.update((prev) => prev.filter((p) => p.id !== projectId));
    sessions.update((prev) => prev.map((s) => (s.project_id === projectId ? { ...s, project_id: null } : s)));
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
 * (409) once the session or its memories changed since: the preview is fetched
 * again for the owner to look over. After the purge the session leaves the list;
 * when it was open, the default session (a fresh one if it was the default) opens.
 */
export async function confirmPurge(): Promise<void> {
  const pending = purgeConfirmation();
  if (!pending?.preview || pending.busy || pending.preview.blockers.length > 0) return;
  const { sessionId, preview } = pending;
  updatePurgeConfirmation(sessionId, { busy: true });
  try {
    await bridge.purgeSession(sessionId, preview.digest);
  } catch (err) {
    if (httpStatus(err) !== 409) {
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
  sessions.update((prev) => prev.filter((s) => s.session_id !== sessionId));
  if (activeSessionId() === sessionId) await withErrorToast(openDefaultSession);
}

/** Opens the memories view with the memories as they are now, or closes it. */
export function toggleMemoriesPanel(): void {
  if (memoriesOpen() && !chatOpen()) return showChat();
  changeLayout(togglePanel(layout(), "memories", compiledFeatures()));
}

/** Fetches every memory not forgotten, page by page. */
export async function loadMemories(): Promise<void> {
  memoryListLoading.set(true);
  try {
    const all: MemoryView[] = [];
    const seen = new Set<string>();
    let cursor: string | null = null;
    let distillation: DistillationState | null = null;
    do {
      const page = await bridge.listMemories(cursor);
      distillation ??= page.distillation ?? null;
      all.push(...page.memories);
      cursor = page.next ?? null;
      if (cursor !== null && seen.has(cursor)) throw new Error(t("errors.memoryPageRepeated"));
      if (cursor !== null) seen.add(cursor);
    } while (cursor !== null);
    batch(() => {
      memoryList.set(all);
      memoryDistillation.set(distillation);
      memoryListError.set(null);
    });
  } catch (err) {
    memoryListError.set(
      httpStatus(err) === 503
        ? { kind: "disabled" }
        : { kind: "failed", message: err instanceof Error ? err.message : String(err) },
    );
  } finally {
    memoryListLoading.set(false);
  }
}

/** Runs a change to one memory; a 409 means it changed meanwhile, so the list is fetched again. */
async function changeMemory(change: () => Promise<unknown>): Promise<boolean> {
  try {
    await change();
  } catch (err) {
    if (httpStatus(err) === 409) {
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

export const addMemory = (memoryClass: MemoryClass, text: string) =>
  changeMemory(() => bridge.addMemory(memoryClass, text.trim()));

export const editMemory = (memory: MemoryView, text: string) =>
  changeMemory(() => bridge.editMemory(memory.id, text.trim(), memory.revision));

export const forgetMemory = (memory: MemoryView) =>
  changeMemory(() => bridge.forgetMemory(memory.id, memory.revision));

/** Forgets every distilled memory and returns how many; the owner's own stay. */
export function clearDistilledMemories(): Promise<number | null> {
  return withErrorToast(async () => {
    const { forgotten } = await bridge.clearDistilledMemories();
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

function handleChatStreamEvent(ev: ChatStreamEvent): void {
  if (ev.sessionId !== streamingSessionId()) return;
  const obj = asRecord(ev.data);
  switch (ev.type) {
    case "request_started":
      activeRequestId.set(ev.requestId);
      streamAdmitted = true;
      break;
    case "replay":
      streamAdmitted = true;
      break;
    case "text_delta":
      if (typeof ev.data === "string") streamingText.update((t) => t + ev.data);
      break;
    case "reasoning":
      if (typeof ev.data === "string") streamingReasoning.update((r) => r + ev.data);
      break;
    case "tool_start":
      streamingTools.update((prev) => toolStarted(prev, ev.data));
      break;
    case "tool_end":
      streamingTools.update((prev) => toolEnded(prev, ev.data));
      break;
    case "progress":
      streamingTools.update((prev) => progressed(prev, ev.data));
      break;
    case "approval_requested":
      approvals.update((prev) => approvalRequested(prev, ev.data));
      break;
    case "approval_resolved":
      approvals.update((prev) => approvalResolved(prev, ev.data));
      break;
    case "error": {
      const message =
        typeof ev.data === "string" ? ev.data : extractString(obj, "error", "message") ?? t("errors.streamFailed");
      // Once the owner stopped the message, what the stop did decides at the stream's end.
      if (stopping) stoppedError = message;
      else showError(message);
      break;
    }
  }
}

// Set once the daemon has accepted the current turn (request_started or replay); until
// then a failure leaves the user's draft in place.
let streamAdmitted = false;
// Set when the owner stops the streaming message: whether any press withdrew it before its turn
// started. A withdrawn message comes back into the composer, and its stream's end (the
// daemon's "cancelled before queued input started") is no error.
let stopping: Promise<boolean> | null = null;
// The stream's error while a stop is on its way, shown at the stream's end unless it withdrew.
let stoppedError: string | null = null;

async function runStreamingTurn(
  sid: string,
  text: string,
  attachments: AttachmentRef[],
  messageId: string,
  beforeStart: () => void,
  run: () => Promise<void>,
  restoreDraft: () => void,
): Promise<void> {
  const routeError = missingChatRouteError();
  if (routeError) {
    showError(routeError);
    return;
  }
  streamAdmitted = false;
  stopping = null;
  stoppedError = null;
  batch(() => {
    beforeStart();
    streamingSessionId.set(sid);
    streamingMessageId.set(messageId);
    streamingPromptText.set(text);
    streamingAttachments.set(attachments);
    streamingText.set("");
    streamingReasoning.set("");
    streamingTools.set([]);
  });
  startElapsedTicker();
  let failure: { error: unknown } | null = null;
  try {
    try {
      await run();
    } catch (error) {
      failure = { error };
    }
    const withdrawn = (await stopping) === true;
    if (withdrawn || (failure && !streamAdmitted)) restoreDraft();
    if (!withdrawn && failure) showError(failure.error);
    else if (!withdrawn && stoppedError) showError(stoppedError);
  } finally {
    resetStreamingState();
    if (activeSessionId() === sid) {
      await withErrorToast(async () => {
        await loadSessionView(sid);
        if (inspectorOpen()) await refreshWorkspaceFiles();
      });
    }
  }
}

export function setReplyTarget(target: ComposerReplyTarget | null): void {
  replyTarget.set(target);
}

export function clearReplyTarget(): void {
  replyTarget.set(null);
}

export function replyToTopic(
  topicId?: string | null,
  replyToItemId?: string | null,
  fallbackLabel?: string,
): void {
  const topic = topicId ? topicById()[topicId] : undefined;
  const label = topic?.title || fallbackLabel || topicId || null;
  replyTarget.set({
    topicId: topicId ?? undefined,
    replyToItemId: replyToItemId ?? undefined,
    label,
  });
}

export function selectTopicFilter(topicId: string | null): void {
  selectedTopicFilterId.set(selectedTopicFilterId() === topicId ? null : topicId);
  if (inspectorOpen()) void refreshWorkspaceFiles();
}

export function updateTopic(
  topicId: string,
  patch: UpdateTopicRequest,
): Promise<TopicRecord | null> {
  const sid = activeSessionId();
  if (!sid) return Promise.resolve(null);
  return withErrorToast(async () => {
    const updated = await bridge.updateTopic(sid, topicId, patch);
    upsertSorted(sessionTopics, updated, (t) => t.topicId, sortTopics);
    if (inspectorOpen()) await refreshWorkspaceFiles();
    return updated;
  });
}

export async function sendMessage(): Promise<void> {
  const sid = activeSessionId();
  const text = composerText().trim();
  const attachments = pendingAttachments();
  const target = replyTarget();
  if (!sid || activeSessionExpired() || (!text && attachments.length === 0) || streamingSessionId() !== null) return;

  const messageId = crypto.randomUUID();
  await runStreamingTurn(
    sid,
    text,
    attachments,
    messageId,
    () => {
      composerText.set("");
      pendingAttachments.set([]);
      replyTarget.set(null);
    },
    async () => {
      const payload: {
        text: string;
        attachments: AttachmentRef[];
        messageId: string;
        topicId?: string;
        replyToItemId?: string;
      } = { text, attachments, messageId };
      if (target?.topicId) payload.topicId = target.topicId;
      if (target?.replyToItemId) payload.replyToItemId = target.replyToItemId;
      await bridge.sendMessage(sid, payload, handleChatStreamEvent);
    },
    () => restoreToComposer(text, attachments, target),
  );
}

/**
 * Puts a message that did not go out back into the composer, so it is never lost: in place of a
 * blank draft, or after the draft the owner has written since. Its attachments join the draft's,
 * and its reply target applies when the composer has none.
 */
function restoreToComposer(text: string, attachments: AttachmentRef[] = [], target: ComposerReplyTarget | null = null): void {
  const draft = composerText();
  batch(() => {
    composerText.set(draft.trim() === "" ? text : text === "" ? draft : `${draft.trimEnd()}\n\n${text}`);
    attach(attachments);
    if (!replyTarget()) replyTarget.set(target);
  });
}

/** Adds `items` to the composer's attachments, each file once. */
function attach(items: AttachmentRef[]): void {
  pendingAttachments.update((prev) => {
    const seen = new Set(prev.map((p) => p.path));
    return [...prev, ...items.filter((item) => !seen.has(item.path))];
  });
}

/**
 * Stops the streaming message: cancels its turn, or withdraws it while it still waits in the
 * session's queue, which puts its text back in the composer. Every press sends its cancel; once
 * one withdrew the message, a later press (answered "idle", since nothing waits any more) does
 * not undo that.
 */
export async function cancelActiveRun(): Promise<void> {
  const sid = streamingSessionId();
  if (!sid) return;
  const cancel = bridge.cancelTurn(sid, activeRequestId());
  const withdrew = cancel.then(
    (status) => status === "withdrawn",
    () => false,
  );
  const earlier = stopping;
  stopping = earlier ? Promise.all([earlier, withdrew]).then(([before, now]) => before || now) : withdrew;
  await withErrorToast(() => cancel);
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

  const userItem = turn.items.find((it) => it.content.type === "user_message");
  const attachments =
    userItem?.content.type === "user_message" ? userItem.content.attachments ?? [] : [];

  const messageId = crypto.randomUUID();
  // Whether the truncate went through: from then on the edited turn is gone.
  let truncated = false;
  await runStreamingTurn(
    sid,
    nextText,
    attachments,
    messageId,
    () => {
      cancelEditTurn();
      turns.update((prev) => {
        const idx = prev.findIndex((t) => t.runId === turn.runId);
        return idx >= 0 ? prev.slice(0, idx) : prev;
      });
    },
    async () => {
      await bridge.truncateSession(sid, turn.runId);
      truncated = true;
      await bridge.sendMessage(sid, { text: nextText, attachments, messageId }, handleChatStreamEvent);
    },
    () => {
      // The edit did not go out. While its turn is still there (the truncate failed; reloading
      // brings the turn back), the editor reopens with the text; once the truncate removed it,
      // the text and the turn's attachments go to the composer, which sends them as a new turn.
      if (truncated) {
        restoreToComposer(nextText, attachments);
      } else {
        editingRunId.set(turn.runId);
        editingText.set(nextText);
      }
    },
  );
}

export async function forkFromTurn(turn: EnrichedTurn): Promise<void> {
  const sid = activeSessionId();
  if (!sid || streamingSessionId() !== null) return;
  await withErrorToast(async () => {
    const forked = await bridge.forkSession(sid, { upToRunId: turn.runId });
    upsertSorted(sessions, forked, (s) => s.session_id, sortSessions);
    await selectSession(forked.session_id);
  });
}

export async function setModelAndEffort(
  provider: string,
  modelId: string,
  effort: ReasoningEffort | null | undefined,
): Promise<void> {
  const model = models().find((m) => m.info.provider === provider && m.info.id === modelId);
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
    const payload =
      supportsReasoning && nextEffort
        ? { provider, model: modelId, reasoningEffort: nextEffort }
        : { provider, model: modelId };
    const res = await bridge.setChatRoute(payload);
    if (res.route) chatRoute.set(res.route);
  } catch (err) {
    chatRoute.set(previous);
    showError(err);
  }
}

export async function pickAttachments(): Promise<void> {
  await withErrorToast(async () => {
    const picked = await bridge.pickFiles(true);
    if (picked.length === 0) return;
    attach(picked);
  });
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
  changeLayout(togglePanel(layout(), "inspector", compiledFeatures()));
}

export async function refreshWorkspaceFiles(queryOverride?: string): Promise<void> {
  if (queryOverride !== undefined) workspaceFileQuery.set(queryOverride);
  await withErrorToast(async () => {
    const topic = activeTopic();
    workspaceFiles.set(
      await bridge.listWorkspaceFiles(
        topic?.workspaceRoot ? null : activeProject()?.id ?? null,
        activeSessionId(),
        workspaceFileQuery().trim() || null,
        topic?.topicId ?? null,
      ),
    );
  });
}

export async function updateLanguage(choice: LanguageSetting): Promise<void> {
  const prev = language();
  applyLanguage(choice);
  try {
    const res = await bridge.updateSettings({ language: choice });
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
    const res = await bridge.updateSettings({ appearance: mode });
    settingsSnapshot.set(res.settings);
    applyAppearance(res.settings.appearance);
  } catch (err) {
    applyAppearance(prev);
    showError(err);
  }
}

export function saveSettingsPatch(
  input: UpdateSettingsRequest,
): Promise<{ restartRequired: boolean } | null> {
  return withErrorToast(async () => {
    const res = await bridge.updateSettings(input);
    const hasProviderOrRouteUpdate =
      Object.keys(input.providers ?? {}).length > 0 || input.chatRoute !== undefined;

    if (hasProviderOrRouteUpdate) {
      const { bootstrap, settings } = await bridge.connectBootstrap();
      applySharedBootstrap(bootstrap, settings ?? res.settings);
    } else {
      settingsSnapshot.set(res.settings);
      if (res.settings.appearance) applyAppearance(res.settings.appearance);
      if (res.settings.language) applyLanguage(res.settings.language);
      if (res.settings.workspaceRoot) workspaceRoot.set(res.settings.workspaceRoot);
    }
    return { restartRequired: res.restartRequired };
  });
}
