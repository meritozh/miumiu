import { MiuMiuNative } from "miumiu/native";
import type {
  AttachmentRef,
  ChatSessionSummary,
  ChatStreamEvent,
  ConnectBootstrapResponse,
  CreateSessionResponse,
  LaunchState,
  LoadSessionResponse,
  ProjectRecord,
  ReasoningEffort,
  RouteConfig,
  RuntimeBridgeEvent,
  SettingsSnapshot,
  SubmitSetupRequest,
  SubmitSetupResponse,
  UpdateSettingsRequest,
  UpdateSettingsResponse,
  WorkspaceFilesResponse,
} from "./types";

function parseJson<T>(raw: string): T {
  return JSON.parse(raw) as T;
}

export const bridge = {
  async getLaunchState(): Promise<LaunchState> {
    return parseJson<LaunchState>(await MiuMiuNative.getLaunchState());
  },

  async submitSetup(payload: SubmitSetupRequest): Promise<SubmitSetupResponse> {
    return parseJson<SubmitSetupResponse>(
      await MiuMiuNative.submitSetup(JSON.stringify(payload)),
    );
  },

  async skipSetup(): Promise<SubmitSetupResponse> {
    return parseJson<SubmitSetupResponse>(await MiuMiuNative.skipSetup());
  },

  async connectBootstrap(): Promise<ConnectBootstrapResponse> {
    return parseJson<ConnectBootstrapResponse>(
      await MiuMiuNative.connectBootstrap(),
    );
  },

  async listProjects(): Promise<ProjectRecord[]> {
    return parseJson<ProjectRecord[]>(await MiuMiuNative.listProjects());
  },

  async createProject(payload: {
    name: string;
    workspaceRoot?: string | null;
    instructions?: string | null;
  }): Promise<ProjectRecord> {
    return parseJson<ProjectRecord>(
      await MiuMiuNative.createProject(JSON.stringify(payload)),
    );
  },

  async updateProject(
    projectId: string,
    payload: {
      name?: string;
      workspaceRoot?: string | null;
      instructions?: string | null;
    },
  ): Promise<ProjectRecord> {
    return parseJson<ProjectRecord>(
      await MiuMiuNative.updateProject(projectId, JSON.stringify(payload)),
    );
  },

  async deleteProject(projectId: string): Promise<void> {
    await MiuMiuNative.deleteProject(projectId);
  },

  async loadSession(
    sessionId: string,
    workspaceRoot: string,
  ): Promise<LoadSessionResponse> {
    return parseJson<LoadSessionResponse>(
      await MiuMiuNative.loadSession(sessionId, workspaceRoot),
    );
  },

  async createSession(payload: {
    projectId?: string | null;
    title?: string | null;
  }): Promise<CreateSessionResponse> {
    return parseJson<CreateSessionResponse>(
      await MiuMiuNative.createSession(JSON.stringify(payload)),
    );
  },

  async updateSession(
    sessionId: string,
    payload: {
      title?: string | null;
      projectId?: string | null;
    },
  ): Promise<ChatSessionSummary> {
    return parseJson<ChatSessionSummary>(
      await MiuMiuNative.updateSession(sessionId, JSON.stringify(payload)),
    );
  },

  async deleteSession(sessionId: string): Promise<void> {
    await MiuMiuNative.deleteSession(sessionId);
  },

  async clearSession(sessionId: string): Promise<void> {
    await MiuMiuNative.clearSession(sessionId);
  },

  async forkSession(
    sessionId: string,
    payload: { upToRunId?: string | null; title?: string | null },
  ): Promise<ChatSessionSummary> {
    return parseJson<ChatSessionSummary>(
      await MiuMiuNative.forkSession(sessionId, JSON.stringify(payload)),
    );
  },

  async sendMessage(
    sessionId: string,
    payload: {
      text: string;
      attachments?: AttachmentRef[];
      inputKind?: string;
    },
    onEvent: (event: ChatStreamEvent) => void,
  ): Promise<{ requestId: string; replay: boolean }> {
    const raw = await MiuMiuNative.sendMessage(
      sessionId,
      JSON.stringify(payload),
      (evJson: string) => {
        try {
          onEvent(parseJson<ChatStreamEvent>(evJson));
        } catch {
          // ignore malformed chunk frame
        }
      },
    );
    return parseJson<{ requestId: string; replay: boolean }>(raw);
  },

  async cancelTurn(
    sessionId: string,
    requestId?: string | null,
  ): Promise<void> {
    await MiuMiuNative.cancelTurn(sessionId, requestId ?? null);
  },

  async editAndResubmit(
    sessionId: string,
    runId: string,
    payload: {
      text: string;
      attachments?: AttachmentRef[];
    },
    onEvent: (event: ChatStreamEvent) => void,
  ): Promise<{ requestId: string; replay: boolean }> {
    const raw = await MiuMiuNative.editAndResubmit(
      sessionId,
      runId,
      JSON.stringify(payload),
      (evJson: string) => {
        try {
          onEvent(parseJson<ChatStreamEvent>(evJson));
        } catch {
          // ignore malformed chunk frame
        }
      },
    );
    return parseJson<{ requestId: string; replay: boolean }>(raw);
  },

  async setChatRoute(payload: {
    provider: string;
    model: string;
    reasoningEffort?: ReasoningEffort | null;
  }): Promise<{ ok: boolean; route?: RouteConfig | null }> {
    return parseJson<{ ok: boolean; route?: RouteConfig | null }>(
      await MiuMiuNative.setChatRoute(JSON.stringify(payload)),
    );
  },

  async listWorkspaceFiles(
    projectId?: string | null,
    sessionId?: string | null,
    query?: string | null,
  ): Promise<string[]> {
    const res = parseJson<WorkspaceFilesResponse>(
      await MiuMiuNative.listWorkspaceFiles(
        projectId ?? null,
        sessionId ?? null,
        query ?? null,
      ),
    );
    return res.files ?? [];
  },

  async getSettings(): Promise<SettingsSnapshot> {
    return parseJson<SettingsSnapshot>(await MiuMiuNative.getSettings());
  },

  async updateSettings(
    payload: UpdateSettingsRequest,
  ): Promise<UpdateSettingsResponse> {
    return parseJson<UpdateSettingsResponse>(
      await MiuMiuNative.updateSettings(JSON.stringify(payload)),
    );
  },

  subscribeEvents(
    sessionId: string,
    onEvent: (event: RuntimeBridgeEvent) => void,
  ): () => void {
    const stop = MiuMiuNative.subscribeEvents(sessionId, (evJson: string) => {
      try {
        onEvent(parseJson<RuntimeBridgeEvent>(evJson));
      } catch {
        // ignore malformed runtime event
      }
    });
    return typeof stop === "function" ? stop : () => {};
  },

  async pickFiles(multiple = true): Promise<AttachmentRef[]> {
    return parseJson<AttachmentRef[]>(await MiuMiuNative.pickFiles(multiple));
  },

  async pickFolder(): Promise<string | null> {
    return MiuMiuNative.pickFolder();
  },

  async openPath(
    path: string,
    reveal = false,
    workspaceRoot: string,
  ): Promise<void> {
    await MiuMiuNative.openPath(path, reveal, workspaceRoot);
  },

  async copyText(text: string): Promise<void> {
    await MiuMiuNative.copyText(text);
  },

  async readImageDataUrl(
    path: string,
    workspaceRoot: string,
  ): Promise<string | null> {
    return MiuMiuNative.readImageDataUrl(path, workspaceRoot);
  },
};
