import fixture from "../crates/miumiu-client/fixtures/desktop.json";
import { expect, open, test, type LayoutTreeNode } from "nsh/test";

const memory = (id: string, memoryClass: string, tier: string, text: string, revision: number, merges: string[] = []) => ({
  id, revision, merges, class: memoryClass, tier, scope: "Global", text, forgotten: false,
  revisedAtMs: new Date(2026, 11, 3, 9, 5).getTime(),
  sources: tier === "owner_stated" ? [] : [{ session: "sess-1", seq: 2 }, { session: "sess-gone", seq: 5 }],
});

interface StubOptions {
  search?: (query: string) => string | Promise<string>;
  capabilities?: (id: string) => string | Promise<string>;
  extraMemories?: ReturnType<typeof memory>[];
  outdatedMember?: string;
  failMemoryPage?: string;
  delayMemoryPage?: Promise<void>;
  notificationPermission?: import("nsh").NotificationPermission;
  permissionResult?: import("nsh").NotificationPermission;
  recovery?: boolean;
  busy?: boolean;
  failShutdown?: boolean;
  keymap?: import("nsh").KeymapSection[];
  layoutRequest?: (method: string, path: string, body: Record<string, unknown>) => string;
  needsSetup: boolean;
  grants?: Record<string, { configDigest: string }>;
  unconfigured?: boolean;
  onlineWithoutRoute?: boolean;
  bootstrapChatRoute?: { model: string; reasoningEffort?: string | null } | null;
  settingsChatRoute?: { model: string; reasoningEffort?: string | null } | null;
  /** The daemon refuses the message before admitting it. */
  sendRejected?: boolean;
  projects?: import("./src/types").ProjectRecord[];
  extraSessions?: ReturnType<typeof session>[];
  purgeBlockers?: string[];
  distillation?: import("./src/types").DistillationState;
  language?: "system" | "zh" | "en";
  locale?: string;
  approvals?: ReturnType<typeof commandRequest>[];
  changedPurge?: boolean;
  gateConflict?: boolean;
  queueInput?: boolean;
  branchMode?: { runtime: string; interaction: string };
  externalOptions?: boolean;
  pending?: string[];
}

const online = {
  connection: "online", baseUrl: "http://127.0.0.1:1", source: "environment", detail: null,
  models: ["gpt-4o", "gpt-4.1"].map((id, i) => ({
    id, owner: "offline", name: i ? "GPT-4.1" : "GPT-4o", wire: "responses",
    limit: { context: 128000, output: 16384, input: null },
    reasoning: i ? ["high", "xhigh"] : [],
  })),
};

const mode = { runtime: "approval-required", interaction: "default", fallback: false };
const session = (id: string, title: string, lastActivityMs = 0) => ({
  head: {
    ...fixture.snapshot.data.head, id, projectId: null as string | null,
    forkedFrom: null as import("./src/watch").Fork | null,
    route: { binding: "default", model: "gpt-4o", reasoningEffort: null } as { binding: string; model: string; reasoningEffort: string | null } | null,
  }, title, mode: { ...mode }, agentOptions: {} as Record<string, import("./src/watch").AgentOptionValue>,
  lastActivityMs, lastTurn: 0, expiredAtMs: null as number | null, pending: [] as string[], state: null as import("./src/watch").Session["state"],
});
const commandRequest = (
  id: string, root: string, description: string,
  request: import("./src/watch").ApprovalRequest | null = null, sessionGrant = true,
) => ({
  ...fixture.inbox.data.gates[0], id, root, session: root, ask: { kind: "approval", description, request, sessionGrant },
});
const otherChat = session("sess-2", "Trip");
function inbox(gates: unknown[], previous: number | null = null, sessions = 1) {
  return {
    ...fixture.inbox, previous, cursor: (previous ?? 0) + 1,
    data: { gates, hints: { ...fixture.inbox.data.hints, sessions } },
  };
}

function createNativeStubs(opts: StubOptions) {
  let needsSetup = opts.needsSetup;
  let generation = 1;
  const lifecycle: string[] = [];
  const power: string[] = [];
  const status = () => JSON.stringify({ generation, phase: needsSetup ? "setup" : "ready" });
  let skippedSetup = false;
  let submittedSetup: Record<string, unknown> | null = null;
  const sentMessages: { sessionId: string; text: string; receiptId: string; whenBusy: string }[] = [];
  const purgeDigests: string[] = [];
  let waiting = [...(opts.approvals ?? [])];
  const answers: unknown[] = [];
  const opened: unknown[] = [];
  const stopped: string[] = [];
  const withdrawals: string[] = [];
  const agentChanges: unknown[] = [];
  const modes: unknown[] = [];
  let inboxReads = 0;
  const loadedSessions: string[] = [];
  const memoryRequests: { method: string; id: string; body: Record<string, unknown> }[] = [];
  let failMemoryPage = opts.failMemoryPage;
  const memories = [
    ...(opts.extraMemories ?? []),
    memory("m1", "personal", "observed", "Lives in Lyon", 1),
    memory("m2", "personal", "owner_stated", "Allergic to peanuts", 3),
    memory("m3", "knowledge", "inferred", "Rust 2024 edition shipped in 1.85", 1),
  ];
  const authenticated = !opts.unconfigured;
  const route = opts.unconfigured || opts.onlineWithoutRoute ? null : { model: "gpt-4o" };
  const first = session("sess-1", "New Chat", 1);
  first.head.memory = !opts.grants || "knowledge/memory" in opts.grants;
  const initial = opts.bootstrapChatRoute !== undefined ? opts.bootstrapChatRoute : route;
  first.head.route = initial ? { binding: "default", model: initial.model, reasoningEffort: opts.bootstrapChatRoute?.reasoningEffort ?? null } : null;
  if (opts.externalOptions) {
    first.head.agent = "reviewer";
    first.head.route = null;
    first.state = "running";
    first.lastTurn = 2;
  }
  first.pending = opts.pending ?? [];
  const bootstrap = {
    ...fixture.bootstrap, features: Object.keys(opts.grants ?? { "knowledge/memory": {} }),
    projects: opts.projects ?? [],
    sessions: [...(initial ? [first] : []), ...(opts.extraSessions ?? [])],
    magpie: authenticated ? online : { ...online, connection: "unreachable", models: [] },
    chatRoute: initial,
  };
  const settingsUpdates: Record<string, unknown>[] = [];
  const settings = {
    keymap: opts.keymap,
    appearance: "system",
    language: opts.language ?? "system",
    workspaceRoot: "/tmp/miumiu-ws",
    chatRoute: opts.settingsChatRoute !== undefined ? opts.settingsChatRoute : route,
    magpie: { baseUrl: null, apiKeyMasked: authenticated ? "••••" : null },
    dataRoot: "/tmp/miumiu-test",
  };

  const layout = (method: string, body = "{}") => {
    const data = JSON.parse(body);
    if (!opts.layoutRequest) {
      if (method === "GET") throw new Error(JSON.stringify({ message: "layout absent", code: "NotFound" }));
      return JSON.stringify({ revision: data.expectedRevision + 1 });
    }
    return opts.layoutRequest(method, String(data.expectedRevision), data);
  };
  const writeMemory = (method: string, id: string, raw: string) => {
    const body = JSON.parse(raw);
    memoryRequests.push({ method, id, body });
    if (method === "POST") {
      const added = memory(`m${memories.length + 1}`, body.class, "owner_stated", body.text, 1);
      memories.unshift(added);
      return JSON.stringify(added);
    }
    const target = memories.find(m => m.id === id)!;
    if (target.revision !== body.expectedRevision) throw new Error(JSON.stringify({ message: "stale", code: "Conflict" }));
    if (method === "confirm" || method === "undo") {
      for (const member of memories.filter(m => target.merges.includes(m.id))) {
        member.forgotten = method === "confirm";
      }
    }
    if (method === "PATCH") Object.assign(target, { text: body.text, revision: target.revision + 1, tier: "owner_stated" });
    else if (method === "confirm") Object.assign(target, { text: body.text ?? target.text, revision: target.revision + 1, tier: "owner_confirmed" });
    else target.forgotten = true;
    return JSON.stringify(target);
  };
  const updateSettings = (raw: string) => {
    const body = JSON.parse(raw);
      settingsUpdates.push(body);
      if (body.keymap === null) delete settings.keymap;
      const req = body as {
        appearance?: string;
        language?: StubOptions["language"];
        workspaceRoot?: string;
        chatRoute?: { model: string; reasoningEffort?: string | null };
        magpie?: { apiKey?: string; clearApiKey?: boolean };
      };
      if (req.appearance) settings.appearance = req.appearance;
      if (req.language) settings.language = req.language;
      if (req.magpie) {
        if (req.magpie.apiKey) settings.magpie.apiKeyMasked = "••••";
        if (req.magpie.clearApiKey) settings.magpie.apiKeyMasked = null;
        bootstrap.magpie = online;
      }
      if (req.chatRoute) bootstrap.chatRoute = settings.chatRoute = req.chatRoute;
      return JSON.stringify({
        saved: true,
        restartRequired: Boolean(req.workspaceRoot && req.workspaceRoot !== settings.workspaceRoot),
        settings,
      });
  };
  return {
    modules: {
      "miumiu/native": {
        "MiuMiuNative.keepAwake": (reason: string) => { power.push(reason || "release"); },
        "MiuMiuNative.coreStatus": () => {
          if (opts.busy) return JSON.stringify({ generation, phase: "failed", failureKind: "busy", reason: "lease held", logPath: "/fixture/run/daemon.log" });
          return opts.recovery ? JSON.stringify({ generation, phase: "recovery" }) : status();
        },
        "MiuMiuNative.resetState": () => {
          lifecycle.push("reset");
          needsSetup = true;
          return status();
        },
        "MiuMiuNative.shutdownCore": () => {
          lifecycle.push("shutdown");
          if (opts.failShutdown) throw new Error("timeout");
          return "null";
        },
        "MiuMiuNative.restartCore": () => {
          lifecycle.push("restart");
          generation++;
          return status();
        },
        "MiuMiuNative.setupStatus": () =>
          JSON.stringify({
            needsSetup,
            appearance: "system",
            language: settings.language,
            dataRoot: "/tmp/miumiu-test",
          }),
        "MiuMiuNative.applySetup": (payloadJson: string) => {
          submittedSetup = JSON.parse(payloadJson) as Record<string, unknown>;
          needsSetup = false;
          return JSON.stringify({ saved: true, restartRequired: false });
        },
        "MiuMiuNative.skipOnboarding": () => {
          skippedSetup = true;
          needsSetup = false;
          return JSON.stringify({ saved: true, restartRequired: false });
        },
        "MiuMiuNative.pickFiles": () => { throw new Error("/Desktop/private.png"); },
        "MiuMiuNative.watchInbox": () => {
          inboxReads++;
          return inbox(waiting);
        },
        "MiuMiuNative.watchSession": (id: string) => {
          loadedSessions.push(id);
          if (opts.externalOptions && id === first.head.id) {
            return { ...fixture.snapshot, cursor: fixture.configOptions.seq,
              data: { head: first.head, entries: [fixture.configOptions], draft: null } };
          }
          return { ...fixture.snapshot, cursor: 0, data: { head: bootstrap.sessions.find(s => s.head.id === id)?.head, entries: [], draft: null } };
        },
        "MiuMiuNative.probeMagpie": () => JSON.stringify(online),
        "MiuMiuNative.refreshModels": () => {
          bootstrap.magpie = online;
          return JSON.stringify(online);
        },
        "MiuMiuNative.bootstrap": () => JSON.stringify(bootstrap),
        "MiuMiuNative.settings": () => JSON.stringify(settings),
        "MiuMiuNative.updateSettings": updateSettings,
        "MiuMiuNative.readLayout": () => layout("GET"),
        "MiuMiuNative.deleteLayout": (raw: string) => layout("DELETE", raw),
        "MiuMiuNative.putLayout": (raw: string) => layout("PUT", raw),
        "MiuMiuNative.workspaceFiles": () => JSON.stringify({ files: ["README.md"] }),
        "MiuMiuNative.listProjects": () => JSON.stringify(bootstrap.projects),
        "MiuMiuNative.listMemories": (raw: string) => {
          const body = JSON.parse(raw);
          memoryRequests.push({ method: "GET", id: "", body });
          const prefix = `${Boolean(body.review)}:${body.class ?? ""}:`;
          const offset = body.after === null ? 0 : Number(body.after.slice(prefix.length));
          if (body.after !== null && (body.after !== prefix + offset || !Number.isSafeInteger(offset) || offset < 0)) {
            throw new Error("Invalid memory cursor");
          }
          if (body.after === failMemoryPage) {
            failMemoryPage = undefined;
            throw new Error("Memory page unavailable");
          }
          const listed = memories
            .filter(m => !m.forgotten && (!body.class || m.class === body.class))
            .filter(m => !body.review || m.tier === "observed" || m.tier === "inferred")
            .sort((a, b) => b.revisedAtMs - a.revisedAtMs);
          const end = offset + body.limit;
          const response = JSON.stringify({
            memories: listed.slice(offset, end),
            next: end < listed.length ? prefix + end : null,
            distillation: opts.distillation ?? fixture.memoryPage.distillation,
          });
          return offset && opts.delayMemoryPage ? opts.delayMemoryPage.then(() => response) : response;
        },
        "MiuMiuNative.remember": (raw: string) => writeMemory("POST", "", raw),
        "MiuMiuNative.confirmMemory": (id: string, raw: string) => writeMemory("confirm", id, raw),
        "MiuMiuNative.undoMerge": (id: string, raw: string) => writeMemory("undo", id, raw),
        "MiuMiuNative.reviseMemory": (id: string, raw: string) => writeMemory("PATCH", id, raw),
        "MiuMiuNative.forgetMemory": (id: string, raw: string) => writeMemory("DELETE", id, raw),
        "MiuMiuNative.clearMemory": () => {
          memoryRequests.push({ method: "clear", id: "", body: {} });
          const distilled = memories.filter(m => !m.forgotten && ["observed", "inferred"].includes(m.tier));
          for (const item of distilled) item.forgotten = true;
          return JSON.stringify(distilled.length);
        },
        "MiuMiuNative.memory": (id: string) => JSON.stringify({
          memory: memories.find(m => m.id === id),
          merged: memories.find(m => m.id === id)?.merges.map(member => ({
            memory: memories.find(m => m.id === member),
            current: member !== opts.outdatedMember,
          })),
          evidence: [{ available: { kind: "input", parts: [{ kind: "text", text: "I moved to Lyon last year" }] } }, { expired: 1 }],
        }),
        "MiuMiuNative.previewPurge": () => JSON.stringify({
          sessions: ["sess-1"], memories: { m1: 2 }, forks: ["sess-fork"],
          blocked: opts.purgeBlockers ?? [], digest: `digest-${purgeDigests.length + 1}`,
        }),
        "MiuMiuNative.purgeSession": (_id: string, digest: string) => {
          purgeDigests.push(digest);
          if (opts.changedPurge && purgeDigests.length === 1) throw new Error(JSON.stringify({ message: "stale", code: "Conflict" }));
          bootstrap.sessions = [session("sess-2", "Fresh chat")];
          return "null";
        },
        "MiuMiuNative.searchSessions": (raw: string) =>
          opts.search?.(JSON.parse(raw).query) ?? JSON.stringify(fixture.sessionSearch),
        "MiuMiuNative.listSessions": () => JSON.stringify(bootstrap.sessions),
        "MiuMiuNative.sessionCapabilities": opts.capabilities ?? (() => JSON.stringify(fixture.capabilities)),
        "MiuMiuNative.session": (id: string) => JSON.stringify(bootstrap.sessions.find(s => s.head.id === id)),
        "MiuMiuNative.openSession": (raw: string) => {
          const request = JSON.parse(raw);
          opened.push(request);
          const branch = session(`fork-${opened.length}`, "New branch", 4);
          const source = bootstrap.sessions.find(s => s.head.id === request.fork?.session);
          if (source) {
            branch.lastTurn = source.lastTurn;
            branch.state = source.state;
          }
          if (source && !request.options) {
            branch.head = { ...source.head, id: branch.head.id };
            branch.mode = { ...source.mode };
          } else {
            const agent = request.options?.agent;
            branch.head.memory = bootstrap.features.includes("knowledge/memory") && request.options?.memory !== "off";
            branch.head.agent = agent?.profile ?? "builtin";
            const selected = agent?.kind === "pinned" ? agent : bootstrap.chatRoute;
            branch.head.route = branch.head.agent === "builtin" && selected ? {
              binding: agent?.kind === "pinned" ? "pinned" : "default",
              model: selected.model, reasoningEffort: selected.reasoningEffort ?? null,
            } : null;
            Object.assign(branch.mode, request.options?.mode);
            branch.head.ceiling = { ...branch.head.ceiling, ...request.options?.mode };
          }
          if (request.fork) branch.head.forkedFrom = { session: request.fork.session, at: request.fork.at ?? 0 };
          bootstrap.sessions.push(branch);
          return JSON.stringify(branch.head.id);
        },
        "MiuMiuNative.listCandidates": () => JSON.stringify([{ id: "builtin" }, { id: "reviewer" }]),
        "MiuMiuNative.setAgentOption": (id: string, raw: string) => {
          const change = JSON.parse(raw);
          agentChanges.push([id, change]);
          if (change.value === null) delete first.agentOptions[change.option];
          else first.agentOptions[change.option] = change.value;
          return "null";
        },
        "MiuMiuNative.changeMode": (_id: string, raw: string) => {
          const patch = JSON.parse(raw);
          modes.push(patch);
          if (opts.branchMode) return JSON.stringify({ kind: "needsBranch", mode: opts.branchMode });
          Object.assign(first.mode, patch);
          return JSON.stringify({ kind: "applied" });
        },
        "MiuMiuNative.sendInput": (sessionId: string, raw: string) => {
          const { receiptId, parts, whenBusy } = JSON.parse(raw);
          sentMessages.push({ sessionId, text: parts[0].text, receiptId, whenBusy });
          if (opts.sendRejected) throw new Error("Service Unavailable");
          if (opts.queueInput) first.pending.push(receiptId);
          return JSON.stringify(opts.queueInput ? { status: "pending" } : { status: "accepted", seq: 1 });
        },
        "MiuMiuNative.withdrawInput": (_id: string, id: string) => {
          withdrawals.push(id);
          first.pending = first.pending.filter(x => x !== id);
          return "null";
        },
        "MiuMiuNative.stopTurn": (id: string) => { stopped.push(id); return "null"; },
        "MiuMiuNative.submitGate": (id: string, raw: string) => {
          const command = JSON.parse(raw);
          answers.push({ id, ...command });
          if (opts.gateConflict) {
            waiting = [commandRequest("new-gate", "sess-1", "Another request")];
            throw new Error(JSON.stringify({ message: "stale gate", code: "Conflict" }));
          }
          return "null";
        },
      },
    },
    power, first, stopped, answers, opened, agentChanges, modes, withdrawals,
    inboxReads: () => inboxReads,
    getSubmittedSetup: () => submittedSetup,
    lifecycle,
    wasSetupSkipped: () => skippedSetup,
    getSentMessages: () => sentMessages,
    getPurgeDigests: () => purgeDigests,
    getLoadedSessions: () => loadedSessions,
    getMemoryRequests: () => memoryRequests,
    memoryQueries: () => memoryRequests.filter(r => r.method === "GET").map(r => r.body),
    getSettingsUpdates: () => settingsUpdates,
    reviseMemoryElsewhere: (id: string, text?: string) => {
      const target = memories.find(m => m.id === id);
      if (target) Object.assign(target, { revision: target.revision + 1, text: text ?? target.text });
    },
  };
}

async function openApp(opts: StubOptions) {
  const stubs = createNativeStubs(opts);
  const shows: unknown[] = [];
  const closes: { id: string }[] = [];
  const badges: { count: number }[] = [];
  let permReqs = 0;
  const app = await open("./WatchApp.tsx", {
    clock: opts.layoutRequest ? {} : undefined,
    width: 1280, height: 800, platform: "macos", locale: opts.locale,
    modules: {
      ...stubs.modules,
      nsh: {
        "Notifications.permission": () => opts.notificationPermission ?? "granted",
        "Notifications.requestPermission": () => {
          permReqs++;
          return opts.permissionResult ?? "granted";
        },
        "Notifications.show": (options: unknown) => {
          shows.push(options);
          return true;
        },
        "Notifications.close": (id: string) => {
          closes.push({ id });
        },
        "Notifications.setBadge": (count: number) => {
          badges.push({ count });
        },
      },
    },
  });
  return {
    stubs, app,
    notifyShows: () => [...shows],
    notifyCloses: () => [...closes],
    notifyBadges: () => [...badges],
    permissionRequests: () => permReqs,
  };
}

test("onboarding submits setup and enters workspace", async () => {
  const { stubs, app } = await openApp({ needsSetup: true });
  await app.waitFor("Welcome to MiuMiu");
  await app.type("id:onboarding-apikey-input", "sk-test-key");
  await app.press("id:onboarding-refresh");
  await app.waitFor("id:onboarding-model-gpt-4o");
  await app.press("id:onboarding-model-gpt-4o");
  await app.press("id:onboarding-submit-btn");
  await app.waitFor("id:new-chat-btn");

  expect(stubs.getSubmittedSetup()?.model).toBe("gpt-4o");
  expect(stubs.getSubmittedSetup()?.magpie).toEqual({ apiKey: "sk-test-key" });
  expect(app.texts()).toContain("New Chat");
  expect(app.texts()).toContain("Settings");
});

test("the picker refreshes Magpie and offers only advertised reasoning levels", async () => {
  const { app, stubs } = await openApp({
    needsSetup: false, bootstrapChatRoute: { model: "gpt-4.1" },
    branchMode: { runtime: "full-access", interaction: "default" },
  });
  await app.waitFor("id:model-picker-btn");
  stubs.first.lastTurn = 5;
  stubs.first.state = { ended: "completed" };
  await app.press("id:model-picker-btn");
  await app.press("id:model-refresh");
  await app.waitFor("id:effort-xhigh");
  expect(app.shows("id:effort-low")).toBe(false);
  expect(app.shows("id:effort-max")).toBe(false);
  await app.press("id:effort-xhigh");
  await app.waitFor("id:session-row-fork-1");
  await app.waitFor("id:branch-origin-change-effort");
  expect(app.shows("id:session-status-fork-1")).toBe(false);
  expect(app.shows("id:sidebar-attention-row-fork-1")).toBe(false);
  await app.waitFor("Extra high");
  const agent = { kind: "pinned", model: "gpt-4.1", reasoningEffort: "xhigh" };
  expect(stubs.opened).toEqual([{
    fork: { session: "sess-1", at: null },
    options: { projectId: null, agent, mode: { runtime: "approval-required", interaction: "default" } },
  }]);
  await app.press("id:model-picker-btn");
  await app.press("id:effort-xhigh");
  expect(stubs.opened.length).toBe(1);
  await app.press("id:mode-picker-btn");
  await app.press("id:mode-option-full-access");
  await app.waitFor("id:session-row-fork-2");
  await app.waitFor("id:session-branch-fork-2");
  await app.waitFor("id:branch-origin-change-mode");
  expect(stubs.opened[1]).toEqual({
    fork: { session: "fork-1", at: null },
    options: { projectId: null, agent, mode: { runtime: "full-access", interaction: "default" } },
  });
  expect(stubs.getSettingsUpdates()).toEqual([]);
});

test("refreshing unchanged gateway settings publishes models for the composer", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, unconfigured: true });
  await app.waitFor("id:settings-btn");
  await app.press("id:settings-btn");
  await app.press("id:settings-refresh");
  await app.waitFor("id:settings-model-gpt-4o");
  await app.press("id:settings-back-btn");
  await app.press("id:model-picker-btn");
  await app.waitFor("GPT-4o");
  expect(stubs.getSettingsUpdates()).toEqual([]);
});

test("a saved key is not sent again when its masked suffix did not change", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.waitFor("id:settings-btn");
  await app.press("id:settings-btn");
  await app.type("id:settings-apikey-input", "new-key");
  await app.press("id:save-settings-btn");
  await app.waitFor("Settings saved.");
  await app.press("id:save-settings-btn");
  expect(stubs.getSettingsUpdates()[0].magpie).toEqual({ apiKey: "new-key" });
  expect(stubs.getSettingsUpdates()[1].magpie === undefined).toBe(true);
});

test("settings can clear a saved gateway key without disclosing it", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.waitFor("id:settings-btn");
  await app.press("id:settings-btn");
  await app.waitFor("id:magpie-clear-key");
  await app.press("id:magpie-clear-key");
  await app.press("id:save-settings-btn");
  await app.waitFor("Settings saved.");
  expect(stubs.getSettingsUpdates()[0].magpie).toEqual({ clearApiKey: true });
});

const capabilityHint = "Changes apply to new sessions. Branch or open a new chat.";
const externalNotice = "The external harness runs its own tools, skills and MCP servers. MiuMiu neither defines nor forwards them.";

test("Inspector expands builtin grants and provider states and refreshes memory access", async () => {
  let view = fixture.capabilities;
  const { app } = await openApp({ needsSetup: false, capabilities: () => JSON.stringify(view) });
  await app.press("id:inspector-toggle-btn");
  await app.waitFor(capabilityHint);
  expect(app.shows("Workspace instructions")).toBe(false);
  await app.press("id:inspector-capabilities-details");
  await app.waitFor("read_file · Callable");
  for (const line of ["Workspace instructions", "AGENTS.md · Loaded", "sub/AGENTS.md · Skipped (access denied)",
    "Read workspace", "Guide · guide · Listed", "check.sh · Callable",
    "Rejected · duplicate · Duplicate skill name", "remote · Connected", "mcp__remote__echo · Next session",
    "lookup · Definition changed", "Memory reads · On / Learning · Off"]) {
    expect(app.texts()).toContain(line);
  }
  view = { ...view, memory: { reads: false, learns: false } };
  await app.press("id:inspector-capabilities-refresh");
  await app.waitFor("Memory reads · Off / Learning · Off");
});

test("Inspector explains skipped workspace instructions in Chinese", async () => {
  const { builtin } = fixture.capabilities.agent;
  const agentsFiles = [
    { path: "AGENTS.md", state: "tooLarge" },
    { path: "sub/AGENTS.md", state: "unreadable" },
  ];
  const { app } = await openApp({
    needsSetup: false, language: "zh",
    capabilities: () => JSON.stringify({ ...fixture.capabilities, agent: { builtin: { ...builtin, agentsFiles } } }),
  });
  await app.press("id:inspector-toggle-btn");
  await app.waitFor("id:inspector-capabilities-details");
  await app.press("id:inspector-capabilities-details");
  await app.waitFor("工作区指令");
  expect(app.texts()).toContain("AGENTS.md · 已跳过（超出剩余额度）");
  expect(app.texts()).toContain("sub/AGENTS.md · 已跳过（无法读取）");
});

test("running ACP sessions change next-turn options without branching or rewriting confirmation", async () => {
  const { app, stubs } = await openApp({
    needsSetup: false, externalOptions: true, capabilities: () => JSON.stringify(fixture.externalCapabilities),
  });
  await app.press("id:agent-option-model");
  await app.press("id:agent-option-choice-model-large");
  await app.waitFor("Large");
  await app.press("id:inspector-toggle-btn");
  await app.waitFor("Confirmed at turn 2");
  expect(app.texts()).toContain("Model → Small");
  expect(app.texts()).toContain("Fast → Off");
  await app.press("id:agent-option-model");
  await app.press("id:agent-option-unset-model");
  await app.waitFor("Small");
  await app.press("id:agent-option-fast");
  await app.press("id:agent-option-choice-fast-true");
  await app.waitFor("On");
  expect(stubs.agentChanges).toEqual([
    ["sess-1", { option: "model", value: { choice: "large" } }],
    ["sess-1", { option: "model", value: null }],
    ["sess-1", { option: "fast", value: { toggle: true } }],
  ]);
  expect(stubs.opened).toEqual([]);
});

test("external sessions show frozen grants and a stale profile hint without builtin tools", async () => {
  const external = fixture.externalCapabilities;
  const { app } = await openApp({ needsSetup: false, capabilities: () => JSON.stringify({
    ...external, profile: { ...external.profile, current: false },
  }) });
  await app.press("id:inspector-toggle-btn");
  await app.waitFor(externalNotice);
  expect(app.texts()).toContain("Read workspace");
  expect(app.texts()).toContain(capabilityHint);
  expect(app.texts()).toContain("Memory reads · Off / Learning · On");
  expect(app.shows("id:inspector-capabilities-details")).toBe(false);
  expect(app.shows("Core tools")).toBe(false);
  expect(app.shows("Workspace instructions")).toBe(false);
});

test("mode and turn refreshes supersede an older read of the same session", async () => {
  let release!: (value: string) => void;
  const delayed = new Promise<string>(resolve => { release = resolve; });
  let response: string | Promise<string> = delayed;
  const { app } = await openApp({ needsSetup: false, capabilities: () => response });
  await app.press("id:inspector-toggle-btn");
  await app.waitFor("Loading capabilities…");
  const plan = { ...fixture.capabilities, mode: { ...fixture.capabilities.mode, interaction: "plan" } };
  response = JSON.stringify(plan);
  await app.press("id:mode-picker-btn");
  await app.press("id:mode-plan-toggle");
  const current = "Ceiling · Approval required / Current · Plan · Approval required";
  await app.waitFor(current);
  release(JSON.stringify(fixture.capabilities));
  await app.wait(0);
  expect(app.texts()).toContain(current);
  response = JSON.stringify({ ...plan, memory: { reads: true, learns: true } });
  await app.host.send("watch-sess-1", fixture.snapshot);
  await app.host.send("watch-sess-1", fixture.delta);
  await app.waitFor("Memory reads · On / Learning · On");
});

test("a delayed Inspector response cannot replace the next session's capabilities", async () => {
  let release!: (value: string) => void;
  const delayed = new Promise<string>(resolve => { release = resolve; });
  const { app } = await openApp({
    needsSetup: false, extraSessions: [otherChat],
    capabilities: id => id === "sess-1" ? delayed : JSON.stringify(fixture.externalCapabilities),
  });
  await app.press("id:inspector-toggle-btn");
  await app.waitFor("Loading capabilities…");
  await app.press("id:session-row-sess-2");
  await app.waitFor(externalNotice);
  release(JSON.stringify(fixture.capabilities));
  await app.wait(0);
  expect(app.texts()).toContain(externalNotice);
  expect(app.shows("id:inspector-capabilities-details")).toBe(false);
});

test("sidebar search keeps its query when opening a hit and clears back to projects", async () => {
  const id = fixture.sessionSearch.hits[0].sessionId;
  const { app, stubs } = await openApp({ needsSetup: false, extraSessions: [session(id, "Release")] });
  await app.type("id:sidebar-search", "deploy");
  await app.waitFor(`id:search-excerpt-${id}`);
  expect(app.texts()).toContain("deploy to staging");
  expect(app.shows("id:new-project-btn")).toBe(false);
  await app.press(`id:search-row-${id}`);
  expect(stubs.getLoadedSessions().at(-1)).toBe(id);
  expect(app.shows(`id:search-row-${id}`)).toBe(true);
  await app.press("id:sidebar-search-clear");
  await app.waitFor("id:new-project-btn");
  expect(app.shows("id:sidebar-search-clear")).toBe(false);
});

test("a delayed prefix reply cannot replace a newer session search", async () => {
  let release!: (value: string) => void;
  const delayed = new Promise<string>(resolve => { release = resolve; });
  const empty = JSON.stringify({ hits: [], truncated: false });
  const { app } = await openApp({
    needsSetup: false,
    search: query => {
      if (query === "dep") return delayed;
      if (query !== "deploy") return empty;
      return JSON.stringify({ hits: [{ sessionId: "sess-1", titleMatch: true, excerpt: null }], truncated: true });
    },
  });
  await app.type("id:sidebar-search", "dep");
  expect(app.shows("id:sidebar-search-empty")).toBe(false);
  await app.type("id:sidebar-search", "loy");
  await app.waitFor("id:sidebar-search-truncated");
  release(empty);
  await app.wait(0);
  expect(app.shows("id:search-row-sess-1")).toBe(true);
  expect(app.shows("id:search-excerpt-sess-1")).toBe(false);
});

test("a sessions hint refreshes live search and drops a purged hit", async () => {
  let refreshed = false;
  const { app } = await openApp({
    needsSetup: false,
    search: () => JSON.stringify({
      hits: [{ ...fixture.sessionSearch.hits[0], sessionId: "sess-1" }], truncated: refreshed,
    }),
  });
  await app.type("id:sidebar-search", "deploy");
  await app.waitFor("id:search-row-sess-1");
  await app.press("id:purge-session-btn");
  await app.press("id:purge-confirm-btn");
  await app.waitFor("id:purge-dialog", { state: "gone" });
  refreshed = true;
  await app.host.send("inbox", inbox([], 1, 2));
  await app.waitFor("id:sidebar-search-truncated");
  await app.waitFor("id:sidebar-search-empty");
  expect(app.shows("id:search-row-sess-1")).toBe(false);
});

test("Chinese sidebar search localizes the placeholder and empty result", async () => {
  const { app } = await openApp({
    needsSetup: false, locale: "zh-CN", search: () => JSON.stringify({ hits: [], truncated: false }),
  });
  await app.type("text:搜索会话", "部署");
  await app.waitFor("未找到与“部署”匹配的会话");
});

test("ready workspace renders sidebar, toggles inspector, and opens settings", async () => {
  const { app } = await openApp({ needsSetup: false });
  await app.waitFor("id:new-chat-btn");
  expect(app.texts()).toContain("New Project");
  expect(app.texts()).toContain("New Chat");
  expect(app.texts()).toContain("Settings");
  expect(app.shows("id:inspector-drawer")).toBe(false);

  await app.press("id:inspector-toggle-btn");
  await app.waitFor("id:inspector-drawer");
  expect(app.shows("id:inspector-drawer")).toBe(true);

  await app.press("id:inspector-toggle-btn");
  await app.waitFor("id:inspector-drawer", { state: "gone" });
  expect(app.shows("id:inspector-drawer")).toBe(false);

  await app.press("id:settings-btn");
  await app.waitFor("Appearance");
  expect(app.shows("id:settings-back-btn")).toBe(true);
});

test("a profile without a memory grant has no Memories entry or Incognito controls", async () => {
  const { app } = await openApp({ needsSetup: false, grants: { "workspace/read": { configDigest: "test" } } });
  await app.waitFor("id:new-chat-btn");
  expect(app.shows("id:memories-btn")).toBe(false);
  expect(app.shows("id:memory-picker-btn")).toBe(false);
  expect(app.shows("id:session-incognito-sess-1")).toBe(false);
});

test("Incognito is a reversible draft choice until the first message opens a chat", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, onlineWithoutRoute: true });
  await app.waitFor("id:memory-picker-btn");
  await app.press("id:memory-picker-btn");
  await app.press("id:memory-option-off");
  await app.waitFor("id:memory-incognito-label");
  await app.press("id:memory-picker-btn");
  expect(app.enabled("id:memory-option-on")).toBe(true);
  await app.press("id:memory-option-on");
  expect(app.shows("id:memory-incognito-label")).toBe(false);
  await app.press("id:memory-picker-btn");
  await app.press("id:memory-option-off");
  await app.press("id:model-picker-btn");
  await app.press("id:model-option-gpt-4o");
  expect(stubs.opened).toEqual([]);
  await app.type("id:composer-input", "hello");
  await app.press("id:send-btn");
  await app.waitFor("id:session-incognito-fork-1");
  expect(stubs.opened).toEqual([{
    options: { projectId: null, memory: "off", agent: { kind: "pinned", model: "gpt-4o", reasoningEffort: null } },
  }]);
  expect(stubs.getSentMessages()[0].sessionId).toBe("fork-1");
  await app.press("id:memory-picker-btn");
  await app.waitFor("Use memory");
  expect(app.enabled("id:memory-option-on")).toBe(false);
});

test("an external chat takes the Incognito draft and a fresh draft resets to the profile", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, onlineWithoutRoute: true, locale: "zh-CN" });
  await app.press("id:memory-picker-btn");
  await app.waitFor("使用记忆");
  await app.press("id:memory-option-off");
  await app.waitFor("无痕");
  await app.press("id:harness-picker-btn");
  await app.press("id:harness-option-reviewer");
  await app.waitFor("id:session-incognito-fork-1");
  expect(stubs.opened).toEqual([{
    options: { projectId: null, memory: "off", agent: { kind: "external", profile: "reviewer" } },
  }]);
  await app.press("id:new-chat-btn");
  await app.waitFor("id:model-picker-btn");
  expect(app.shows("id:memory-incognito-label")).toBe(false);
});

test("switching a chat to Incognito branches once and keeps the original available", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.press("id:memory-picker-btn");
  await app.press("id:memory-option-off");
  await app.waitFor("id:branch-origin-change-memory");
  await app.waitFor("id:session-incognito-fork-1");
  expect(app.texts()).toContain("Switched to Incognito");
  expect(app.texts()).toContain("Incognito");
  expect(stubs.opened).toEqual([{
    fork: { session: "sess-1", at: null },
    options: {
      projectId: null, memory: "off", agent: { kind: "builtin" },
      mode: { runtime: "approval-required", interaction: "default" },
    },
  }]);
  await app.press("id:memory-picker-btn");
  expect(app.enabled("id:memory-option-on")).toBe(false);
  await app.press("id:memory-option-off");
  expect(stubs.opened.length).toBe(1);
  await app.press("id:branch-origin-open");
  await app.waitFor("id:memory-incognito-label", { state: "gone" });
  expect(app.shows("id:session-incognito-sess-1")).toBe(false);
});

test("Incognito persists across effort, permission and agent branches", async () => {
  const original = session("private", "Private");
  original.head.memory = false;
  original.head.route = { binding: "default", model: "gpt-4.1", reasoningEffort: null };
  const wider = { runtime: "full-access", interaction: "default" };
  const { app, stubs } = await openApp({ needsSetup: false, extraSessions: [original], branchMode: wider });
  await app.press("id:session-row-private");
  await app.waitFor("id:memory-incognito-label");
  await app.press("id:model-picker-btn");
  await app.press("id:effort-xhigh");
  await app.waitFor("id:session-incognito-fork-1");
  await app.press("id:mode-picker-btn");
  await app.press("id:mode-option-full-access");
  await app.waitFor("id:session-incognito-fork-2");
  await app.press("id:harness-picker-btn");
  await app.press("id:harness-option-reviewer");
  await app.waitFor("id:session-incognito-fork-3");
  expect(app.shows("id:branch-origin-change-memory")).toBe(false);
  const agent = { kind: "pinned", model: "gpt-4.1", reasoningEffort: "xhigh" };
  const options = { projectId: null, memory: "off", agent, mode: wider };
  expect(stubs.opened).toEqual([
    { fork: { session: "private", at: null }, options: { ...options, mode: { runtime: "approval-required", interaction: "default" } } },
    { fork: { session: "fork-1", at: null }, options },
    { fork: { session: "fork-2", at: null }, options: { ...options, agent: { kind: "external", profile: "reviewer" } } },
  ]);
});

test("Settings saves effort alone and warns about matching default sessions", async () => {
  const route = { model: "gpt-4.1", reasoningEffort: "high" };
  const running = session("running", "Running");
  running.state = "stopping";
  running.head.route = { ...route, binding: "default" };
  const pinned = session("pin", "Pinned");
  pinned.head.route = { ...route, binding: "pinned" };
  const expired = session("expired", "Expired");
  expired.expiredAtMs = 1;
  expired.head.route = running.head.route;
  const { app, stubs } = await openApp({
    needsSetup: false, bootstrapChatRoute: route, settingsChatRoute: route,
    extraSessions: [running, pinned, expired, otherChat],
  });
  await app.press("id:settings-btn");
  await app.waitFor("id:settings-effort-xhigh");
  expect(app.shows("id:settings-route-affected")).toBe(false);
  await app.press("id:settings-effort-xhigh");
  await app.waitFor("id:settings-route-affected");
  expect(app.texts().join(" ")).toContain("open chats: 2 (1 running or stopping)");
  await app.press("id:save-settings-btn");
  await app.waitFor("Settings saved.");
  expect(stubs.getSettingsUpdates()[0].chatRoute).toEqual({ model: "gpt-4.1", reasoningEffort: "xhigh" });
  await app.press("id:settings-back-btn");
  await app.waitFor("High");
  // Re-picking the stale default session's model/effort branches into a working pinned session.
  await app.press("id:model-picker-btn");
  await app.press("id:effort-high");
  await app.waitFor("id:session-row-fork-1");
  expect(stubs.opened).toEqual([{
    fork: { session: "sess-1", at: null },
    options: {
      projectId: null,
      agent: { kind: "pinned", model: "gpt-4.1", reasoningEffort: "high" },
      mode: { runtime: "approval-required", interaction: "default" },
    },
  }]);
});

test("pre-send model pick drops unsupported effort and survives builtin harness re-pick", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, onlineWithoutRoute: true });
  await app.waitFor("id:model-picker-btn");
  await app.press("id:model-picker-btn");
  await app.press("id:model-option-gpt-4.1");
  await app.press("id:model-picker-btn");
  await app.press("id:effort-high");
  await app.waitFor("High");
  await app.press("id:model-picker-btn");
  await app.press("id:model-option-gpt-4o");
  await app.press("id:harness-picker-btn");
  await app.press("id:harness-option-builtin");
  await app.type("id:composer-input", "hello");
  await app.press("id:send-btn");
  await app.waitFor("id:session-row-fork-1");
  expect(stubs.opened).toEqual([{
    options: { projectId: null, agent: { kind: "pinned", model: "gpt-4o", reasoningEffort: null } },
  }]);
});

test("onboarding skip enters workspace and lets user connect Magpie in settings", async () => {
  const { stubs, app } = await openApp({ needsSetup: true, unconfigured: true });
  await app.waitFor("Welcome to MiuMiu");
  await app.press("id:onboarding-skip-btn");
  await app.waitFor("id:open-settings-cta");

  expect(stubs.wasSetupSkipped()).toBe(true);
  expect(app.texts()).toContain("Configure model");
  expect(app.texts()).toContain("Open Settings");

  await app.press("id:open-settings-cta");
  await app.waitFor("id:settings-apikey-input");
  await app.type("id:settings-apikey-input", "sk-later-key");
  await app.press("id:settings-refresh");
  await app.waitFor("id:settings-model-gpt-4o");
  await app.press("id:settings-model-gpt-4o");
  await app.press("id:save-settings-btn");
  await app.waitFor("Settings saved.");

  await app.press("id:settings-back-btn");
  await app.waitFor("id:model-picker-btn");
  expect(app.texts()).toContain("GPT-4o");
  expect(app.shows("id:open-settings-cta")).toBe(false);
});

test("blocks message submission without clearing composer when Magpie is online but chatRoute is absent", async () => {
  const { stubs, app } = await openApp({ needsSetup: true, onlineWithoutRoute: true });
  await app.waitFor("Welcome to MiuMiu");
  await app.press("id:onboarding-skip-btn");
  await app.waitFor("id:open-settings-cta");

  expect(stubs.wasSetupSkipped()).toBe(true);
  expect(app.texts()).toContain("Select model");
  expect(app.texts()).not.toContain("GPT-4o");
  expect(app.texts()).not.toContain("GPT-4.1");

  await app.type("id:composer-input", "Hello before route");
  await app.press("id:send-btn");
  await app.waitFor("No chat model selected yet. Choose a model below or set a default in Settings.");
  expect(stubs.getSentMessages().length).toBe(0);

  await app.press("id:model-picker-btn");
  await app.press("id:model-option-gpt-4.1");
  await app.press("id:model-picker-btn");
  await app.press("id:effort-high");
  await app.waitFor("High");
  expect(stubs.opened).toEqual([]);
  expect(stubs.getSettingsUpdates()).toEqual([]);
  expect(app.shows("id:open-settings-cta")).toBe(false);

  await app.press("id:send-btn");
  expect(stubs.getSentMessages().length).toBe(1);
  expect(stubs.getSentMessages()[0].text).toBe("Hello before route");
  expect(stubs.opened).toEqual([{
    options: { projectId: null, agent: { kind: "pinned", model: "gpt-4.1", reasoningEffort: "high" } },
  }]);
});

test("a message the daemon refuses before admission stays in the composer", async () => {
  const { stubs, app } = await openApp({ needsSetup: false, sendRejected: true });
  await app.waitFor("id:composer-input");
  await app.type("id:composer-input", "Keep this draft");
  await app.press("id:send-btn");
  await app.waitFor("Service Unavailable");
  expect(stubs.getSentMessages().length).toBe(1);
  await app.waitFor("Keep this draft");
});

test("an expired session is marked, shows why it is empty, and takes no message", async () => {
  const { stubs, app } = await openApp({
    needsSetup: false,
    extraSessions: [{ ...session("sess-old", "Old trip"), expiredAtMs: 5 }],
  });
  await app.waitFor("id:session-expired-sess-old");
  expect(app.shows("id:session-expired-sess-1")).toBe(false);
  expect(app.enabled("id:composer-input")).toBe(true);

  await app.press("id:session-row-sess-old");
  await app.waitFor("id:expired-session-placeholder");
  expect(app.texts()).toContain(
    "This session expired and its original messages were deleted; the memories distilled from it remain.",
  );
  expect(app.texts()).toContain("This session expired, so it can't take new messages.");
  expect(app.enabled("id:composer-input")).toBe(false);
  expect(app.enabled("id:memory-picker-btn")).toBe(false);
  expect(app.enabled("id:send-btn")).toBe(false);
  expect(stubs.getSentMessages().length).toBe(0);

  await app.press("id:session-row-sess-1");
  await app.waitFor("id:expired-session-placeholder", { state: "gone" });
  expect(app.enabled("id:composer-input")).toBe(true);
  expect(app.shows("id:composer-blocked-reason")).toBe(false);
});

test("purging the open session shows what it erases, then follows the surviving session", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  await app.press("id:purge-session-btn");
  await app.waitFor("id:purge-dialog");
  expect(app.shows("id:purge-memory-m1")).toBe(true);
  expect(app.shows("id:purge-fork-sess-fork")).toBe(true);
  expect(app.shows("id:purge-blockers")).toBe(false);

  await app.press("id:purge-confirm-btn");
  await app.waitFor("id:purge-dialog", { state: "gone" });
  expect(stubs.getPurgeDigests()).toEqual(["digest-1"]);
  await app.waitFor("id:session-row-sess-2");
  expect(app.shows("id:session-row-sess-1")).toBe(false);
  expect(stubs.getLoadedSessions().at(-1)).toBe("sess-2");
});

test("a session that cannot be purged yet says why and offers no confirmation", async () => {
  const { stubs, app } = await openApp({
    needsSetup: false,
    purgeBlockers: ["sess-1"],
  });
  await app.press("id:purge-session-btn");
  await app.waitFor("id:purge-blockers");
  expect(app.texts()).toContain("This session still has a reply in progress; purge it once that ends.");
  expect(app.enabled("id:purge-confirm-btn")).toBe(false);

  await app.press("id:purge-cancel-btn");
  await app.waitFor("id:purge-dialog", { state: "gone" });
  expect(stubs.getPurgeDigests()).toEqual([]);
  expect(app.shows("id:session-row-sess-1")).toBe(true);
});

test("open turns in a session and its children share one purge warning in Chinese", async () => {
  const { app } = await openApp({
    needsSetup: false,
    locale: "zh-CN",
    purgeBlockers: ["sess-1", "child"],
  });
  await app.press("id:purge-session-btn");
  await app.waitFor("id:purge-blockers");
  const warning = "这个会话还有正在进行的回复，结束后再清除。";
  expect(app.texts().filter((text) => text === warning)).toEqual([warning]);
  expect(app.enabled("id:purge-confirm-btn")).toBe(false);
});

const knowledgeRows = () =>
  Array.from({ length: 51 }, (_, i) => memory(`k${i}`, "knowledge", "owner_confirmed", `Fact ${i}`, 1));
const moreKnowledge = "id:memory-load-more-knowledge";

test("memory pagination fetches only the five first pages until requested", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, extraMemories: knowledgeRows() });
  await app.press("id:memories-btn");
  await app.waitFor("Knowledge (50+)");
  expect(stubs.memoryQueries()).toEqual([null, "personal", "feedback", "project", "knowledge"].map(kind => ({
    review: kind === null, class: kind, after: null, limit: 50,
  })));
  expect(app.shows("id:memory-k50")).toBe(false);
  await app.press(moreKnowledge);
  await app.waitFor("Knowledge (51)");
  expect(stubs.memoryQueries().length).toBe(6);
  expect(stubs.memoryQueries()[5]).toEqual({ review: false, class: "knowledge", after: "false:knowledge:50", limit: 50 });
  expect(app.shows(moreKnowledge)).toBe(false);
});

test("memory pagination offers more after an entirely pending class page", async () => {
  const extraMemories = Array.from({ length: 50 }, (_, i) => memory(`p${i}`, "personal", "observed", `Pending ${i}`, 1));
  const { app, stubs } = await openApp({ needsSetup: false, extraMemories });
  await app.press("id:memories-btn");
  await app.waitFor("Personal (0+)");
  expect(app.shows("No personal memories yet.")).toBe(false);
  expect(stubs.memoryQueries().length).toBe(5);
  await app.press("id:memory-load-more-personal");
  await app.waitFor("Personal (1)");
  expect(app.shows("id:memory-m2")).toBe(true);
});

test("memory pagination retries a failed page without losing prior rows", async () => {
  const { app, stubs } = await openApp({
    needsSetup: false, extraMemories: knowledgeRows(), failMemoryPage: "false:knowledge:50",
  });
  await app.press("id:memories-btn");
  await app.waitFor(moreKnowledge);
  await app.press(moreKnowledge);
  await app.waitFor("id:memory-load-more-error-knowledge");
  expect(app.shows("id:memory-k0")).toBe(true);
  await app.press(moreKnowledge);
  await app.waitFor("Knowledge (51)");
  expect(app.shows("id:memory-load-more-error-knowledge")).toBe(false);
  expect(stubs.memoryQueries()[6]).toEqual(stubs.memoryQueries()[5]);
});

test("memory pagination ignores a continuation superseded by an inbox refresh", async () => {
  let release!: () => void;
  const delayMemoryPage = new Promise<void>(resolve => { release = resolve; });
  const { app, stubs } = await openApp({ needsSetup: false, extraMemories: knowledgeRows(), delayMemoryPage });
  await app.press("id:memories-btn");
  await app.waitFor(moreKnowledge);
  await app.press(moreKnowledge);
  await app.waitFor("Loading…");
  expect(stubs.memoryQueries().length).toBe(6);
  stubs.reviseMemoryElsewhere("k0", "Fresh fact");
  const refresh = inbox([], 1);
  refresh.data.hints.memory++;
  await app.host.send("inbox", refresh);
  await app.waitFor("Fresh fact");
  expect(stubs.memoryQueries().slice(6).map(q => q.after)).toEqual([null, null, null, null, null]);
  release();
  await app.wait(0);
  expect(app.texts()).toContain("Knowledge (50+)");
  expect(app.shows("id:memory-k50")).toBe(false);
});

test("the memories view adds, edits, forgets and traces memories", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  expect(stubs.getMemoryRequests().length).toBe(0);
  await app.press("id:memories-btn");
  await app.waitFor("id:memory-m3");
  expect(app.texts()).toContain("Lives in Lyon");
  expect(app.texts()).toContain("Allergic to peanuts");
  expect(app.texts()).toContain("Observed");
  expect(app.texts()).toContain("Hand-written");
  expect(app.texts()).toContain("Personal (1)");
  expect(app.texts()).toContain("Knowledge (0)");

  // Add a knowledge memory.
  await app.press("id:memory-add-class-knowledge");
  await app.type("id:memory-add-input", "The Seine is 777 km long");
  await app.press("id:memory-add-btn");
  await app.waitFor("The Seine is 777 km long");
  expect(app.texts()).toContain("Knowledge (1)");
  expect(typeof stubs.getMemoryRequests().find(r => r.method === "POST")?.body.operation).toBe("string");
  expect(stubs.getMemoryRequests().find((r) => r.method === "POST")?.body).toEqual({
    operation: stubs.getMemoryRequests().find(r => r.method === "POST")?.body.operation,
    class: "knowledge",
    scope: "Global",
    text: "The Seine is 777 km long",
  });

  // An edited proposal is confirmed with its original revision.
  await app.press("id:memory-edit-btn-m1");
  await app.clear("id:memory-edit-input-m1");
  await app.type("id:memory-edit-input-m1", "Lives in Paris");
  await app.press("id:memory-save-btn-m1");
  await app.waitFor("Lives in Paris");
  expect(stubs.getMemoryRequests().find((r) => r.method === "confirm")?.body).toEqual({
    text: "Lives in Paris",
    operation: stubs.getMemoryRequests().find(r => r.method === "confirm")?.body.operation,
    expectedRevision: 1,
  });

  await app.waitFor("Confirmed");
  expect(app.texts()).toContain("Review (1)");

  // Sources on demand: an excerpt, or what became of the original.
  await app.press("id:memory-sources-btn-m3");
  await app.waitFor("id:memory-sources-m3");
  expect(app.texts()).toContain("I moved to Lyon last year");
  expect(app.texts()).toContain("Original expired");

  // Forgetting a memory rewritten meanwhile is refused; the fresh list lets it go next time.
  stubs.reviseMemoryElsewhere("m2");
  await app.press("id:memory-forget-btn-m2");
  await app.waitFor("This memory was just changed. The latest version is shown; try again.");
  expect(app.shows("id:memory-m2")).toBe(true);
  await app.press("id:memory-forget-btn-m2");
  await app.waitFor("id:memory-m2", { state: "gone" });
  const forgets = stubs.getMemoryRequests().filter((r) => r.method === "DELETE").map((r) => r.body.expectedRevision);
  expect(forgets).toEqual([3, 4]);

  await app.press("id:memories-back-btn");
  await app.waitFor("id:composer-input");
});

const mergeProposal = () => memory("merge", "personal", "inferred", "Combined fact", 2, ["m1", "m2"]);

test("merge details flag changed members before confirmation", async () => {
  const { app } = await openApp({ needsSetup: false, extraMemories: [mergeProposal()], outdatedMember: "m2" });
  await app.press("id:memories-btn");
  await app.waitFor("Merge");
  expect(app.shows("id:memory-undo-merge-merge")).toBe(false);
  await app.press("id:memory-sources-btn-merge");
  await app.waitFor("Replaces");
  expect(app.texts().filter(text => text === "Changed since proposed").length).toBe(1);
  expect(app.texts().filter(text => text === "Allergic to peanuts").length).toBe(2);
});

test("confirming a merge archives members and undo restores them after a conflict", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, extraMemories: [mergeProposal()] });
  await app.press("id:memories-btn");
  await app.waitFor("Merge");
  await app.press("id:memory-confirm-btn-merge");
  await app.waitFor("Merged");
  expect(app.shows("id:memory-m2")).toBe(false);
  await app.press("id:memory-sources-btn-merge");
  await app.waitFor("Merged from");
  expect(app.texts()).toContain("Lives in Lyon");
  expect(app.texts()).toContain("Allergic to peanuts");
  stubs.reviseMemoryElsewhere("merge");
  await app.press("id:memory-undo-merge-merge");
  await app.waitFor("This memory was just changed. The latest version is shown; try again.");
  expect(app.shows("id:memory-sources-merge")).toBe(false);
  await app.press("id:memory-undo-merge-merge");
  await app.waitFor("id:memory-m2");
  expect(app.shows("id:memory-m1")).toBe(true);
  expect(app.shows("id:memory-merge")).toBe(false);
  const undo = stubs.getMemoryRequests().filter(r => r.method === "undo");
  expect(undo.map(r => r.body.expectedRevision)).toEqual([3, 4]);
  expect(typeof undo[1].body.operation).toBe("string");
});

test("review confirms unchanged text, edits an owner fact and forgets another proposal", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.press("id:memories-btn");
  await app.waitFor("Review (2)");
  expect(app.texts()).toContain("Inferred");
  expect(app.texts()).toContain("Feedback (0)");
  expect(app.texts()).toContain("Project (0)");
  expect(app.shows("id:memory-confirm-btn-m2")).toBe(false);
  await app.press("id:memory-confirm-btn-m3");
  await app.waitFor("Confirmed");
  const confirmation = stubs.getMemoryRequests().find(r => r.method === "confirm");
  expect(confirmation?.id).toBe("m3");
  expect(confirmation?.body).toEqual({ operation: confirmation?.body.operation, expectedRevision: 1 });
  expect(app.texts()).toContain("Knowledge (1)");
  await app.press("id:memory-edit-btn-m2");
  await app.clear("id:memory-edit-input-m2");
  await app.type("id:memory-edit-input-m2", "Avoid peanuts");
  await app.press("id:memory-save-btn-m2");
  await app.waitFor("Avoid peanuts");
  expect(stubs.getMemoryRequests().find(r => r.method === "PATCH")?.body.expectedRevision).toBe(3);
  await app.press("id:memory-forget-btn-m1");
  await app.waitFor("Nothing to review.");
  expect(app.shows("id:memory-m1")).toBe(false);
  expect(stubs.getMemoryRequests().find(r => r.method === "DELETE")?.body.expectedRevision).toBe(1);
});

test("a memory refresh during an edit cannot advance the revision of the draft", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.press("id:memories-btn");
  await app.waitFor("id:memory-edit-btn-m1");
  await app.press("id:memory-edit-btn-m1");
  await app.clear("id:memory-edit-input-m1");
  await app.type("id:memory-edit-input-m1", "My draft");
  stubs.reviseMemoryElsewhere("m1", "Remote edit");
  const refresh = inbox([], 1);
  refresh.data.hints.memory++;
  await app.host.send("inbox", refresh);
  await app.waitFor("This memory changed while you were editing. The latest text is “Remote edit”. Cancel to reopen it.");
  await app.press("id:memory-save-btn-m1");
  await app.waitFor("This memory was just changed. The latest version is shown; try again.");
  const patch = stubs.getMemoryRequests().find(r => r.method === "confirm");
  expect(patch?.body.expectedRevision).toBe(1);
  expect(patch?.body.text).toBe("My draft");
  await app.press("id:memory-cancel-btn-m1");
  await app.waitFor("Remote edit");
});

test("the memories view says when distillation is not running", async () => {
  const active = await openApp({ needsSetup: false });
  await active.app.press("id:memories-btn");
  await active.app.waitFor("id:memory-m3");
  expect(active.app.shows("id:memories-distillation-notice")).toBe(false);

  expect(active.app.shows("id:memories-distillation-failure")).toBe(false);

  const unrouted = await openApp({ needsSetup: false, distillation: "unrouted" });
  await unrouted.app.press("id:memories-btn");
  await unrouted.app.waitFor("id:memories-distillation-notice");
  expect(unrouted.app.shows("id:memories-distillation-failure")).toBe(false);
  expect(unrouted.app.texts().some((text) => text.includes("llm.memoryInference.trustedOwners"))).toBe(true);

  const disabled = await openApp({ needsSetup: false, distillation: "disabled", locale: "zh-CN" });
  await disabled.app.press("id:memories-btn");
  await disabled.app.waitFor("id:memories-distillation-notice");
  expect(disabled.app.texts().some((text) => text.startsWith("记忆提炼已关闭"))).toBe(true);
});

test("dismissing a distillation failure lasts through navigation until a new streak", async () => {
  const lastSuccessMs = new Date(2026, 11, 3, 9, 5).getTime();
  const failure = { sinceMs: lastSuccessMs + 60_000, kind: "service" as const, sessions: 2, nextRetryMs: lastSuccessMs + 120_000 };
  const opts: StubOptions = { needsSetup: false, distillation: { active: { lastSuccessMs, failure } } };
  const { app, stubs } = await openApp(opts);
  const banner = "id:memories-distillation-failure";
  expect(app.shows(banner)).toBe(false);
  await app.press("id:memories-btn");
  await app.waitFor(banner);
  expect(app.texts()).toContain("Memory distillation is failing");
  expect(app.texts()).toContain("The memory model service is temporarily unavailable.");
  expect(app.texts()).toContain("Conversations waiting: 2");
  expect(app.texts()).toContain("Next try: Dec 3, 2026, 9:07 AM");
  expect(app.texts()).toContain("Last distilled: Dec 3, 2026, 9:05 AM");
  await app.press("id:memories-distillation-dismiss");
  await app.waitFor(banner, { state: "gone" });

  await app.press("id:memories-back-btn");
  await app.waitFor("id:memories-view", { state: "gone" });
  stubs.reviseMemoryElsewhere("m1", "Still deferred");
  await app.press("id:memories-btn");
  await app.waitFor("Still deferred");
  expect(app.shows(banner)).toBe(false);

  opts.distillation = { active: { lastSuccessMs: failure.nextRetryMs, failure: null } };
  stubs.reviseMemoryElsewhere("m1", "Recovered");
  const recovery = inbox([], 1);
  recovery.data.hints.memory++;
  await app.host.send("inbox", recovery);
  await app.waitFor("Recovered");
  expect(app.shows(banner)).toBe(false);

  opts.distillation = { active: {
    lastSuccessMs: failure.nextRetryMs,
    failure: { ...failure, sinceMs: failure.nextRetryMs + 1, nextRetryMs: failure.nextRetryMs + 60_000 },
  } };
  const retry = inbox([], 2);
  retry.data.hints.memory += 2;
  await app.host.send("inbox", retry);
  await app.waitFor(banner);
  expect(app.texts()).toContain("Last distilled: Dec 3, 2026, 9:07 AM");
});

test("a session listing failure in Chinese omits unknown counts and success times", async () => {
  const { app } = await openApp({
    needsSetup: false,
    locale: "zh-CN",
    distillation: { active: {
      lastSuccessMs: null,
      failure: { sinceMs: 100, kind: "storage", sessions: 0, nextRetryMs: 60_100 },
    } },
  });
  await app.press("id:memories-btn");
  await app.waitFor("id:memories-distillation-failure");
  expect(app.texts()).toContain("记忆提炼暂时失败");
  expect(app.texts()).toContain("无法读取或保存用于提炼的会话状态。");
  expect(app.texts().some(text => text.startsWith("等待提炼的会话") || text.startsWith("上次成功提炼"))).toBe(false);
});

test("clearing the distilled memories asks first and keeps the hand-written ones", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  await app.press("id:memories-btn");
  await app.waitFor("id:memory-m3");
  await app.press("id:memories-clear-btn");
  await app.waitFor("Clear all suggestions? Confirmed and hand-written memories stay.");
  expect(stubs.getMemoryRequests().some((r) => r.method === "clear")).toBe(false);

  await app.press("id:memories-clear-confirm-btn");
  await app.waitFor("Suggestions cleared: 2.");
  expect(app.shows("id:memory-m1")).toBe(false);
  expect(app.shows("id:memory-m3")).toBe(false);
  expect(app.texts()).toContain("Allergic to peanuts");
});

test("on a Chinese system the desktop is in Chinese: sidebar, settings, memories and purge", async () => {
  const { app } = await openApp({ needsSetup: false, locale: "zh-CN" });
  await app.waitFor("id:new-chat-btn");
  for (const text of ["项目", "新建项目", "对话", "新建对话", "记忆", "设置", "MiuMiu 能帮你做什么？"]) {
    expect(app.texts()).toContain(text);
  }
  expect(app.texts()).not.toContain("New Project");

  await app.press("id:settings-btn");
  await app.waitFor("外观");
  for (const text of ["语言", "跟随系统", "中文", "English", "保存设置", "返回聊天"]) {
    expect(app.texts()).toContain(text);
  }

  await app.press("id:settings-back-btn");
  await app.press("id:memories-btn");
  await app.waitFor("id:memory-m3");
  expect(app.texts()).toContain("待复核（2）");
  expect(app.texts()).toContain("观察所得");
  expect(app.texts()).toContain("手写一条");

  await app.press("id:memories-back-btn");
  await app.press("id:purge-session-btn");
  await app.waitFor("id:purge-dialog");
  expect(app.texts()).toContain("清除会话「New Chat」");
  expect(app.texts()).toContain("将失效的记忆（1）");
});

test("the language setting overrides the system's, switches in place and is saved", async () => {
  const { stubs, app } = await openApp({ needsSetup: false, language: "zh" });
  await app.waitFor("新建对话");
  expect(app.texts()).not.toContain("New Project");

  await app.press("id:settings-btn");
  await app.waitFor("id:language-en");
  await app.press("id:language-en");
  await app.waitFor("Language");
  expect(app.texts()).toContain("Appearance");
  expect(app.texts()).not.toContain("外观");

  await app.press("id:language-zh");
  await app.waitFor("外观");
  await app.press("id:language-system");
  await app.waitFor("Appearance");
  expect(stubs.getSettingsUpdates().map((u) => u.language)).toEqual(["en", "zh", "system"]);

  // Saving the settings page keeps the language it shows.
  await app.press("id:save-settings-btn");
  await app.waitFor("Settings saved.");
  expect(stubs.getSettingsUpdates().at(-1)?.language).toBe("system");
});

test("a language chosen in English stays English on a Chinese system", async () => {
  const { app } = await openApp({ needsSetup: false, language: "en", locale: "zh-CN" });
  await app.waitFor("id:new-chat-btn");
  expect(app.texts()).toContain("New Chat");
  expect(app.texts()).toContain("Settings");
  expect(app.texts()).not.toContain("设置");
});

test("completed background chats at bootstrap start quiet", async () => {
  const past = session("past", "Previous chat");
  past.lastTurn = 4;
  past.state = { ended: "completed" };
  const { app } = await openApp({ needsSetup: false, extraSessions: [past] });
  await app.waitFor("id:session-row-past");
  expect(app.shows("id:sidebar-attention")).toBe(false);
  expect(app.shows("id:session-status-past")).toBe(false);
});

test("a background reply stays new until selected from the sidebar", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, extraSessions: [otherChat] });
  await app.waitFor("id:composer-input");
  await app.type("id:composer-input", "Write a note");
  await app.press("id:send-btn");
  stubs.first.lastTurn = 1;
  stubs.first.state = "running";
  await app.host.send("inbox", inbox([], 1, 2));
  await app.waitFor("id:sidebar-attention-working");
  await app.press("id:session-row-sess-2");
  stubs.first.state = { ended: "completed" };
  await app.host.send("inbox", inbox([], 2, 3));
  await app.waitFor("id:sidebar-attention-finishedUnseen");
  expect(app.shows("id:session-status-sess-1")).toBe(true);
  expect(app.texts()).toContain("New");
  await app.press("id:sidebar-attention-row-sess-1");
  await app.waitFor("id:sidebar-attention", { state: "gone" });
  expect(app.shows("id:session-status-sess-1")).toBe(false);
  expect(stubs.getLoadedSessions().at(-1)).toBe("sess-1");
});

test("visible results are read immediately and returning from Settings acknowledges the latest turn", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.waitFor("id:composer-input");
  stubs.first.lastTurn = 1;
  stubs.first.state = "running";
  await app.host.send("inbox", inbox([], 1, 2));
  await app.waitFor("id:session-status-sess-1");
  stubs.first.state = { ended: "completed" };
  await app.host.send("inbox", inbox([], 2, 3));
  await app.waitFor("id:sidebar-attention-working", { state: "gone" });
  expect(app.shows("id:session-status-sess-1")).toBe(false);
  await app.press("id:settings-btn");
  await app.waitFor("id:settings-back-btn");
  stubs.first.lastTurn = 2;
  stubs.first.title = "Finished during Settings";
  await app.host.send("inbox", inbox([], 3, 4));
  await app.press("id:settings-back-btn");
  await app.waitFor("Finished during Settings");
  expect(app.shows("id:session-status-sess-1")).toBe(false);
  expect(app.shows("id:sidebar-attention")).toBe(false);
});

test("jumping to another session's inbox request from Settings keeps the previous session unseen", async () => {
  const waiting = session("sess-wait", "Waiting");
  const { app, stubs } = await openApp({
    needsSetup: false,
    extraSessions: [waiting],
    approvals: [commandRequest("ccccccccccc4", "sess-wait", "shell · ls")],
  });
  await app.waitFor("id:settings-btn");
  await app.press("id:settings-btn");
  await app.waitFor("id:settings-back-btn");
  stubs.first.lastTurn = 2;
  stubs.first.state = { ended: "completed" };
  await app.host.send("inbox", inbox([commandRequest("ccccccccccc4", "sess-wait", "shell · ls")], 1, 2));
  await app.press("id:attention-inbox");
  await app.waitFor("id:approval-card-ccccccccccc4");
  expect(app.shows("id:sidebar-attention-row-sess-1")).toBe(true);
  expect(app.shows("id:session-status-sess-1")).toBe(true);
});

test("a collapsed project's gate keeps its project and Chinese attention heading", async () => {
  const chat = session("project-chat", "Packing");
  chat.head.projectId = "trip";
  const { app } = await openApp({
    needsSetup: false, locale: "zh-CN", extraSessions: [chat],
    projects: [{ id: "trip", name: "Kyoto", revision: 1, createdAtTs: 1, updatedAtTs: 1 }],
    approvals: [commandRequest("ccccccccccc3", "project-chat", "shell · cargo test")],
  });
  await app.waitFor("id:session-row-project-chat");
  await app.press("id:project-toggle-trip");
  await app.waitFor("id:session-row-project-chat", { state: "gone" });
  expect(app.shows("id:sidebar-attention-needsOwner")).toBe(true);
  expect(app.texts()).toContain("等你处理");
  expect(app.shows("id:sidebar-attention-project-project-chat")).toBe(true);
  expect(app.shows("id:sidebar-attention-pending-project-chat")).toBe(true);
  await app.press("id:sidebar-attention-row-project-chat");
  await app.waitFor("id:approval-card-ccccccccccc3");
});

test("host approvals reach the waiting chat from Settings with the sidebar hidden", async () => {
  const { app } = await openApp({
    needsSetup: false,
    extraSessions: [otherChat],
    approvals: [commandRequest("ccccccccccc3", "sess-2", "shell · cargo test")],
  });
  await app.waitFor("id:attention-inbox");
  await app.press("id:sidebar-collapse-btn");
  await app.press("id:settings-btn");
  await app.waitFor("id:settings-back-btn");
  expect(app.shows("id:composer-input")).toBe(false);
  expect(app.texts()).toContain("Inbox 1");
  await app.press("id:attention-inbox");
  await app.waitFor("id:approval-card-ccccccccccc3");
  expect(app.shows("id:settings-back-btn")).toBe(false);
  await app.press("id:approval-decline-ccccccccccc3");
  await app.host.send("inbox", inbox([{ ...commandRequest("ccccccccccc3", "sess-1", ""), closed: true }], 1));
  await app.waitFor("id:attention-inbox", { state: "gone" });
  await app.press("id:reset-layout-btn");
  await app.waitFor("id:sidebar-collapse-btn");
});

test("session watch replaces previews and a stale cursor snapshot replaces history", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.waitFor("id:composer-input");
  await app.type("id:composer-input", "Write a note");
  await app.press("id:send-btn");
  expect(stubs.getSentMessages()[0].whenBusy).toBe("queue");
  stubs.first.state = "running";
  await app.host.send("inbox", inbox([], 1, 2));
  await app.waitFor("id:stop-btn");
  await app.host.send("watch-sess-1", fixture.snapshot);
  await app.waitFor("Write a note");
  const preview = (text: string) => ({
    ...fixture.snapshot, previous: 3, data: { head: null, entries: [], draft: { turn: 1, text } },
  });
  await app.host.send("watch-sess-1", preview("First preview"));
  await app.waitFor("First preview");
  await app.host.send("watch-sess-1", preview("Replaced preview"));
  await app.waitFor("Replaced preview");
  expect(app.shows("First preview")).toBe(false);
  await app.press("id:stop-btn");
  expect(stubs.stopped).toEqual(["sess-1"]);
  await app.host.send("watch-sess-1", fixture.delta);
  await app.waitFor("Done");
  expect(app.shows("Replaced preview")).toBe(false);
  await app.host.send("watch-sess-1", { ...fixture.snapshot, era: "new-store" });
  await app.waitFor("Done", { state: "gone" });
  expect(app.texts().filter(text => text === "Write a note")).toEqual(["Write a note"]);
});

function findView(nodes: LayoutTreeNode[], id: string): LayoutTreeNode | undefined {
  for (const node of nodes) {
    if (node.testID === id) return node;
    const found = findView(node.children, id);
    if (found) return found;
  }
}

test("a purged source leaves a root branch with no navigation", async () => {
  const branch = session("br", "Branch");
  branch.head.forkedFrom = { session: "gone", at: 1 };
  const { app } = await openApp({ needsSetup: false, extraSessions: [branch] });
  await app.press("id:session-row-br");
  await app.waitFor("Branched from an earlier chat");
  expect(app.shows("id:session-branch-br")).toBe(false);
  expect(app.shows("id:branch-origin-open")).toBe(false);
});

test("a running source stays flat in Attention while the branch reports its status", async () => {
  const source = session("src", "Original");
  source.head.forkedFrom = { session: "sess-1", at: 1 };
  source.state = "running";
  const branch = session("br", "Branch");
  branch.head.forkedFrom = { session: "src", at: 1 };
  const { app } = await openApp({ needsSetup: false, extraSessions: [source, branch] });
  await app.press("id:session-row-br");
  await app.waitFor("id:branch-origin-running");
  await app.waitFor("id:sidebar-attention-row-src");
  expect(app.shows("id:session-branch-src")).toBe(true);
  const attention = findView(app.layoutTree(), "sidebar-attention-row-src")!;
  expect(findView(attention.children, "session-branch-src")).toBe(undefined);
});

test("branch origin follows the Chinese locale", async () => {
  const branch = session("br", "Branch");
  branch.head.forkedFrom = { session: "sess-1", at: 1 };
  const { app } = await openApp({ needsSetup: false, locale: "zh-CN", extraSessions: [branch] });
  await app.press("id:session-row-br");
  await app.waitFor("从「New Chat」创建的分支");
  await app.waitFor("打开原对话");
});

test("fork and edit use closed entry sequences and never truncate the original", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.host.send("watch-sess-1", fixture.snapshot);
  await app.host.send("watch-sess-1", fixture.delta);
  await app.waitFor("id:fork-turn-1");
  await app.press("id:fork-turn-1");
  await app.waitFor("id:session-row-fork-1");
  expect(stubs.opened[0]).toEqual({ fork: { session: "sess-1", at: 8 } });
  await app.waitFor("id:session-branch-fork-1");
  const guide = findView(app.layoutTree(), "session-branch-fork-1")!;
  expect(guide.frame.width).toBe(2);
  expect(guide.frame.height > 0).toBe(true);
  expect(app.shows("id:session-branch-sess-1")).toBe(false);
  await app.waitFor("id:branch-origin-title");
  await app.waitFor("Branched from New Chat");
  for (const kind of ["agent", "model", "effort", "mode"]) {
    expect(app.shows(`id:branch-origin-change-${kind}`)).toBe(false);
  }
  await app.press("id:branch-origin-open");
  await app.waitFor("id:branch-origin-banner", { state: "gone" });
  await app.host.send("watch-sess-1", fixture.snapshot);
  await app.host.send("watch-sess-1", fixture.delta);
  await app.press("id:edit-turn-1");
  await app.clear("id:edit-turn-input");
  await app.type("id:edit-turn-input", "Different note");
  await app.press("id:edit-resubmit-btn");
  await app.waitFor("id:session-row-fork-2");
  expect(stubs.opened[1]).toEqual({ fork: { session: "sess-1", at: 0 } });
  expect(stubs.getSentMessages()[0].sessionId).toBe("fork-2");
});

test("one-time commands show the external request and only offer a single acceptance", async () => {
  const gate = commandRequest("run", "sess-1", "Preview", {
    kind: "command", action: "Run tests", body: { kind: "command", text: "cargo test" },
    paths: ["/work", "/other"], reason: "agentRequest",
  }, false);
  const { app } = await openApp({ needsSetup: false, approvals: [gate] });
  await app.waitFor("id:approval-card-run");
  for (const part of ["risk", "action", "target", "reason", "accept", "decline", "cancel", "declineWithReason"]) {
    expect(app.shows(`id:approval-${part}-run`)).toBe(true);
  }
  expect(app.shows("id:approval-acceptForSession-run")).toBe(false);
  expect(app.texts()).toContain("Command");
  expect(app.texts()).toContain("Run tests");
  expect(app.texts()).toContain("cargo test\n/work\n/other");
  expect(app.texts()).toContain("Requested by the external agent. Applies to this action only.");
});

test("structured file changes localize the policy and preserve the input", async () => {
  const gate = commandRequest("file", "sess-1", "Preview", {
    kind: "fileChange", action: "write_file", body: { kind: "input", text: '{"path":"note.txt"}' },
    paths: [], reason: "policy",
  });
  const { app } = await openApp({ needsSetup: false, approvals: [gate], locale: "zh-CN" });
  await app.waitFor("id:approval-acceptForSession-file");
  expect(app.texts()).toContain("文件变更");
  expect(app.texts()).toContain("write_file");
  expect(app.texts()).toContain('{"path":"note.txt"}');
  expect(app.texts()).toContain("当前会话模式需要你批准此操作。");
});

test("legacy and targetless approvals retain their descriptions and grant scopes", async () => {
  const { app } = await openApp({ needsSetup: false, approvals: [
    commandRequest("legacy", "sess-1", "Old action", null, false),
    commandRequest("retry", "sess-1", "Retry action", {
      kind: "permission", action: "prompt", body: null, paths: [], reason: "reapproval",
    }),
  ] });
  await app.waitFor("id:approval-target-retry");
  expect(app.texts()).toContain("Old action");
  expect(app.texts()).toContain("Applies to this action only.");
  expect(app.shows("id:approval-risk-legacy")).toBe(false);
  expect(app.shows("id:approval-acceptForSession-legacy")).toBe(false);
  expect(app.texts()).toContain("Retry action");
  expect(app.texts()).toContain("Re-approval required after an unconfirmed change.");
});

test("declining with a reason requires text and submits the trimmed correction", async () => {
  const request = { ...commandRequest("why", "sess-1", "Write note.txt"), revision: 7 };
  const { app, stubs } = await openApp({ needsSetup: false, approvals: [request] });
  await app.waitFor("Decline with reason…");
  await app.press("id:approval-declineWithReason-why");
  await app.waitFor("id:decline-reason-why");
  expect(app.enabled("id:decline-reason-send-why")).toBe(false);
  await app.type("id:decline-reason-why", "   ");
  expect(app.enabled("id:decline-reason-send-why")).toBe(false);
  await app.press("id:decline-reason-back-why");
  await app.waitFor("id:approval-decline-why");
  expect(stubs.answers).toEqual([]);
  await app.press("id:approval-declineWithReason-why");
  await app.type("id:decline-reason-why", "  Read only  ");
  await app.press("id:decline-reason-send-why");
  expect(stubs.answers).toEqual([
    { id: "why", kind: "answer", revision: 7, answer: { declineWithReason: "Read only" } },
  ]);
});

test("approval reasons use the Chinese labels", async () => {
  const { app } = await openApp({
    needsSetup: false, locale: "zh-CN", approvals: [commandRequest("why", "sess-1", "Write note.txt")],
  });
  await app.waitFor("拒绝并说明…");
  await app.press("id:approval-declineWithReason-why");
  await app.waitFor("返回");
  expect(app.shows("拒绝")).toBe(true);
});

test("a lost inbox CAS resubscribes and never retries a different revision", async () => {
  const request = { ...commandRequest("old", "sess-1", "Write note.txt"), revision: 9 };
  const { app, stubs } = await openApp({ needsSetup: false, approvals: [request], gateConflict: true });
  await app.waitFor("id:approval-accept-old");
  await app.press("id:approval-accept-old");
  await app.waitFor("Another request");
  expect(stubs.inboxReads()).toBe(2);
  expect(stubs.answers).toEqual([{ id: "old", kind: "answer", revision: 9, answer: "accept" }]);
  expect(app.shows("id:approval-card-old")).toBe(false);
});

test("question and effect gates share the root inbox and clear evidence by gate", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  const question = { ...commandRequest("q", "sess-1", ""), ask: { kind: "question", text: "Which file?" } };
  const effect = { ...commandRequest("e", "sess-1", ""), session: "child", ask: { kind: "confirmEffect", claim: "notes", call: "c" } };
  await app.host.send("inbox", inbox([question, effect], 1));
  await app.waitFor("Delegated session child");
  await app.type("id:question-q", "notes");
  await app.press("id:reply-q");
  expect(app.enabled("id:reconcile-absent-e")).toBe(false);
  await app.type("id:reconcile-evidence-e", "File missing");
  await app.press("id:reconcile-absent-e");
  expect(stubs.answers).toEqual([
    { id: "q", kind: "answer", answer: { text: "notes" }, revision: 1 },
    { id: "e", kind: "resolve", evidence: "File missing", resolution: "absent" },
  ]);
  await app.host.send("inbox", inbox([{ ...effect, id: "other" }]));
  await app.waitFor("id:reconcile-card-other");
  expect(app.enabled("id:reconcile-absent-other")).toBe(false);
  expect(app.shows("Which file?")).toBe(false);
});

test("a mode edit stays in the chat and an agent selection starts a branch", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.press("id:mode-picker-btn");
  await app.press("id:mode-plan-toggle");
  await app.waitFor("Plan · Approval required");
  expect(stubs.modes).toEqual([{ interaction: "plan" }]);
  await app.press("id:mode-picker-btn");
  await app.press("id:harness-picker-btn");
  await app.waitFor("id:harness-option-reviewer");
  await app.press("id:harness-option-reviewer");
  await app.waitFor("id:model-picker-btn", { state: "gone" });
  await app.waitFor("id:session-row-fork-1");
  expect(stubs.opened[0]).toEqual({
    fork: { session: "sess-1", at: null },
    options: {
      projectId: null, agent: { kind: "external", profile: "reviewer" },
      mode: { runtime: "approval-required", interaction: "plan" },
    },
  });
});

test("the mode reply supplies the branch permissions even if the displayed interaction is stale", async () => {
  const { app, stubs } = await openApp({
    needsSetup: false, branchMode: { runtime: "full-access", interaction: "plan" },
  });
  await app.host.send("watch-sess-1", fixture.snapshot);
  await app.host.send("watch-sess-1", fixture.delta);
  await app.waitFor("id:fork-turn-1");
  await app.press("id:mode-picker-btn");
  await app.press("id:mode-option-full-access");
  await app.waitFor("id:session-row-fork-1");
  expect(stubs.modes).toEqual([{ runtime: "full-access" }]);
  expect(stubs.opened).toEqual([{
    fork: { session: "sess-1", at: null },
    options: { projectId: null, agent: { kind: "builtin" }, mode: { runtime: "full-access", interaction: "plan" } },
  }]);
});

test("the server selects the cut when the last closed turn is outside the page", async () => {
  const { app, stubs } = await openApp({
    needsSetup: false, branchMode: { runtime: "full-access", interaction: "default" },
  });
  await app.host.send("watch-sess-1", {
    ...fixture.snapshot,
    data: {
      ...fixture.snapshot.data,
      entries: [{ ...fixture.snapshot.data.entries[0], seq: 140, turn: 5 }],
    },
  });
  await app.waitFor("id:load-older");
  await app.press("id:mode-picker-btn");
  await app.press("id:mode-option-full-access");
  await app.waitFor("id:session-row-fork-1");
  expect(stubs.opened).toEqual([{
    fork: { session: "sess-1", at: null },
    options: { projectId: null, agent: { kind: "builtin" }, mode: { runtime: "full-access", interaction: "default" } },
  }]);
});

test("switching models preserves the effective permissions of the selected chat", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.press("id:mode-picker-btn");
  await app.press("id:mode-plan-toggle");
  await app.waitFor("Plan · Approval required");
  await app.press("id:mode-picker-btn");
  await app.press("id:model-picker-btn");
  await app.press("id:model-option-gpt-4.1");
  await app.waitFor("id:session-row-fork-1");
  expect(stubs.opened).toEqual([{
    fork: { session: "sess-1", at: null },
    options: { projectId: null, agent: { kind: "pinned", model: "gpt-4.1", reasoningEffort: null }, mode: { runtime: "approval-required", interaction: "plan" } },
  }]);
});

test("withdraw uses a queued receipt from another client", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, pending: ["remote-id"] });
  await app.waitFor("id:queued-input-withdraw");
  await app.press("id:queued-input-withdraw");
  await app.waitFor("id:queued-input", { state: "gone" });
  expect(stubs.withdrawals).toEqual(["remote-id"]);
});

test("withdrawing a local submission keeps text written since", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, queueInput: true });
  await app.type("id:composer-input", "Later");
  await app.press("id:send-btn");
  await app.waitFor("id:queued-input-withdraw");
  await app.type("id:composer-input", "Draft");
  await app.press("id:queued-input-withdraw");
  await app.waitFor("Draft\n\nLater");
  expect(stubs.withdrawals).toEqual([stubs.getSentMessages()[0].receiptId]);
});

test("purge requires a fresh confirmation after a digest conflict", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, changedPurge: true });
  await app.press("id:purge-session-btn");
  await app.press("id:purge-confirm-btn");
  await app.waitFor("id:purge-notice");
  expect(stubs.getPurgeDigests()).toEqual(["digest-1"]);
  await app.press("id:purge-confirm-btn");
  await app.waitFor("id:session-row-sess-2");
  expect(stubs.getPurgeDigests()).toEqual(["digest-1", "digest-2"]);
});

test("the command palette runs a command and clears custom shortcuts through settings", async () => {
  const { app, stubs } = await openApp({
    needsSetup: false,
    keymap: [{ bindings: { "mod+j": "miumiu::OpenPalette" } }],
  });
  await app.waitFor("id:sidebar-collapse-btn");
  await app.keyboard.press("mod+k");
  await app.waitFor("id:command-palette");
  await app.keyboard.press("enter");
  await app.waitFor("id:sidebar-expand-btn");
  await app.keyboard.press("mod+j");
  await app.waitFor("id:command-palette");
  await app.press("Clear custom shortcuts");
  expect(stubs.getSettingsUpdates()).toEqual([{ keymap: null }]);
  await app.keyboard.press("mod+j");
  expect(app.shows("id:command-palette")).toBe(false);
});

test("a rejected overlay leaves default shortcuts available", async () => {
  const { app } = await openApp({
    needsSetup: false,
    keymap: [{ bindings: { "mod+k": null, "bad+unknown": "miumiu::Stop" } }],
  });
  await app.waitFor("Invalid custom shortcuts. Using default shortcuts.");
  await app.keyboard.press("mod+k");
  await app.waitFor("id:command-palette");
});

test("reset overrides a null binding, drops user shortcuts and preserves a waiting decision", async () => {
  const deletes: string[] = [];
  const { app, stubs } = await openApp({
    needsSetup: false,
    layoutRequest(method, path) {
      if (method === "GET") throw new Error(JSON.stringify({ message: "absent", code: "NotFound" }));
      if (method === "DELETE") deletes.push(path);
      return JSON.stringify({ revision: method === "PUT" ? 1 : 2 });
    },
    approvals: [commandRequest("aaaaaaaaaaa1", "sess-1", "shell · cargo test")],
    keymap: [{ bindings: {
      "mod+shift+0": null, "mod+k": null, "mod+j": "miumiu::OpenMemories",
    } }],
  });
  await app.waitFor("id:attention-inbox");
  await app.keyboard.press("mod+k");
  expect(app.shows("id:command-palette")).toBe(false);
  await app.keyboard.press("mod+j");
  await app.waitFor("id:memories-back-btn");
  expect(app.shows("id:composer-input")).toBe(false);
  expect(app.shows("id:attention-inbox")).toBe(true);
  await app.wait(600);
  await app.keyboard.press("mod+shift+0");
  await app.waitFor("id:composer-input");
  expect(deletes).toEqual(["1"]);
  await app.keyboard.press("mod+j");
  expect(app.shows("id:memories-back-btn")).toBe(false);
  await app.keyboard.press("mod+k");
  await app.waitFor("id:command-palette");
  await app.keyboard.press("escape");
  expect(stubs.getSettingsUpdates()).toEqual([]);
  await app.press("id:memories-btn");
  await app.waitFor("id:memories-back-btn");
  await app.press("id:attention-inbox");
  await app.waitFor("id:approval-card-aaaaaaaaaaa1");
  await app.press("id:approval-accept-aaaaaaaaaaa1");
  await app.host.send("inbox", inbox([{ ...commandRequest("aaaaaaaaaaa1", "sess-1", ""), closed: true }], 1));
  await app.waitFor("id:attention-inbox", { state: "gone" });
  expect(stubs.answers).toEqual([{ id: "aaaaaaaaaaa1", ...fixture.answer }]);
});

test("the approval strip selects chat behind the memories tab", async () => {
  const { app } = await openApp({
    needsSetup: false,
    approvals: [commandRequest("aaaaaaaaaaa1", "sess-1", "shell · cargo test")],
  });
  await app.waitFor("id:attention-inbox");
  await app.press("id:memories-btn");
  await app.waitFor("id:memories-back-btn");
  expect(app.shows("id:composer-input")).toBe(false);
  await app.press("id:attention-inbox");
  await app.waitFor("id:approval-card-aaaaaaaaaaa1");
  await app.press("id:tab-memories");
  await app.waitFor("id:memories-back-btn");
});

test("an absent layout stays unwritten, restart restores the edit, and conflict adopts the server", async () => {
  let record: Record<string, unknown> | null = null;
  const reviseElsewhere = () => { record = { ...record, revision: 2 }; };
  const requests: string[] = [];
  const opts: StubOptions = {
    needsSetup: false,
    layoutRequest(method, path, body) {
      requests.push(method);
      if (method === "GET") {
        if (!record) throw new Error(JSON.stringify({ message: "absent", code: "NotFound" }));
        return JSON.stringify(record);
      }
      if (method === "DELETE") {
        expect(path).toBe("2");
        record = null;
        return JSON.stringify({ revision: 3 });
      }
      if (body.expectedRevision !== (record?.revision ?? 0)) throw new Error(JSON.stringify({ message: "stale", code: "Conflict" }));
      expect(body.format).toBe("miumiu.desktop.layout.v1");
      record = { format: body.format, value: body.value, revision: 1 };
      return JSON.stringify({ revision: 1 });
    },
  };
  const first = await openApp(opts);
  await first.app.waitFor("id:sidebar-collapse-btn");
  await first.app.wait(600);
  expect(requests).toEqual(["GET"]);
  await first.app.press("id:sidebar-collapse-btn");
  await first.app.wait(450);
  expect(requests).toEqual(["GET"]);
  await first.app.wait(100);
  expect(requests).toEqual(["GET", "PUT"]);

  const { app } = await openApp(opts);
  await app.waitFor("id:sidebar-expand-btn");
  await app.wait(600);
  expect(requests).toEqual(["GET", "PUT", "GET"]);
  reviseElsewhere();
  await app.press("id:sidebar-expand-btn");
  await app.waitFor("id:sidebar-collapse-btn");
  await app.wait(600);
  await app.waitFor("id:sidebar-expand-btn");
  await app.wait(600);
  expect(requests).toEqual(["GET", "PUT", "GET", "PUT", "GET"]);
  await app.press("id:reset-layout-btn");
  await app.waitFor("id:sidebar-collapse-btn");
  expect(requests.at(-1)).toBe("DELETE");
  expect(record).toBe(null);
});

test("failed reads inhibit writes and a future format waits for an edit", async () => {
  for (const failed of [true, false]) {
    const requests: string[] = [];
    const { app } = await openApp({
      needsSetup: false,
      layoutRequest(method, _path, body) {
        requests.push(method);
        if (failed) throw new Error(JSON.stringify({ message: "offline", code: "Unavailable" }));
        if (method === "GET") return JSON.stringify({ revision: 9, format: "future", value: {} });
        expect(body.expectedRevision).toBe(9);
        return JSON.stringify({ revision: 10 });
      },
    });
    await app.waitFor("id:sidebar-collapse-btn");
    await app.wait(600);
    expect(requests).toEqual(["GET"]);
    await app.press("id:sidebar-collapse-btn");
    await app.wait(600);
    expect(requests).toEqual(failed ? ["GET"] : ["GET", "PUT"]);
  }
});

test("a failed picker shows a localized message without the selected path", async () => {
  const { app } = await openApp({ needsSetup: false, language: "zh" });
  await app.press("id:attach-btn");
  await app.waitFor("无法添加附件。请检查文件是否可读，并确保图片总大小不超过 15.875 MiB。");
  expect(app.texts().some(text => text.includes("private.png"))).toBe(false);
});

test("recovery waits for explicit confirmation before returning to setup", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, recovery: true, locale: "zh-CN" });
  await app.waitFor("当前版本无法打开已保存的数据");
  await app.press("id:reset-state-btn");
  await app.press("id:cancel-reset-btn");
  expect(stubs.lifecycle).toEqual([]);
  await app.press("id:reset-state-btn");
  await app.press("id:confirm-reset-btn");
  await app.waitFor("id:onboarding-submit-btn");
  expect(stubs.lifecycle).toEqual(["reset"]);
});

test("a busy data folder shows localized guidance on startup", async () => {
  const { app } = await openApp({ needsSetup: false, busy: true, locale: "zh-CN" });
  await app.waitFor("id:restart-core-btn");
  expect(app.texts().join(" ")).toContain("另一个 MiuMiu 实例正在使用此数据目录。请退出该实例后再重启服务。");
});

test("a failed core stays down until restart and ignores late failures", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.waitFor("id:new-chat-btn");
  const failure = { phase: "failed", generation: 1, failureKind: "exit", reason: "exit status 1", logPath: "/fixture/run/daemon.log" };
  await app.host.send("core", failure);
  await app.waitFor("id:restart-core-btn");
  expect(app.texts().join(" ")).toContain(failure.reason);
  expect(app.texts().join(" ")).toContain(failure.logPath);
  expect(stubs.lifecycle).toEqual([]);
  await app.press("id:restart-core-btn");
  await app.waitFor("id:new-chat-btn");
  await app.host.send("core", failure);
  expect(app.shows("id:restart-core-btn")).toBe(false);
  expect(stubs.lifecycle).toEqual(["restart"]);
  expect(stubs.getLoadedSessions()).toEqual(["sess-1", "sess-1"]);
});

test("a workspace change restarts the service from the saved banner", async () => {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.waitFor("id:settings-btn");
  await app.press("id:settings-btn");
  await app.type("id:settings-workspace-input", "/notes");
  await app.press("id:save-settings-btn");
  await app.waitFor("id:settings-restart-btn");
  await app.press("id:settings-restart-btn");
  await app.waitFor("id:new-chat-btn");
  expect(stubs.lifecycle).toEqual(["restart"]);
});

test("a repeated quit request stops once and quits even on shutdown failure", async () => {
  const { app, stubs } = await openApp({ needsSetup: false, failShutdown: true });
  await app.waitFor("id:new-chat-btn");
  await app.quitRequest();
  await app.quitRequest();
  expect(stubs.lifecycle).toEqual(["shutdown"]);
  expect(app.quit()).toBe(true);
});

test("inbox triage opens a specific request among several roots and revisions", async () => {
  const { app } = await openApp({
    needsSetup: false, extraSessions: [otherChat],
    approvals: [
      { ...commandRequest("a", "sess-1", "Local"), revision: 1 },
      { ...commandRequest("b", "sess-2", "First"), revision: 2 },
      { ...commandRequest("c", "sess-2", "Second"), session: "child", revision: 3 },
    ],
  });
  await app.waitFor("id:attention-inbox");
  await app.press("id:attention-inbox");
  await app.waitFor("id:inbox-triage");
  expect(app.shows("id:inbox-triage-verify")).toBe(false);
  expect(app.texts()).toContain("Delegated session child");
  await app.press("id:inbox-triage-row-c");
  await app.waitFor("id:inbox-triage", { state: "gone" });
  await app.waitFor("id:approval-card-c");
  expect(app.shows("id:approval-card-a")).toBe(false);
});

test("Chinese inbox separates verification from requests and opens the reconciliation card", async () => {
  const { app } = await openApp({ needsSetup: false, locale: "zh-CN", extraSessions: [otherChat] });
  await app.waitFor("id:settings-btn");
  await app.host.send("inbox", inbox([
    commandRequest("a", "sess-1", "Local"),
    { ...commandRequest("e", "sess-2", ""), ask: { kind: "confirmEffect", claim: "Rename", call: "mv" } },
  ]));
  await app.press("id:attention-inbox");
  await app.waitFor("id:inbox-triage-verify");
  expect(app.shows("id:inbox-triage-requests")).toBe(true);
  expect(app.texts()).toContain("请求");
  expect(app.texts()).toContain("待核对");
  await app.press("id:inbox-triage-row-e");
  await app.waitFor("id:reconcile-card-e");
});

test("Open Inbox in the palette shows live rows and replaces them on a new era", async () => {
  const { app } = await openApp({
    needsSetup: false, approvals: [commandRequest("a", "sess-1", "Old"), commandRequest("b", "sess-1", "Old")],
  });
  await app.waitFor("id:attention-inbox");
  await app.keyboard.press("mod+k");
  await app.waitFor("id:command-palette");
  await app.press("Open Inbox");
  await app.waitFor("id:inbox-triage-row-a");
  expect(app.shows("id:command-palette")).toBe(false);
  await app.host.send("inbox", {
    ...inbox([
      commandRequest("c", "sess-1", "New"), commandRequest("d", "sess-1", "New"),
      commandRequest("b", "sess-1", "Reused ID"),
    ]), era: "next",
  });
  await app.waitFor("id:inbox-triage-row-c");
  expect(app.shows("id:inbox-triage-row-d")).toBe(true);
  expect(app.shows("id:inbox-triage-row-a")).toBe(false);
  expect(app.texts()).not.toContain("Old");
  await app.press("id:inbox-triage-row-b");
  expect(app.texts()).toContain("Reused ID");
});

test("inbox popover stays closed after gate count drops from 2 to 1 and back to 2", async () => {
  const a = commandRequest("a", "sess-1", "First");
  const b = commandRequest("b", "sess-1", "Second");
  const { app } = await openApp({ needsSetup: false, approvals: [a, b] });
  await app.waitFor("id:attention-inbox");
  await app.press("id:attention-inbox");
  await app.waitFor("id:inbox-triage");
  // Drop to 1 gate: popover hides and resets its open state.
  await app.host.send("inbox", inbox([{ ...b, closed: true }], 1));
  await app.waitFor("id:inbox-triage", { state: "gone" });
  // Arrive at 2 gates again: popover must NOT pop open unprompted.
  await app.host.send("inbox", inbox([commandRequest("c", "sess-1", "Third")], 2));
  await app.waitFor("Inbox 2");
  expect(app.shows("id:inbox-triage")).toBe(false);
  // Toggling the inbox button opens and closes the popover cleanly.
  await app.press("id:attention-inbox");
  await app.waitFor("id:inbox-triage");
  await app.press("id:attention-inbox");
  await app.waitFor("id:inbox-triage", { state: "gone" });
});

test("stale inbox selections report the change without leaving the current chat", async () => {
  const other = commandRequest("b", "sess-2", "Remote");
  const loc = { era: fixture.inbox.era, root: other.root, session: other.session, gateId: other.id, revision: other.revision };
  for (const change of [{ era: "old" }, { revision: other.revision + 1 }]) {
    const { app } = await openApp({
      needsSetup: false, extraSessions: [otherChat], approvals: [commandRequest("a", "sess-1", "Local"), other],
    });
    await app.waitFor("id:approval-card-a");
    await app.host.send("open-gate", { ...loc, ...change });
    expect(app.texts()).toContain("This request has already changed.");
    expect(app.shows("id:approval-card-a")).toBe(true);
    expect(app.shows("id:approval-card-b")).toBe(false);
  }
});

test("boot counts existing requests without showing or asking for permission", async () => {
  const { app, notifyShows, notifyBadges, permissionRequests } = await openApp({
    needsSetup: false, notificationPermission: "default",
    approvals: [commandRequest("a", "sess-1", "First"), commandRequest("b", "sess-1", "Second")],
  });
  await app.waitFor("id:attention-inbox");
  expect(notifyBadges().at(-1)).toEqual({ count: 2 });
  expect(notifyShows()).toEqual([]);
  expect(permissionRequests()).toBe(0);
});

test("background notices use fixed text and count only gates", async () => {
  const { app, stubs, notifyShows, notifyBadges, notifyCloses, permissionRequests } = await openApp({ needsSetup: false });
  await app.waitFor("id:composer-input");
  await app.setLifecycle("background");
  const gate = commandRequest("a", "sess-1", "Sensitive command");
  await app.host.send("inbox", inbox([gate], 1));
  const id = "session:sess-1";
  expect(notifyShows()).toEqual([{ id, title: "New Chat", body: "Approval needed", silent: false }]);
  expect(notifyBadges().at(-1)).toEqual({ count: 1 });
  await app.host.send("inbox", inbox([{ ...gate, closed: true }], 2));
  expect(notifyCloses()).toEqual([{ id }]);
  expect(notifyBadges().at(-1)).toEqual({ count: 0 });
  const badges = notifyBadges();
  stubs.first.lastTurn = 1;
  stubs.first.state = { ended: "completed" };
  await app.host.send("inbox", inbox([], 3, 2));
  expect(notifyShows().at(-1)).toEqual({ id, title: "New Chat", body: "Reply ready", silent: true });
  expect(notifyBadges()).toEqual(badges);
  expect(permissionRequests()).toBe(0);
});

test("reading a chat in the active app suppresses the finished turn", async () => {
  const { app, stubs, notifyShows } = await openApp({ needsSetup: false });
  await app.waitFor("id:composer-input");
  await app.setLifecycle("active");
  stubs.first.lastTurn = 1;
  stubs.first.state = { ended: "completed" };
  await app.host.send("inbox", inbox([], 1, 2));
  await app.setLifecycle("background");
  expect(notifyShows()).toEqual([]);
});

test("press opens the notified gate and a later press without a live notice selects its chat", async () => {
  const { app, stubs, notifyShows } = await openApp({ needsSetup: false, extraSessions: [otherChat] });
  await app.waitFor("id:composer-input");
  const gate = commandRequest("remote", "sess-2", "Private");
  await app.host.send("inbox", inbox([gate], 1));
  const id = "session:sess-2";
  expect(notifyShows()).toEqual([{ id, title: "Trip", body: "Approval needed", silent: false }]);
  await app.host.send("notification-press", { id });
  await app.waitFor("id:approval-card-remote");
  await app.host.send("inbox", inbox([{ ...gate, closed: true }], 2));
  await app.press("id:session-row-sess-1");
  await app.host.send("notification-press", { id });
  expect(stubs.getLoadedSessions().at(-1)).toBe("sess-2");
});

test("only the Settings button requests permission and displays the result", async () => {
  const { app, permissionRequests } = await openApp({ needsSetup: false, notificationPermission: "default" });
  await app.waitFor("id:settings-btn");
  await app.press("id:settings-btn");
  await app.waitFor("id:notifications-enable");
  expect(permissionRequests()).toBe(0);
  await app.press("id:notifications-enable");
  await app.waitFor("id:notifications-status");
  expect(permissionRequests()).toBe(1);
  expect(app.texts()).toContain("System notifications are enabled.");
});

test("Settings explains denied and unavailable notifications without prompting", async () => {
  for (const [permission, hint] of [
    ["denied", "Notifications are turned off in macOS System Settings. Pending requests remain in the top bar."],
    ["unavailable", "Notifications require a signed macOS app build and are unavailable here."],
  ] as const) {
    const { app, permissionRequests } = await openApp({ needsSetup: false, notificationPermission: permission });
    await app.waitFor("id:settings-btn");
    await app.press("id:settings-btn");
    await app.waitFor("id:notifications-status");
    expect(app.texts()).toContain(hint);
    expect(app.shows("id:notifications-enable")).toBe(false);
    expect(permissionRequests()).toBe(0);
  }
});

test("Chinese Settings and notification bodies follow the app locale", async () => {
  const { app, notifyShows } = await openApp({ needsSetup: false, locale: "zh-CN", notificationPermission: "default" });
  await app.waitFor("id:settings-btn");
  await app.press("id:settings-btn");
  await app.waitFor("id:notifications-enable");
  expect(app.texts()).toContain("系统通知");
  expect(app.texts()).toContain("开启通知");
  await app.press("id:notifications-enable");
  await app.waitFor("id:notifications-status");
  expect(app.texts()).toContain("已开启系统通知。");
  await app.host.send("inbox", inbox([commandRequest("a", "sess-1", "Private")], 1));
  expect(notifyShows()).toEqual([{ id: "session:sess-1", title: "New Chat", body: "需要批准", silent: false }]);
});

test("a launch press waits for the workspace before selecting its session", async () => {
  const { app, stubs } = await openApp({ needsSetup: true, extraSessions: [otherChat] });
  await app.waitFor("id:onboarding-skip-btn");
  await app.host.send("notification-press", { id: "session:sess-2" });
  expect(stubs.getLoadedSessions()).toEqual([]);
  await app.press("id:onboarding-skip-btn");
  await app.waitFor("id:composer-input");
  expect(stubs.getLoadedSessions().at(-1)).toBe("sess-2");
});

test("a gate target captured before resolution reports a stale notification press", async () => {
  const { app } = await openApp({ needsSetup: false, extraSessions: [otherChat] });
  await app.waitFor("id:composer-input");
  const gate = commandRequest("remote", "sess-2", "Private");
  await app.host.send("inbox", inbox([gate], 1));
  await app.host.send("inbox", inbox([{ ...gate, closed: true }], 2));
  await app.host.send("captured-gate-press", {
    era: fixture.inbox.era, root: gate.root, session: gate.session, gateId: gate.id, revision: gate.revision,
  });
  expect(app.texts()).toContain("This request has already changed.");
  expect(app.shows("id:approval-card-remote")).toBe(false);
});

test("Inspector shows the completed turn's cache hits and keeps missing counts unknown", async () => {
  const { app } = await openApp({ needsSetup: false });
  await app.waitFor("id:inspector-toggle-btn");
  await app.press("id:inspector-toggle-btn");
  await app.waitFor("No token usage recorded yet.");
  const show = async (cachedInputTokens: number | null) => {
    const entries = fixture.delta.data.entries.map(entry => entry.kind === "turnEnd"
      ? { ...entry, usage: { ...entry.usage, cachedInputTokens, cacheWriteTokens: 4, reasoningTokens: 1 } }
      : entry);
    await app.host.send("watch-sess-1", { ...fixture.snapshot, data: {
      ...fixture.snapshot.data, entries: [...fixture.snapshot.data.entries, ...entries],
    } });
  };
  await show(12);
  expect(app.texts()).toContain("12 (50%)");
  await show(null);
  expect(app.texts()).toContain("—");
  expect(app.texts().join(" ").includes("0%")).toBe(false);
});

const hold = "MiuMiu is running a turn";

async function runningApp() {
  const { app, stubs } = await openApp({ needsSetup: false });
  await app.waitFor("id:composer-input");
  expect(stubs.power).toEqual([]);
  stubs.first.state = "running";
  await app.host.send("inbox", inbox([], 1, 2));
  await app.waitFor("id:stop-btn");
  expect(stubs.power).toEqual([hold]);
  return { app, stubs };
}

test("idle sleep stays blocked through stopping until the last turn ends", async () => {
  const { app, stubs } = await runningApp();
  stubs.first.state = "stopping";
  await app.host.send("inbox", inbox([], 2, 3));
  expect(stubs.power).toEqual([hold]);
  stubs.first.state = { ended: "completed" };
  await app.host.send("inbox", inbox([], 3, 4));
  expect(stubs.power).toEqual([hold, "release"]);
});

test("core failure releases the idle sleep assertion", async () => {
  const { app, stubs } = await runningApp();
  await app.host.send("core", { phase: "failed", generation: 1, failureKind: "exit", reason: "exit", logPath: null });
  await app.waitFor("id:restart-core-btn");
  expect(stubs.power).toEqual([hold, "release"]);
});

test("shutdown releases the idle sleep assertion", async () => {
  const { app, stubs } = await runningApp();
  await app.quitRequest();
  expect(stubs.power).toEqual([hold, "release"]);
});

test("a child session keeps the system awake even when its root is idle", async () => {
  const child = session("child", "Worker");
  Object.assign(child.head, { parent: "sess-1" });
  child.state = "running";
  const { app, stubs } = await openApp({ needsSetup: false, extraSessions: [child] });
  await app.waitFor("id:composer-input");
  expect(stubs.power).toEqual([hold]);
  child.state = { ended: "completed" };
  await app.host.send("inbox", inbox([], 1, 2));
  expect(stubs.power).toEqual([hold, "release"]);
});
