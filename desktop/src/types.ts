export type AppearanceMode = "system" | "light" | "dark";

/** The language the desktop shows (`desktop.language`): the system's, or a locale of `locales/`. */
export type LanguageSetting = "system" | "zh" | "en";

export type ReasoningEffort = "low" | "medium" | "high" | "max";

export interface SetupProviderOption {
  id: string;
  label: string;
  usesSubscription: boolean;
  defaultBaseUrl: string;
  defaultModel: string;
}

export interface LaunchState {
  needsSetup: boolean;
  appearance: AppearanceMode;
  language: LanguageSetting;
  dataRoot: string;
  setupProviders: SetupProviderOption[];
}

export interface SubmitSetupRequest {
  provider: string;
  apiKey: string;
  baseUrl: string;
  model: string;
}

export interface ProjectRecord {
  id: string;
  name: string;
  workspaceRoot?: string | null;
  instructions?: string | null;
  createdAtTs: number;
  updatedAtTs: number;
}

export interface ChatSessionSummary {
  session_id: string;
  title: string;
  preview: string;
  source: string;
  status: string;
  turn_count: number;
  created_at_ts: number;
  updated_at_ts: number;
  project_id?: string | null;
  /** When the session's history expired (ms): it is listed, opens empty and takes no message. */
  expired_at_ts?: number | null;
}

export type KeySource = "None" | "Config" | "Subscription" | { Env: string };

export interface ProviderSummary {
  id: string;
  keySource: KeySource;
  enabled: boolean;
  authenticated: boolean;
  modelCount: number;
}

export interface ModelSummary {
  info: {
    id: string;
    provider: string;
    name: string;
    family?: string | null;
    limit: { context: number; output: number; input?: number | null };
    capabilities: {
      tools: boolean;
      reasoning: boolean;
      attachment: boolean;
      modalities: { input: string[]; output: string[] };
    };
  };
  source: unknown;
  selectable: boolean;
}

export interface RouteConfig {
  provider: string;
  model: string;
  fallback?: RouteConfig | null;
  reasoningEffort?: ReasoningEffort | null;
}

export interface DaemonBootstrap {
  dataRoot: string;
  workspaceRoot: string;
  defaultSessionId: string;
  projects: ProjectRecord[];
  sessions: ChatSessionSummary[];
  providers: ProviderSummary[];
  models: ModelSummary[];
  chatRoute: RouteConfig | null;
}

export interface ProviderSettingsView {
  id: string;
  label?: string;
  usesSubscription?: boolean;
  defaultBaseUrl?: string;
  defaultModel?: string;
  baseUrl?: string | null;
  hasApiKey: boolean;
  apiKeyMasked?: string | null;
  enabled: boolean;
  authenticated: boolean;
  keySource: KeySource;
}

export interface SettingsSnapshot {
  appearance: AppearanceMode;
  language: LanguageSetting;
  workspaceRoot: string;
  chatRoute?: RouteConfig | null;
  providers: ProviderSettingsView[];
  dataRoot: string;
}

export interface ProviderSettingsPatch {
  apiKey?: string;
  baseUrl?: string | null;
}

export interface UpdateSettingsRequest {
  appearance?: AppearanceMode;
  language?: LanguageSetting;
  workspaceRoot?: string | null;
  chatRoute?: {
    provider: string;
    model: string;
    reasoningEffort?: ReasoningEffort | null;
  };
  providers?: Record<string, ProviderSettingsPatch>;
}

export interface UpdateSettingsResponse {
  saved: boolean;
  restartRequired: boolean;
  settings: SettingsSnapshot;
}

export interface ConnectBootstrapResponse {
  bootstrap: DaemonBootstrap;
  settings: SettingsSnapshot;
}

export interface AttachmentRef {
  path: string;
  name: string;
  mimeType?: string | null;
  sizeBytes?: number | null;
  isImage: boolean;
}

export interface ArtifactRef {
  path: string;
  name: string;
  kind: string;
  mimeType?: string | null;
  isImage: boolean;
  exists: boolean;
}

export type ConversationStatus = "running" | "completed" | "failed" | "cancelled" | "interrupted";

export type ConversationItemContent =
  | { type: "user_message"; text: string; attachments?: AttachmentRef[] }
  | { type: "assistant_message"; text: string }
  | { type: "reasoning"; text: string }
  | { type: "tool_call"; tool_call_id: string; tool_name: string; category: string; summary: string }
  | { type: "notice"; level: "info" | "warning" | "error"; text: string };

export interface ConversationItemRecord {
  itemId: string;
  sequence: number;
  revision: number;
  status: ConversationStatus;
  startedAtTs: number;
  completedAtTs?: number | null;
  content: ConversationItemContent;
}

export interface EnrichedTurn {
  schemaVersion: number;
  sessionId: string;
  runId: string;
  runKind: string;
  topicId?: string | null;
  replyToItemId?: string | null;
  status: ConversationStatus;
  disposition: "visible" | "undone";
  startedAtTs: number;
  completedAtTs?: number | null;
  elapsedMs?: number | null;
  error?: string | null;
  items: ConversationItemRecord[];
  artifacts: ArtifactRef[];
}

export type TopicStatus = "active" | "waiting_user" | "suspended" | "resolved";

export interface TopicAttention {
  workId?: string | null;
  attentionVersion?: unknown;
  deliveryVersion?: number | null;
  prompt: string;
}

export interface TopicRecord {
  topicId: string;
  sessionId: string;
  revision: number;
  title: string;
  status: TopicStatus;
  projectId?: string | null;
  workspaceRoot?: string | null;
  linkedWorks?: string[];
  pendingAttention?: TopicAttention | null;
  checkpointPin?: unknown;
  compactedThroughSeq?: number;
  lastTurnSeq?: number;
  createdAtTs: number;
  updatedAtTs: number;
}

export interface SessionTopicsResponse {
  sessionId: string;
  focusTopicId?: string | null;
  topics: TopicRecord[];
}

export interface UpdateTopicRequest {
  title?: string;
  projectId?: string | null;
  workspaceRoot?: string | null;
  status?: TopicStatus;
}

export interface TopicUpdatedEvent {
  sessionId: string;
  topic: TopicRecord;
  source?: string | null;
  focusTopicId?: string | null;
}

export interface ComposerReplyTarget {
  topicId?: string;
  replyToItemId?: string;
  /** What the reply pill names; `null` when the target has no title or text to show. */
  label: string | null;
}

// Memories and purge, as `miumiu-contracts` (`memory.rs`, `session.rs`) serializes them.

export type MemoryClass = "personal" | "knowledge";

/** Who wrote a memory's latest revision: distilled from chats, or written by the owner. */
export type MemoryOrigin = "distilled" | "owner";

export interface MemoryView {
  id: string;
  revision: number;
  class: MemoryClass;
  origin: MemoryOrigin;
  state: "active" | "forgotten";
  text: string;
  revisedAtMs: number;
  sourceCount: number;
}

/** Whether the daemon distills new memories from conversations right now. */
export type DistillationState = "active" | "disabled" | "unrouted";

export interface MemoryPage {
  memories: MemoryView[];
  /** The cursor of the next page, when there is one. */
  next?: string | null;
  distillation?: DistillationState | null;
}

/** What became of a history record a memory came from. */
export type MemorySourceState = "available" | "expired" | "purged";

export interface MemorySourceView {
  sessionId: string;
  sequence: number;
  state: MemorySourceState;
  /** The start of the original's text while it is available and small enough. */
  excerpt?: string | null;
}

export interface MemoryDetail {
  memory: MemoryView;
  sources: MemorySourceView[];
}

export interface SessionFork {
  sessionId: string;
  title?: string | null;
}

/** What must end before a session can be purged. */
export type PurgeBlocker =
  | { kind: "open_turn"; run_id: string }
  | { kind: "work"; work_id: string }
  | { kind: "graph_run"; run_id: string };

export interface SessionPurgePreview {
  sessionId: string;
  /** The memories taken from the session, which purging erases. */
  memories: MemoryView[];
  /** Sessions forked from it; they keep their own copies. */
  forks: SessionFork[];
  blockers: PurgeBlocker[];
  /** Confirms this preview; it changes when the session or those memories change. */
  digest: string;
}

export interface SessionPurgeReceipt {
  sessionId: string;
  memoriesErased: number;
}

export interface LoadSessionResponse {
  sessionId: string;
  turns: EnrichedTurn[];
  /** Set when the session expired: it has no turns left. */
  expiredAtTs?: number | null;
}

// Approvals, as `miumiu-contracts` (`approval.rs`, `permission.rs`, `harness.rs`) serializes
// them: their keys are snake_case.

/** The owner's answer to a request that waits. */
export type ApprovalDecision = "accept" | "acceptForSession" | "decline" | "cancel";

/** What an attempt's request is about. */
export type RequestKind = "command" | "file-change" | "permission";

/** One attempt of a run, at the fence it was dispatched at. */
export interface AttemptKey {
  run_id: string;
  attempt_id: string;
  fence: number;
}

/** Where a request waits: an effect of a running attempt, or a graph run at an approval node. */
export type ApprovalSource =
  | {
      source: "attempt";
      key: AttemptKey;
      approval_id: string;
      kind: RequestKind;
      /** The Work whose round the attempt runs. */
      work_id?: string | null;
      expires_at_ms: number;
    }
  | { source: "graph"; run_id: string; node_id: string };

/** One request waiting for the owner, answered by its `id`. */
export type ApprovalView = {
  id: string;
  /** The session it is answered in: its streams carry its events. */
  root_session_id: string;
  session_id: string;
  description: string;
} & ApprovalSource;

/** A request that no longer waits; `decision` is absent when it ended unanswered. */
export interface ApprovalResolution {
  id: string;
  root_session_id: string;
  session_id: string;
  decision?: ApprovalDecision | null;
}

export interface ApprovalList {
  approvals: ApprovalView[];
}

/** How far a turn may act before it asks the owner, from asking before every change to never. */
export type RuntimeMode = "approval-required" | "auto-accept-edits" | "auto" | "full-access";

/** Whether a turn may change anything: `plan` only reads. */
export type InteractionMode = "plan" | "default";

/** A session's own harness settings (`SessionHarness`); `null` leaves it to each harness's default. */
export interface SessionHarness {
  preference: string | null;
  runtime_mode: RuntimeMode | null;
  interaction_mode: InteractionMode | null;
}

/** A change to a session's settings: a setting it names takes the value (`null` clears it). */
export type SessionHarnessUpdate = Partial<SessionHarness>;

/** The modes an attempt runs at, and whether its harness could not run the one asked. */
export interface EffectiveMode {
  runtime: RuntimeMode;
  interaction: InteractionMode;
  requested?: RuntimeMode | null;
  fallback: boolean;
}

/** A harness routing can choose: whether it can run now, why not, and the mode it would run at. */
export interface HarnessCandidate {
  profile_id: string;
  driver: string;
  available: boolean;
  reason?: string | null;
  detail?: string | null;
  mode: EffectiveMode;
}

/** What routing chooses for a selection (`RoutingDecision`). */
export interface RoutingDecision {
  selected?: string | null;
  reason: string;
  candidates: HarnessCandidate[];
}

/** What the owner attests became of an attempt that waits for reconciliation. */
export type ReconcileOutcome = "settled" | "failed" | "cancelled";

/** The owner's account of such an attempt (`ReconcileRequest`): the daemon records it as theirs. */
export interface ReconcileRequest {
  key: AttemptKey;
  outcome: ReconcileOutcome;
  evidence: string;
}

/** A session's harness view (`GET /v1/sessions/{id}/harness`, `harness_changed`). */
export interface SessionHarnessView {
  settings: SessionHarness;
  /**
   * The session's attempt that waits for the owner to say how it ended: it holds the session,
   * so later turns are refused until then, and it stays named after them.
   */
  awaiting_reconciliation?: AwaitingReconciliation | null;
}

/** An attempt that waits in a session for the owner to say how it ended (`AwaitingReconciliation`). */
export interface AwaitingReconciliation {
  key: AttemptKey;
  /**
   * A child call's: a sub-agent one of the session's turns delegated to, not one of the
   * session's own turns; the turn that delegated it may wait next.
   */
  child: boolean;
}

export interface ChatStreamEvent {
  type:
    | "request_started"
    | "replay"
    | "text_delta"
    | "reasoning"
    | "progress"
    | "tool_start"
    | "tool_end"
    | "approval_requested"
    | "approval_resolved"
    | "done"
    | "error";
  sessionId: string;
  requestId: string;
  data?: unknown;
}

export interface ConversationEvent {
  event: string;
  session_id: string;
}

export type DaemonEventPayload =
  | { event: "conversation"; value: ConversationEvent }
  | { event: "topic_updated"; value: TopicUpdatedEvent }
  | { event: "projects_changed"; value: ProjectRecord[] }
  | { event: "sessions_changed"; value: ChatSessionSummary[] }
  | { event: "approval_requested"; value: ApprovalView }
  | { event: "approval_resolved"; value: ApprovalResolution }
  | { event: "approvals_changed" }
  | { event: "harness_changed"; value: SessionHarnessView }
  | { event: "resync_required" }
  | { event: string; value?: unknown };

export type RuntimeBridgeEvent =
  | { type: "runtime"; data: { sequence: number; payload: DaemonEventPayload } }
  | { type: "stream_error"; message: string };

export interface StreamingToolEntry {
  id: string;
  /** The tool's name; `null` when the daemon gave none. */
  name: string | null;
  summary: string;
  /** The model step a progress row reports; absent on a tool call's row. */
  step?: number;
  done: boolean;
  failed: boolean;
}
