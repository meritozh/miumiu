import { MiuMiuNative } from "miumiu/native";
import type {
  ApprovalDecision,
  ApprovalList,
  ApprovalResolution,
  AttachmentRef,
  ReconcileRequest,
  ChatSessionSummary,
  ChatStreamEvent,
  ConnectBootstrapResponse,
  DaemonBootstrap,
  LaunchState,
  LoadSessionResponse,
  MemoryClass,
  MemoryDetail,
  MemoryPage,
  MemoryView,
  ProjectRecord,
  ReasoningEffort,
  RouteConfig,
  RoutingDecision,
  RuntimeBridgeEvent,
  SessionHarness,
  SessionHarnessUpdate,
  SessionHarnessView,
  SessionPurgePreview,
  SessionPurgeReceipt,
  SessionTopicsResponse,
  SubmitSetupRequest,
  TopicRecord,
  UpdateSettingsRequest,
  UpdateSettingsResponse,
  UpdateTopicRequest,
} from "./types";

function parseJson<T>(raw: string): T {
  return JSON.parse(raw) as T;
}

async function api<T>(method: string, path: string, body?: unknown): Promise<T> {
  const payload = body === undefined ? null : JSON.stringify(body);
  return parseJson<T>(await MiuMiuNative.daemonRequest(method, path, payload));
}

function streamListener<T>(onEvent: (event: T) => void): (evJson: string) => void {
  return (evJson: string) => {
    try {
      onEvent(parseJson<T>(evJson));
    } catch {
      // ignore malformed frame
    }
  };
}

export const bridge = {
  async getLaunchState(): Promise<LaunchState> {
    return parseJson<LaunchState>(await MiuMiuNative.getLaunchState());
  },

  async submitSetup(payload: SubmitSetupRequest): Promise<void> {
    await MiuMiuNative.submitSetup(JSON.stringify(payload));
  },

  async skipSetup(): Promise<void> {
    await MiuMiuNative.skipSetup();
  },

  async connectBootstrap(): Promise<ConnectBootstrapResponse> {
    return parseJson<ConnectBootstrapResponse>(await MiuMiuNative.connectBootstrap());
  },

  /** The daemon's current view, its default session among it (a fresh one once the last ended). */
  bootstrap(): Promise<DaemonBootstrap> {
    return api("GET", "/v1/bootstrap");
  },

  createProject(payload: {
    name: string;
    workspaceRoot?: string | null;
    instructions?: string | null;
  }): Promise<ProjectRecord> {
    return api("POST", "/v1/projects", payload);
  },

  updateProject(
    projectId: string,
    payload: { name?: string; workspaceRoot?: string | null; instructions?: string | null },
  ): Promise<ProjectRecord> {
    return api("PATCH", `/v1/projects/${encodeURIComponent(projectId)}`, payload);
  },

  deleteProject(projectId: string): Promise<void> {
    return api("DELETE", `/v1/projects/${encodeURIComponent(projectId)}`);
  },

  async loadSession(sessionId: string, workspaceRoot: string): Promise<LoadSessionResponse> {
    return parseJson<LoadSessionResponse>(
      await MiuMiuNative.loadSession(sessionId, workspaceRoot),
    );
  },

  createSession(payload: { projectId?: string | null; title?: string | null }): Promise<{
    session: ChatSessionSummary;
  }> {
    return api("POST", "/chat/new", payload);
  },

  truncateSession(sessionId: string, runId: string): Promise<void> {
    return api("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/history`, {
      operation: "truncate_from",
      runId,
    });
  },

  forkSession(
    sessionId: string,
    payload: { upToRunId?: string | null; title?: string | null },
  ): Promise<ChatSessionSummary> {
    return api("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/fork`, payload);
  },

  /** One page of the memories not forgotten, personal first, latest revision first. */
  listMemories(cursor?: string | null): Promise<MemoryPage> {
    const after = cursor ? `&cursor=${encodeURIComponent(cursor)}` : "";
    return api("GET", `/v1/memories?limit=100${after}`);
  },

  /** A memory with the session and excerpt of each record it came from. */
  memory(id: string): Promise<MemoryDetail> {
    return api("GET", `/v1/memories/${encodeURIComponent(id)}`);
  },

  addMemory(memoryClass: MemoryClass, text: string): Promise<MemoryView> {
    return api("POST", "/v1/memories", { class: memoryClass, text });
  },

  /** Rewrites a memory as the owner's; refused with HTTP 409 unless `revision` is still its latest. */
  editMemory(id: string, text: string, revision: number): Promise<MemoryView> {
    return api("PATCH", `/v1/memories/${encodeURIComponent(id)}`, { text, expectedRevision: revision });
  },

  /** Forgets a memory; refused with HTTP 409 unless `revision` is still its latest. */
  forgetMemory(id: string, revision: number): Promise<MemoryView> {
    return api("DELETE", `/v1/memories/${encodeURIComponent(id)}?expectedRevision=${revision}`);
  },

  /** Forgets every distilled memory; the owner's own stay. */
  clearDistilledMemories(): Promise<{ forgotten: number }> {
    return api("POST", "/v1/memories/clear");
  },

  /** What purging the session would do, with the digest that confirms it. */
  purgePreview(sessionId: string): Promise<SessionPurgePreview> {
    return api("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/purge`);
  },

  /** Purges the session; refused with HTTP 409 once the preview no longer holds. */
  purgeSession(sessionId: string, digest: string): Promise<SessionPurgeReceipt> {
    return api("POST", `/v1/sessions/${encodeURIComponent(sessionId)}/purge`, { digest });
  },

  listTopics(sessionId: string): Promise<SessionTopicsResponse> {
    return api("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/topics`);
  },

  updateTopic(
    sessionId: string,
    topicId: string,
    payload: UpdateTopicRequest,
  ): Promise<TopicRecord> {
    return api(
      "PATCH",
      `/v1/sessions/${encodeURIComponent(sessionId)}/topics/${encodeURIComponent(topicId)}`,
      payload,
    );
  },

  async sendMessage(
    sessionId: string,
    payload: {
      text: string;
      attachments?: AttachmentRef[];
      inputKind?: string;
      topicId?: string;
      replyToItemId?: string;
    },
    onEvent: (event: ChatStreamEvent) => void,
  ): Promise<{ requestId: string; replay: boolean }> {
    const raw = await MiuMiuNative.sendMessage(
      sessionId,
      JSON.stringify(payload),
      streamListener(onEvent),
    );
    return parseJson(raw);
  },

  async cancelTurn(sessionId: string, requestId?: string | null): Promise<void> {
    await MiuMiuNative.cancelTurn(sessionId, requestId ?? null);
  },

  setChatRoute(payload: {
    provider: string;
    model: string;
    reasoningEffort?: ReasoningEffort | null;
  }): Promise<{ ok: boolean; route?: RouteConfig | null }> {
    return api("POST", "/v1/models/chat-route", payload);
  },

  async listWorkspaceFiles(
    projectId?: string | null,
    sessionId?: string | null,
    query?: string | null,
    topicId?: string | null,
  ): Promise<string[]> {
    const params = [
      ["projectId", projectId],
      ["sessionId", sessionId],
      ["topicId", topicId],
      ["query", query],
    ]
      .filter((entry): entry is [string, string] => Boolean(entry[1]))
      .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`);
    const qs = params.length > 0 ? `?${params.join("&")}` : "";
    const res = await api<{ files?: string[] }>("GET", `/v1/workspace/files${qs}`);
    return res.files ?? [];
  },

  updateSettings(payload: UpdateSettingsRequest): Promise<UpdateSettingsResponse> {
    return api("POST", "/v1/settings", payload);
  },

  /** Everything that waits for the owner, in every session. */
  async listApprovals(): Promise<ApprovalList> {
    return parseJson<ApprovalList>(await MiuMiuNative.listApprovals());
  },

  /** Answers a waiting request by its id; refused with HTTP 404 once it no longer waits. */
  async answerApproval(id: string, decision: ApprovalDecision): Promise<ApprovalResolution> {
    return parseJson<ApprovalResolution>(
      await MiuMiuNative.answerApproval(id, JSON.stringify({ decision })),
    );
  },

  /** The session's harness view: its own settings and its latest attempt. */
  sessionHarness(sessionId: string): Promise<SessionHarnessView> {
    return api("GET", `/v1/sessions/${encodeURIComponent(sessionId)}/harness`);
  },

  /** Changes the settings the update names (`null` clears one); resolves to them as saved. */
  async updateSessionHarness(sessionId: string, update: SessionHarnessUpdate): Promise<SessionHarness> {
    return parseJson<SessionHarness>(
      await MiuMiuNative.updateSessionHarness(sessionId, JSON.stringify(update)),
    );
  },

  /**
   * What routing chooses for a turn that asks what the session's settings say (sent as a
   * `HarnessSelection`): each harness, the mode it would run at, and why one cannot run.
   */
  async harnessCandidates(settings: SessionHarness): Promise<RoutingDecision> {
    const selection = {
      preference: settings.preference,
      runtime_mode: settings.runtime_mode,
      interaction_mode: settings.interaction_mode,
    };
    return parseJson<RoutingDecision>(await MiuMiuNative.harnessCandidates(JSON.stringify(selection)));
  },

  /** Records how a turn waiting for reconciliation ended; HTTP 404 once it no longer waits, 409 when refused. */
  async reconcileAttempt(request: ReconcileRequest): Promise<void> {
    await MiuMiuNative.reconcileAttempt(JSON.stringify(request));
  },

  subscribeEvents(
    sessionId: string,
    onEvent: (event: RuntimeBridgeEvent) => void,
  ): () => void {
    const stop = MiuMiuNative.subscribeEvents(sessionId, streamListener(onEvent));
    return typeof stop === "function" ? stop : () => {};
  },

  async pickFiles(multiple = true): Promise<AttachmentRef[]> {
    return parseJson<AttachmentRef[]>(await MiuMiuNative.pickFiles(multiple));
  },

  pickFolder(): Promise<string | null> {
    return MiuMiuNative.pickFolder();
  },

  openPath(path: string, reveal = false, workspaceRoot = "."): Promise<void> {
    return MiuMiuNative.openPath(path, reveal, workspaceRoot);
  },

  copyText(text: string): Promise<void> {
    return MiuMiuNative.copyText(text);
  },

  readImageDataUrl(path: string, workspaceRoot: string): Promise<string | null> {
    return MiuMiuNative.readImageDataUrl(path, workspaceRoot);
  },
};
