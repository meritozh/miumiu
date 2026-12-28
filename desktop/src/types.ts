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
  revision: number;
  id: string;
  name: string;
  workspaceRoot?: string | null;
  instructions?: string | null;
  createdAtTs: number;
  updatedAtTs: number;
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
  runtimeModes: import("./watch").RuntimeMode[];
  features?: string[];
  dataRoot: string;
  workspaceRoot: string;
  projects: ProjectRecord[];
  sessions: import("./watch").Session[];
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
  keymap?: import("nsh").KeymapSection[];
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
  keymap?: import("nsh").KeymapSection[] | null;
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

export interface AttachmentRef {
  path: string;
  name: string;
  mimeType?: string | null;
  sizeBytes?: number | null;
  imageBase64?: string;
  isImage: boolean;
}

export interface SessionImage {
  blob: string;
  mime: string;
}

export interface ArtifactRef {
  path: string;
  name: string;
  isImage: boolean;
}

export interface ConversationItemRecord {
  itemId: string;
  status: string;
  content:
    | { type: "user_message"; text: string; attachments: SessionImage[] }
    | { type: "assistant_message"; text: string }
    | { type: "reasoning"; text: string }
    | { type: "tool_call"; tool_name: string; summary: string }
    | { type: "notice"; text: string };
}

export interface EnrichedTurn {
  runId: string;
  before: number | null;
  end: number | null;
  elapsedMs?: number;
  error?: string;
  interruption?: "cancelled" | "interrupted";
  items: ConversationItemRecord[];
  artifacts: ArtifactRef[];
}

export type MemoryClass = "personal" | "feedback" | "project" | "knowledge";
export type MemoryTier = "observed" | "inferred" | "owner_stated" | "owner_confirmed";

export interface MemoryView {
  id: string;
  revision: number;
  class: MemoryClass;
  tier: MemoryTier;
  scope: "Global" | { Project: string };
  text: string;
  revisedAtMs: number;
  sources: { session: string; seq: number }[];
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
export type MemorySourceState = "available" | "expired";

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

export interface SessionPurgePreview {
  sessions: string[];
  memories: Record<string, number>;
  forks: string[];
  blocked: string[];
  digest: string;
}
