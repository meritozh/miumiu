export type AppearanceMode = "system" | "light" | "dark";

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
  dataRoot: string;
  setupProviders: SetupProviderOption[];
}

export interface SubmitSetupRequest {
  provider: string;
  apiKey: string;
  baseUrl: string;
  model: string;
  addCuaMcp?: boolean;
}

export interface SubmitSetupResponse {
  saved: boolean;
  restartRequired: boolean;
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
}

export type KeySource = "None" | "Config" | "Subscription" | { Env: string };

export interface ProviderSummary {
  id: string;
  keySource: KeySource;
  enabled: boolean;
  authenticated: boolean;
  modelCount: number;
}

export interface ModelCapabilities {
  tools: boolean;
  reasoning: boolean;
  attachment: boolean;
  modalities: {
    input: string[];
    output: string[];
  };
}

export interface ModelInfo {
  id: string;
  provider: string;
  name: string;
  family?: string | null;
  limit: {
    context: number;
    output: number;
    input?: number | null;
  };
  capabilities: ModelCapabilities;
}

export interface ModelSummary {
  info: ModelInfo;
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
  apiVersion: number;
  processId: number;
  bundleName: string;
  compiledFeatures: string[];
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
  workspaceRoot: string;
  chatRoute?: RouteConfig | null;
  providers: ProviderSettingsView[];
  dataRoot: string;
}

export interface ProviderSettingsPatch {
  apiKey?: string;
  clearApiKey?: boolean;
  baseUrl?: string | null;
  enabled?: boolean;
}

export interface UpdateSettingsRequest {
  appearance?: AppearanceMode;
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
  | {
      type: "user_message";
      text: string;
      attachments?: AttachmentRef[];
    }
  | {
      type: "assistant_message";
      text: string;
    }
  | {
      type: "reasoning";
      text: string;
    }
  | {
      type: "tool_call";
      tool_call_id: string;
      tool_name: string;
      category: string;
      summary: string;
    }
  | {
      type: "command";
      command: string;
      output: string;
      exit_code: number | null;
    }
  | {
      type: "workflow";
      name: string;
      output: unknown;
    }
  | {
      type: "notice";
      level: "info" | "warning" | "error";
      text: string;
    };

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
  status: ConversationStatus;
  disposition: "visible" | "undone";
  startedAtTs: number;
  completedAtTs?: number | null;
  elapsedMs?: number | null;
  error?: string | null;
  items: ConversationItemRecord[];
  artifacts: ArtifactRef[];
}

export interface LoadSessionResponse {
  sessionId: string;
  turns: EnrichedTurn[];
  tools: unknown[];
}

export interface CreateSessionResponse {
  ok: boolean;
  sessionId: string;
  session: ChatSessionSummary;
}

export interface WorkspaceFilesResponse {
  files: string[];
}

export interface ChatStreamEvent {
  type:
    | "request_started"
    | "text_delta"
    | "reasoning"
    | "turn_start"
    | "progress"
    | "tool_start"
    | "tool_end"
    | "harness_draft"
    | "replay"
    | "done"
    | "error";
  sessionId: string;
  requestId: string;
  data?: unknown;
}

export type ConversationEvent =
  | {
      event: "turn_started";
      session_id: string;
      run_id: string;
      turn: EnrichedTurn;
    }
  | {
      event: "item_started";
      session_id: string;
      run_id: string;
      item: ConversationItemRecord;
    }
  | {
      event: "item_delta";
      session_id: string;
      run_id: string;
      item_id: string;
      revision: number;
      delta: string;
    }
  | {
      event: "item_completed";
      session_id: string;
      run_id: string;
      item: ConversationItemRecord;
    }
  | {
      event: "turn_completed";
      session_id: string;
      run_id: string;
      status: ConversationStatus;
      completed_at_ts: number;
      error?: string | null;
    };

export type DaemonEventPayload =
  | { event: "conversation"; value: ConversationEvent }
  | { event: "projects_changed"; value: ProjectRecord[] }
  | { event: "sessions_changed"; value: ChatSessionSummary[] }
  | { event: "resync_required" }
  | { event: string; value?: unknown };

export type RuntimeBridgeEvent =
  | {
      type: "runtime";
      data: {
        sequence: number;
        payload: DaemonEventPayload;
      };
    }
  | {
      type: "stream_error";
      message: string;
    };

export interface StreamingToolEntry {
  id: string;
  name: string;
  summary: string;
  done: boolean;
}
