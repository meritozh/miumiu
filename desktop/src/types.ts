export type AppearanceMode = "system" | "light" | "dark";

/** The language the desktop shows (`desktop.language`): the system's, or a locale of `locales/`. */
export type LanguageSetting = "system" | "zh" | "en";

export type ReasoningEffort = "low" | "medium" | "high" | "xhigh" | "max";

export interface MagpieOverride {
  baseUrl?: string;
  apiKey?: string;
  clearApiKey?: boolean;
}

export interface Gateway {
  baseUrl: string | null;
  source: "configured" | "environment" | "gatewayFile" | "default" | null;
  connection: "detecting" | "online" | "unreachable" | "rejected" | "failed";
  detail: string | null;
  models: ModelInfo[];
}

export interface LaunchState {
  needsSetup: boolean;
  appearance: AppearanceMode;
  language: LanguageSetting;
  dataRoot: string;
}

export interface SubmitSetupRequest {
  magpie: MagpieOverride;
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

export interface ModelInfo {
  id: string;
  name: string;
  owner: string;
  wire: "messages" | "responses";
  limit: { context: number; output: number; input: number | null };
  reasoning: ReasoningEffort[];
}

export interface RouteConfig {
  model: string;
  reasoningEffort?: ReasoningEffort | null;
}

export interface DaemonBootstrap {
  runtimeModes: import("./watch").RuntimeMode[];
  features?: string[];
  dataRoot: string;
  workspaceRoot: string;
  projects: ProjectRecord[];
  sessions: import("./watch").Session[];
  magpie: Gateway;
  chatRoute: RouteConfig | null;
}

export interface SettingsSnapshot {
  keymap?: import("nsh").KeymapSection[];
  appearance: AppearanceMode;
  language: LanguageSetting;
  workspaceRoot: string;
  chatRoute?: RouteConfig | null;
  magpie: { baseUrl: string | null; apiKeyMasked: string | null };
  dataRoot: string;
}

export interface UpdateSettingsRequest {
  keymap?: import("nsh").KeymapSection[] | null;
  appearance?: AppearanceMode;
  language?: LanguageSetting;
  workspaceRoot?: string | null;
  chatRoute?: RouteConfig;
  magpie?: MagpieOverride;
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
  merges?: string[];
  sources: { session: string; seq: number }[];
}

export type DistillationErrorKind = "service" | "rejected" | "reply" | "route" | "storage";

export interface DistillationFailure {
  sinceMs: number;
  kind: DistillationErrorKind;
  sessions: number;
  nextRetryMs: number;
}

export interface DistillationHealth {
  lastSuccessMs: number | null;
  failure: DistillationFailure | null;
}

/** Whether the daemon distills new memories from conversations right now. */
export type DistillationState = "disabled" | "unrouted" | { active: DistillationHealth };

export interface MemoryQuery {
  review: boolean;
  class: MemoryClass | null;
  after: string | null;
  limit: number;
}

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

export interface MergedMemory {
  memory: MemoryView;
  current: boolean;
}

export interface MemoryDetail {
  merged?: MergedMemory[];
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
