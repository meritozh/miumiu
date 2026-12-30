import { Notifications, type NotificationPermission, type NotificationPress, type ShowNotificationOptions } from "nsh";
import { t } from "nsh/i18n";
import { MiuMiuNative as api } from "miumiu/native";
import { LAYOUT_FORMAT, type LayoutDoc } from "./layout/doc";
import { excerpt, type AgentOptionValue, type Entry, type GateCommand, type InboxFrame, type Mode, type Session, type SessionFrame } from "./watch";
import type {
  AttachmentRef, DaemonBootstrap, LaunchState, MemoryClass, MemoryDetail, MemoryPage,
  MemoryQuery, MemoryView, ProjectRecord, RouteConfig, SessionCapabilities, SessionImage, SessionPurgePreview, SessionSearch,
  SettingsSnapshot, Gateway, MagpieOverride, SubmitSetupRequest, UpdateSettingsRequest,
  UpdateSettingsResponse,
} from "./types";

export type CoreStatus = {
  phase: "idle" | "spawning" | "setup" | "ready" | "recovery" | "draining" | "failed";
  generation: number;
  failureKind: "busy" | "exit" | "reap" | null;
  reason: string | null;
  logPath: string | null;
};

type Revision = { revision: number };
type ProjectEdit = { name?: string; workspaceRoot?: string | null; instructions?: string | null };
type ForkRequest = { session: string; at: number | null };
type ModeChange = { kind: "applied" } | { kind: "needsBranch"; mode: Mode };
export type Agent = { kind: "builtin" } | { kind: "external"; profile: string } | ({ kind: "pinned" } & RouteConfig);
export type SessionMemory = "profile" | "off";
export type Options = {
  projectId: string | null;
  memory?: SessionMemory;
  mode?: Partial<Mode>;
  agent?: Agent;
};
type Receipt = { status: "pending" | "accepted" | "withdrawn" | "tombstone" };

async function decode<T>(promise: Promise<string>): Promise<T> {
  return JSON.parse(await promise) as T;
}

export type Listener<T> = (frame: T | { type: "stream_error"; message: string }) => void | Promise<void>;

function listen<T>(callback: Listener<T>) {
  return (raw: string) => callback(JSON.parse(raw));
}

function attachmentPart(item: AttachmentRef) {
  if (!item.isImage) return { kind: "file", name: item.name, path: item.path };
  if (!item.imageBase64) throw new Error(t("errors.attachFiles"));
  return { kind: "image", base64: item.imageBase64 };
}

async function notify<T>(run: () => Promise<T>, fallback: T): Promise<T> {
  try {
    return await run();
  } catch (error) {
    console.warn(error);
    return fallback;
  }
}

export const bridge = {
  keepAwake(reason: string): () => void {
    try {
      return api.keepAwake(reason);
    } catch (error) {
      console.warn(error);
      return () => {};
    }
  },
  notifications: {
    permission: () => notify<NotificationPermission>(() => Notifications.permission(), "unavailable"),
    requestPermission: () => notify<NotificationPermission>(() => Notifications.requestPermission(), "unavailable"),
    show: (options: ShowNotificationOptions) => notify(() => Notifications.show(options), false),
    close: (id: string) => notify(() => Notifications.close(id), undefined),
    setBadge: (count: number) => notify(() => Notifications.setBadge(count), undefined),
    onPress(listener: (press: NotificationPress) => void): () => void {
      try {
        return Notifications.on("press", listener);
      } catch (error) {
        console.warn(error);
        return () => {};
      }
    },
  },
  coreStatus: () => decode<CoreStatus>(api.coreStatus()),
  watchCore: (listener: (status: CoreStatus) => void) => api.watchCore(raw => listener(JSON.parse(raw))),
  shutdownCore: () => api.shutdownCore(),
  restartCore: () => decode<CoreStatus>(api.restartCore()),
  resetState: () => decode<CoreStatus>(api.resetState()),

  readLayout: () => decode<Revision & { format: string; value: unknown }>(api.readLayout()),
  putLayout: (expectedRevision: number, value: LayoutDoc) =>
    decode<Revision>(api.putLayout(JSON.stringify({ format: LAYOUT_FORMAT, expectedRevision, value }))),
  deleteLayout: (expectedRevision: number) => decode<Revision>(api.deleteLayout(JSON.stringify({ expectedRevision }))),

  getLaunchState: () => decode<LaunchState>(api.setupStatus()),
  submitSetup: (input: SubmitSetupRequest) => api.applySetup(JSON.stringify({ ...input, addCuaMcp: false })),
  skipSetup: () => api.skipOnboarding(),
  probeMagpie: (patch: MagpieOverride) => decode<Gateway>(api.probeMagpie(JSON.stringify(patch))),
  refreshModels: () => decode<Gateway>(api.refreshModels()),

  async connectBootstrap() {
    const [bootstrap, settings] = await Promise.all([
      decode<DaemonBootstrap>(api.bootstrap()), decode<SettingsSnapshot>(api.settings()),
    ]);
    return { bootstrap, settings };
  },
  updateSettings: (input: UpdateSettingsRequest) => decode<UpdateSettingsResponse>(api.updateSettings(JSON.stringify(input))),
  listProjects: () => decode<ProjectRecord[]>(api.listProjects()),
  createProject: (input: ProjectEdit) => decode<ProjectRecord>(api.createProject(JSON.stringify(input))),
  updateProject: (project: ProjectRecord, patch: ProjectEdit) =>
    decode<ProjectRecord>(api.updateProject(project.id, JSON.stringify({ expectedRevision: project.revision, patch }))),
  deleteProject: (project: ProjectRecord) =>
    api.deleteProject(project.id, JSON.stringify({ expectedRevision: project.revision })),
  async listWorkspaceFiles(projectId: string | null, sessionId: string | null, query: string | null) {
    return (await decode<{ files: string[] }>(api.workspaceFiles(JSON.stringify({ projectId, sessionId, query })))).files;
  },

  watchSession: (id: string, callback: Listener<SessionFrame>) => api.watchSession(id, null, listen(callback)),
  watchInbox: (callback: Listener<InboxFrame>) => api.watchInbox(null, listen(callback)),
  searchSessions: (query: string) => decode<SessionSearch>(api.searchSessions(JSON.stringify({ query, limit: 20 }))),
  listSessions: () => decode<Session[]>(api.listSessions()),
  async openSession(options?: Options, fork?: ForkRequest) {
    const id = await decode<string>(api.openSession(JSON.stringify({ fork, options })));
    return decode<Session>(api.session(id));
  },
  sessionCapabilities: (id: string) => decode<SessionCapabilities>(api.sessionCapabilities(id)),
  async sessionImage(id: string, image: SessionImage) {
    const encoded = await decode<string>(api.sessionBlob(id, image.blob));
    return `data:${image.mime};base64,${encoded}`;
  },
  history: (id: string, before: number) =>
    decode<{ entries: Entry[]; before: number | null }>(api.sessionHistory(id, JSON.stringify({ before }))),
  async sendInput(id: string, receiptId: string, text: string, attachments: AttachmentRef[]) {
    const parts: object[] = text ? [{ kind: "text", text }] : [];
    for (const item of attachments) parts.push(attachmentPart(item));
    return decode<Receipt>(api.sendInput(id, JSON.stringify({ receiptId, parts, whenBusy: "queue" })));
  },
  stop: (session: string) => api.stopTurn(session),
  withdraw: (session: string, receipt: string) => api.withdrawInput(session, receipt),
  submitGate: (id: string, command: GateCommand) => api.submitGate(id, JSON.stringify(command)),
  setAgentOption: (id: string, option: string, value: AgentOptionValue | null): Promise<void> =>
    decode<void>(api.setAgentOption(id, JSON.stringify({ option, value }))),
  changeMode: (id: string, mode: Partial<Mode>) => decode<ModeChange>(api.changeMode(id, JSON.stringify(mode))),
  candidates: () => decode<{ id: string }[]>(api.listCandidates()),
  purgePreview: (id: string) => decode<SessionPurgePreview>(api.previewPurge(id)),
  purgeSession: (id: string, digest: string) => api.purgeSession(id, digest),

  listMemories: (query: MemoryQuery) => decode<MemoryPage>(api.listMemories(JSON.stringify(query))),
  async memory(id: string): Promise<MemoryDetail> {
    const { memory, evidence, merged } = await decode<{
      memory: MemoryView;
      merged?: MemoryDetail["merged"];
      evidence: ({ available: Entry } | { expired: number })[];
    }>(api.memory(id));
    return {
      memory,
      merged,
      sources: memory.sources.map(({ session, seq }, index) => {
        const source = evidence[index];
        const ref = { sessionId: session, sequence: seq };
        return "available" in source
          ? { ...ref, state: "available", excerpt: excerpt(source.available).slice(0, 500) }
          : { ...ref, state: "expired" };
      }),
    };
  },
  addMemory: (kind: MemoryClass, text: string, scope: MemoryView["scope"]) =>
    api.remember(JSON.stringify({ operation: crypto.randomUUID(), class: kind, text, scope })),
  confirmMemory: (id: string, expectedRevision: number, text?: string) =>
    api.confirmMemory(id, JSON.stringify({ operation: crypto.randomUUID(), expectedRevision, text })),
  undoMerge: (id: string, expectedRevision: number) =>
    api.undoMerge(id, JSON.stringify({ operation: crypto.randomUUID(), expectedRevision })),
  editMemory: (id: string, text: string, expectedRevision: number) =>
    api.reviseMemory(id, JSON.stringify({ operation: crypto.randomUUID(), text, expectedRevision })),
  forgetMemory: (id: string, expectedRevision: number) =>
    api.forgetMemory(id, JSON.stringify({ operation: crypto.randomUUID(), expectedRevision })),
  clearDistilledMemories: () => decode<number>(api.clearMemory()),

  pickFiles: (selectedBytes: number) => decode<AttachmentRef[]>(api.pickFiles(true, selectedBytes)),
  pickFolder: () => api.pickFolder(),
  openPath: (path: string, reveal: boolean, root: string) => api.openPath(path, reveal, root),
  copyText: (text: string) => api.copyText(text),
  readImageDataUrl: (path: string, root: string) => api.readImageDataUrl(path, root),
};
