import { expect, open, test } from "nsh/test";

interface StubOptions {
  keymap?: import("nsh").KeymapSection[];
  layoutRequest?: (method: string, path: string, body: Record<string, unknown>) => string;
  needsSetup: boolean;
  compiledFeatures?: string[];
  unconfigured?: boolean;
  authenticatedWithoutRoute?: boolean;
  bootstrapChatRoute?: { provider: string; model: string; reasoningEffort?: string | null } | null;
  settingsChatRoute?: { provider: string; model: string; reasoningEffort?: string | null } | null;
  initialTurns?: Record<string, unknown>[];
  initialTopics?: Record<string, unknown>[];
  initialFocusTopicId?: string | null;
  /** The daemon refuses the message before admitting it (e.g. HTTP 503). */
  sendRejected?: boolean;
  /** Sessions listed after the default one. */
  extraSessions?: Record<string, unknown>[];
  /** What keeps the default session from being purged. */
  purgeBlockers?: Record<string, unknown>[];
  /** What `/v1/memories` says about distillation (default "active"). */
  distillation?: "active" | "disabled" | "unrouted";
  /** The `desktop.language` the daemon has saved (default "system"). */
  language?: "system" | "zh" | "en";
  /** The system's locale the app opens in (default `en-US`, as `nsh test` opens it). */
  locale?: string;
  /** What `/v1/approvals` lists, as miumiu-contracts' `ApprovalView` serializes it. */
  approvals?: Record<string, unknown>[];
  /** The session's own harness settings (`SessionHarness`); unset by default. */
  harnessSettings?: Record<string, unknown>;
  /**
   * The attempts the session waits on to be reconciled (`AwaitingReconciliation`: a key and
   * whether it is a child call's), in the order its view names them, one at a time: a child
   * call's ahead of its parent's; none by default.
   */
  awaitingReconciliation?: Record<string, unknown>[];
  /** The session's previous turn whose reply waits to be saved (`AwaitingProjection`); none by default. */
  awaitingProjection?: Record<string, unknown>;
  /** The session's queued messages its view lists (`QueuedInputView`), sent before the app opened. */
  queued?: Record<string, unknown>[];
  /** "Stop waiting" finds the reply already in the conversation (HTTP 409). */
  replyAlreadyShown?: boolean;
}

const makeModel = (id: string, name: string, selectable: boolean) => ({
  info: {
    id,
    provider: "openai",
    name,
    family: "gpt",
    limit: { context: 128000, output: 16384 },
    capabilities: {
      tools: true,
      reasoning: false,
      attachment: true,
      modalities: { input: ["text"], output: ["text"] },
    },
  },
  source: "Model",
  selectable,
});

function createNativeStubs(opts: StubOptions) {
  let needsSetup = opts.needsSetup;
  let skippedSetup = false;
  let submittedSetup: Record<string, unknown> | null = null;
  const sentMessages: {
    sessionId: string;
    text: string;
    attachments?: unknown[];
    topicId?: string;
    replyToItemId?: string;
  }[] = [];
  const topicPatches: { topicId: string; patch: Record<string, unknown> }[] = [];
  const purgeDigests: string[] = [];
  let waiting = [...(opts.approvals ?? [])];
  const approvalAnswers: { id: string; decision: string }[] = [];
  let harnessSettings: Record<string, unknown> = {
    preference: null,
    runtime_mode: null,
    interaction_mode: null,
    ...(opts.harnessSettings ?? {}),
  };
  const harnessUpdates: Record<string, unknown>[] = [];
  let awaitingReconciliation: Record<string, unknown>[] = [...(opts.awaitingReconciliation ?? [])];
  const reconciliations: Record<string, unknown>[] = [];
  let awaitingProjection: Record<string, unknown> | null = opts.awaitingProjection ?? null;
  let queued: Record<string, unknown>[] = [...(opts.queued ?? [])];
  // The owner's "Try now" and "Stop waiting", each with the key it posted.
  const projectionActions: { action: string; key: unknown }[] = [];
  const withdrawals: string[] = [];
  const candidateSelections: Record<string, unknown>[] = [];
  // What routing chooses for a selection, as `RoutingDecision` serializes it: MiuMiu's own
  // harness runs `auto` as approval-required. The owner configured Claude,
  // an outdated Codex and a custom agent with only a plan mapping.
  const decisionFor = (selection: Record<string, unknown>) => {
    const requested = (selection.runtime_mode as string | null) ?? null;
    const asksPlan = selection.interaction_mode === "plan";
    const candidate = (profile_id: string, available: boolean, mode: Record<string, unknown>, detail: string | null = null) => ({
      profile_id,
      driver: profile_id,
      available,
      reason: available ? null : "unavailable",
      detail,
      mode: { requested, ...mode },
    });
    const candidates = [
      candidate("builtin", true, {
        runtime: requested === "auto" ? "approval-required" : requested ?? "full-access",
        interaction: asksPlan ? "plan" : "default",
        fallback: requested === "auto",
      }),
      candidate("claude", true, { runtime: requested ?? "auto-accept-edits", interaction: asksPlan ? "plan" : "default", fallback: false }),
      candidate("reviewer", true, { runtime: requested ?? "auto-accept-edits", interaction: "plan", fallback: !asksPlan }),
      candidate(
        "codex",
        false,
        { runtime: requested ?? "auto-accept-edits", interaction: asksPlan ? "plan" : "default", fallback: false },
        "Codex 0.179.0 or later is required, got 0.178.0",
      ),
    ];
    const preferred = candidates.find((c) => c.available && c.profile_id === selection.preference);
    return { selected: preferred?.profile_id ?? "builtin", reason: preferred ? "user_preference" : "builtin_default", candidates };
  };
  const loadedSessions: string[] = [];
  const memoryRequests: { method: string; path: string; body: Record<string, unknown> }[] = [];
  const memory = (id: string, memoryClass: string, origin: string, text: string, revision: number) => ({
    id,
    revision,
    class: memoryClass,
    origin,
    state: "active",
    text,
    revisedAtMs: new Date(2026, 11, 3, 9, 5).getTime(),
    sourceCount: origin === "owner" ? 0 : 1,
  });
  let memories = [
    memory("m1", "personal", "distilled", "Lives in Lyon", 1),
    memory("m2", "personal", "owner", "Allergic to peanuts", 3),
    memory("m3", "knowledge", "distilled", "Rust 2024 edition shipped in 1.85", 1),
  ];
  // As the daemon pages `/v1/memories`: personal first, two to a page here.
  const listedMemories = () =>
    memories
      .filter((m) => m.state === "active")
      .sort((a, b) => (a.class === b.class ? 0 : a.class === "personal" ? -1 : 1));
  let topics = [...(opts.initialTopics ?? [])];
  let focusTopicId = opts.initialFocusTopicId ?? (topics[0]?.topicId as string | undefined) ?? null;
  const authenticated = !opts.unconfigured;
  const route = opts.unconfigured || opts.authenticatedWithoutRoute ? null : { provider: "openai", model: "gpt-4o" };

  const bootstrap = {
    bundleName: "standard",
    compiledFeatures: opts.compiledFeatures ?? ["knowledge/memory"],
    dataRoot: "/tmp/miumiu-test",
    workspaceRoot: "/tmp/miumiu-ws",
    defaultSessionId: "sess-1",
    projects: [],
    sessions: [
      {
        session_id: "sess-1",
        title: "New Chat",
        preview: "",
        source: "chat",
        status: "idle",
        turn_count: 0,
        created_at_ts: 1,
        updated_at_ts: 1,
        project_id: null,
      },
      ...(opts.extraSessions ?? []),
    ],
    providers: [{ id: "openai", keySource: authenticated ? "Config" : "None", enabled: true, authenticated, modelCount: 2 }],
    models: [makeModel("gpt-4o", "GPT-4o", authenticated), makeModel("gpt-4.1", "GPT-4.1", authenticated)],
    chatRoute: opts.bootstrapChatRoute !== undefined ? opts.bootstrapChatRoute : route,
  };

  const settingsUpdates: Record<string, unknown>[] = [];
  const settings = {
    keymap: opts.keymap,
    appearance: "system",
    language: opts.language ?? "system",
    workspaceRoot: "/tmp/miumiu-ws",
    chatRoute: opts.settingsChatRoute !== undefined ? opts.settingsChatRoute : route,
    providers: [
      {
        id: "openai",
        label: "OpenAI",
        usesSubscription: false,
        defaultBaseUrl: "https://api.openai.com/v1",
        defaultModel: "gpt-4o",
        baseUrl: opts.unconfigured ? null : "https://api.openai.com/v1",
        hasApiKey: authenticated,
        apiKeyMasked: authenticated ? "sk-****" : null,
        enabled: true,
        authenticated,
        keySource: authenticated ? "Config" : "None",
      },
    ],
    dataRoot: "/tmp/miumiu-test",
  };

  const daemonRequest = (method: string, path: string, payloadJson?: string | null) => {
    const body = payloadJson ? (JSON.parse(payloadJson) as Record<string, unknown>) : {};
    if (path.startsWith("/v1/desktop/layout")) {
      if (opts.layoutRequest) return opts.layoutRequest(method, path, body);
      throw new Error("HTTP 404: layout absent");
    }
    if (method === "GET" && path === "/v1/bootstrap") {
      return JSON.stringify(bootstrap);
    }
    if (path.startsWith("/v1/memories")) {
      memoryRequests.push({ method, path, body });
    }
    if (method === "GET" && path.startsWith("/v1/memories?")) {
      const second = path.includes("cursor=page-2");
      const listed = listedMemories();
      return JSON.stringify({
        memories: second ? listed.slice(2) : listed.slice(0, 2),
        next: !second && listed.length > 2 ? "page-2" : null,
        distillation: opts.distillation ?? "active",
      });
    }
    if (method === "POST" && path === "/v1/memories") {
      const added = memory(`m${memories.length + 1}`, body.class as string, "owner", body.text as string, 1);
      memories = [added, ...memories];
      return JSON.stringify(added);
    }
    if (method === "POST" && path === "/v1/memories/clear") {
      const distilled = memories.filter((m) => m.state === "active" && m.origin === "distilled");
      for (const m of distilled) m.state = "forgotten";
      return JSON.stringify({ forgotten: distilled.length });
    }
    const memoryPath = path.match(/^\/v1\/memories\/([^/?]+)(?:\?expectedRevision=(\d+))?$/);
    if (memoryPath) {
      const target = memories.find((m) => m.id === memoryPath[1]);
      if (!target) throw new Error("HTTP 404: unknown memory");
      if (method === "GET") {
        return JSON.stringify({
          memory: target,
          sources: [
            { sessionId: "sess-1", sequence: 2, state: "available", excerpt: "I moved to Lyon last year" },
            { sessionId: "sess-gone", sequence: 5, state: "expired" },
            { sessionId: "sess-purged", sequence: 1, state: "purged" },
          ],
        });
      }
      const expected = method === "PATCH" ? body.expectedRevision : Number(memoryPath[2]);
      if (expected !== target.revision) throw new Error("HTTP 409: the memory has a newer revision");
      if (method === "PATCH") {
        Object.assign(target, { text: body.text, origin: "owner", revision: target.revision + 1 });
      } else if (method === "DELETE") {
        target.state = "forgotten";
      }
      return JSON.stringify(target);
    }
    if (method === "GET" && path === "/v1/sessions/sess-1/purge") {
      return JSON.stringify({
        sessionId: "sess-1",
        memories: [
          { id: "m1", revision: 2, class: "personal", origin: "distilled", state: "active", text: "Lives in Lyon", revisedAtMs: 1, sourceCount: 1 },
        ],
        forks: [{ sessionId: "sess-fork", title: "Fork of the trip" }],
        blockers: opts.purgeBlockers ?? [],
        digest: "digest-1",
      });
    }
    if (method === "POST" && path === "/v1/sessions/sess-1/purge") {
      purgeDigests.push(body.digest as string);
      // The daemon purges it and hands out a fresh default session from now on.
      bootstrap.sessions = [
        ...bootstrap.sessions.filter((s) => s.session_id !== "sess-1"),
        { ...bootstrap.sessions[0], session_id: "sess-2", title: "Fresh chat", created_at_ts: 9, updated_at_ts: 9 },
      ];
      bootstrap.defaultSessionId = "sess-2";
      return JSON.stringify({ sessionId: "sess-1", memoriesErased: 1 });
    }
    if (method === "GET" && /^\/v1\/sessions\/[^/]+\/harness$/.test(path)) {
      // The latest turn is a later message, refused while an attempt waits to be reconciled.
      const latest = awaitingReconciliation.length > 0 ? { run_id: "run-later", phase: "blocked" } : null;
      return JSON.stringify({
        settings: harnessSettings,
        latest,
        queued,
        awaiting_reconciliation: awaitingReconciliation[0] ?? null,
        awaiting_projection: awaitingProjection,
      });
    }
    // As the daemon answers the owner's exits from a held reply, by the attempt's key.
    const heldKey = (awaitingProjection?.key ?? null) as Record<string, unknown> | null;
    const holds = () => heldKey !== null && ["run_id", "attempt_id", "fence"].every((part) => heldKey[part] === body[part]);
    if (method === "POST" && path === "/v1/harness/attempts/retry-projection") {
      projectionActions.push({ action: "retry", key: body });
      if (!holds()) throw new Error("HTTP 404: no reply of this attempt waits to be saved");
      return JSON.stringify({ key: body });
    }
    if (method === "POST" && path === "/v1/harness/attempts/abandon-projection") {
      projectionActions.push({ action: "abandon", key: body });
      if (!holds()) throw new Error("HTTP 404: no reply of this attempt waits to be saved");
      if (opts.replyAlreadyShown) throw new Error("HTTP 409: the reply is already in the conversation");
      awaitingProjection = null;
      queued = [];
      return JSON.stringify({ key: body, outcome: "given_up" });
    }
    const withdrawPath = path.match(/^\/v1\/sessions\/[^/]+\/receipts\/([^/]+)\/withdraw$/);
    if (method === "POST" && withdrawPath) {
      const messageId = decodeURIComponent(withdrawPath[1]);
      withdrawals.push(messageId);
      const waiting = queued.find((q) => (q.receipt as Record<string, unknown>).messageId === messageId);
      queued = queued.filter((q) => q !== waiting);
      return JSON.stringify(
        waiting
          ? {
              sessionId: "sess-1",
              messageId,
              status: "withdrawn",
              text: (waiting.text as string | undefined) ?? "",
              attachments: (waiting.attachments as unknown[] | undefined) ?? [],
            }
          : { sessionId: "sess-1", messageId, status: "idle", text: null, attachments: null },
      );
    }
    if (method === "GET" && /^\/v1\/sessions\/[^/]+\/topics$/.test(path)) {
      return JSON.stringify({ sessionId: "sess-1", focusTopicId, topics });
    }
    const patchTopicMatch = path.match(/^\/v1\/sessions\/[^/]+\/topics\/([^/]+)$/);
    if (method === "PATCH" && patchTopicMatch) {
      const topicId = decodeURIComponent(patchTopicMatch[1]);
      topicPatches.push({ topicId, patch: body });
      topics = topics.map((t) => {
        if (t.topicId !== topicId) return t;
        const next: Record<string, unknown> = { ...t, revision: Number(t.revision ?? 1) + 1 };
        if (body.title !== undefined) next.title = body.title;
        if (body.workspaceRoot !== undefined) next.workspaceRoot = body.workspaceRoot;
        if (body.projectId !== undefined) next.projectId = body.projectId;
        if (body.status !== undefined) next.status = body.status;
        return next;
      });
      const updated = topics.find((t) => t.topicId === topicId);
      return JSON.stringify(updated ?? { topicId });
    }
    if (method === "GET" && path.startsWith("/v1/workspace/files")) {
      return JSON.stringify({ files: ["README.md"] });
    }
    if (method === "POST" && path === "/v1/models/chat-route") {
      const nextRoute = body as { provider: string; model: string; reasoningEffort?: string | null };
      bootstrap.chatRoute = nextRoute;
      settings.chatRoute = nextRoute;
      return JSON.stringify({ ok: true, route: nextRoute });
    }
    if (method === "POST" && path === "/v1/settings") {
      settingsUpdates.push(body);
      if (body.keymap === null) delete settings.keymap;
      const req = body as {
        appearance?: string;
        language?: StubOptions["language"];
        workspaceRoot?: string;
        chatRoute?: { provider: string; model: string; reasoningEffort?: string | null };
        providers?: Record<string, { apiKey?: string }>;
      };
      if (req.appearance) settings.appearance = req.appearance;
      if (req.language) settings.language = req.language;
      if (req.providers?.openai?.apiKey) {
        Object.assign(settings.providers[0], { hasApiKey: true, authenticated: true, apiKeyMasked: "••••key", keySource: "Config" });
        Object.assign(bootstrap.providers[0], { authenticated: true, keySource: "Config" });
        for (const m of bootstrap.models) m.selectable = true;
        if (!bootstrap.chatRoute && !req.chatRoute) {
          bootstrap.chatRoute = settings.chatRoute = { provider: "openai", model: "gpt-4o" };
        }
      }
      if (req.chatRoute) bootstrap.chatRoute = settings.chatRoute = req.chatRoute;
      return JSON.stringify({
        saved: true,
        restartRequired: Boolean(req.workspaceRoot && req.workspaceRoot !== settings.workspaceRoot),
        settings,
      });
    }
    throw new Error(`unexpected daemonRequest: ${method} ${path}`);
  };

  return {
    modules: {
      "miumiu/native": {
        "MiuMiuNative.getLaunchState": () =>
          JSON.stringify({
            needsSetup,
            appearance: "system",
            language: settings.language,
            dataRoot: "/tmp/miumiu-test",
            setupProviders: [{ id: "openai", label: "OpenAI", usesSubscription: false, defaultBaseUrl: "https://api.openai.com/v1", defaultModel: "gpt-4o" }],
          }),
        "MiuMiuNative.submitSetup": (payloadJson: string) => {
          submittedSetup = JSON.parse(payloadJson) as Record<string, unknown>;
          needsSetup = false;
          return JSON.stringify({ saved: true, restartRequired: false });
        },
        "MiuMiuNative.skipSetup": () => {
          skippedSetup = true;
          needsSetup = false;
          return JSON.stringify({ saved: true, restartRequired: false });
        },
        "MiuMiuNative.connectBootstrap": () => JSON.stringify({ bootstrap, settings }),
        "MiuMiuNative.daemonRequest": daemonRequest,
        "MiuMiuNative.loadSession": (sessionId: string) => {
          loadedSessions.push(sessionId);
          const listed = bootstrap.sessions.find((s) => s.session_id === sessionId) as
            | { expired_at_ts?: number }
            | undefined;
          return listed?.expired_at_ts
            ? JSON.stringify({ sessionId, turns: [], expiredAtTs: listed.expired_at_ts })
            : JSON.stringify({ sessionId, turns: opts.initialTurns ?? [] });
        },
        // NSH module stand-ins get the app's arguments as JSON values, so a callback
        // argument arrives as null and cannot be called: live events cannot be pushed here.
        "MiuMiuNative.subscribeEvents": () => null,
        "MiuMiuNative.readImageDataUrl": () => null,
        "MiuMiuNative.listApprovals": () => JSON.stringify({ approvals: waiting }),
        "MiuMiuNative.updateSessionHarness": (_sessionId: string, updateJson: string) => {
          const update = JSON.parse(updateJson) as Record<string, unknown>;
          harnessUpdates.push(update);
          harnessSettings = { ...harnessSettings, ...update };
          return JSON.stringify(harnessSettings);
        },
        "MiuMiuNative.reconcileAttempt": (requestJson: string) => {
          const request = JSON.parse(requestJson) as { key: Record<string, unknown>; outcome: string; evidence: string };
          reconciliations.push(request);
          // As the daemon refuses them: an attempt the view no longer names, and `settled` for
          // a turn that left no answer to keep.
          const named = awaitingReconciliation[0]?.key as Record<string, unknown> | undefined;
          if (!named || ["run_id", "attempt_id", "fence"].some((part) => named[part] !== request.key[part])) {
            throw new Error("HTTP 404: the attempt no longer waits for reconciliation");
          }
          if (request.outcome === "settled") {
            throw new Error("HTTP 409: the attempt has no answer to keep, so it cannot be reconciled as settled");
          }
          awaitingReconciliation = awaitingReconciliation.slice(1);
          return JSON.stringify({ key: request.key, phase: request.outcome });
        },
        "MiuMiuNative.harnessCandidates": (selectionJson: string) => {
          const selection = JSON.parse(selectionJson) as Record<string, unknown>;
          candidateSelections.push(selection);
          return JSON.stringify(decisionFor(selection));
        },
        "MiuMiuNative.answerApproval": (id: string, answerJson: string) => {
          const { decision } = JSON.parse(answerJson) as { decision: string };
          approvalAnswers.push({ id, decision });
          const answered = waiting.find((a) => a.id === id);
          if (!answered) throw new Error(`HTTP 404: approval ${id} no longer waits`);
          waiting = waiting.filter((a) => a.id !== id);
          const { root_session_id, session_id } = answered;
          return JSON.stringify({ id, root_session_id, session_id, decision });
        },
        "MiuMiuNative.sendMessage": (sessionId: string, payloadJson: string) => {
          const payload = JSON.parse(payloadJson) as {
            text: string;
            attachments?: unknown[];
            topicId?: string;
            replyToItemId?: string;
          };
          sentMessages.push({ sessionId, ...payload });
          if (opts.sendRejected) throw new Error("daemon returned HTTP 503 Service Unavailable");
          return JSON.stringify({ requestId: "req-1", replay: false });
        },
      },
    },
    getSubmittedSetup: () => submittedSetup,
    wasSetupSkipped: () => skippedSetup,
    getSentMessages: () => sentMessages,
    getTopicPatches: () => topicPatches,
    getPurgeDigests: () => purgeDigests,
    getLoadedSessions: () => loadedSessions,
    getMemoryRequests: () => memoryRequests,
    getSettingsUpdates: () => settingsUpdates,
    getApprovalAnswers: () => approvalAnswers,
    getHarnessUpdates: () => harnessUpdates,
    getCandidateSelections: () => candidateSelections,
    getReconciliations: () => reconciliations,
    getProjectionActions: () => projectionActions,
    getWithdrawals: () => withdrawals,
    /** The request is answered elsewhere (the CLI): it no longer waits. */
    answerElsewhere: (id: string) => {
      waiting = waiting.filter((a) => a.id !== id);
    },
    /** Someone else rewrites a memory: the revision the app holds is stale. */
    reviseMemoryElsewhere: (id: string) => {
      const target = memories.find((m) => m.id === id);
      if (target) target.revision += 1;
    },
  };
}

async function openApp(opts: StubOptions) {
  const stubs = createNativeStubs(opts);
  const app = await open("./App.tsx", {
    clock: opts.layoutRequest ? {} : undefined,
    width: 1280,
    height: 800,
    platform: "macos",
    locale: opts.locale,
    modules: stubs.modules,
  });
  return { stubs, app };
}

test("onboarding submits setup and enters workspace", async () => {
  const { stubs, app } = await openApp({ needsSetup: true });
  await app.waitFor("Welcome to MiuMiu");
  await app.type("id:onboarding-apikey-input", "sk-test-key");
  await app.press("id:onboarding-submit-btn");
  await app.waitFor("id:new-chat-btn");

  expect(stubs.getSubmittedSetup()?.provider).toBe("openai");
  expect(stubs.getSubmittedSetup()?.apiKey).toBe("sk-test-key");
  expect(app.texts()).toContain("New Chat");
  expect(app.texts()).toContain("Settings");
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

test("a bundle without memory has no Memories entry", async () => {
  const { app } = await openApp({ needsSetup: false, compiledFeatures: [] });
  await app.waitFor("id:new-chat-btn");
  expect(app.shows("id:memories-btn")).toBe(false);
});

test("initializes model selector from live bootstrap chatRoute and preserves it across settings saves", async () => {
  const { app } = await openApp({
    needsSetup: false,
    bootstrapChatRoute: { provider: "openai", model: "gpt-4.1", reasoningEffort: "high" },
    settingsChatRoute: { provider: "openai", model: "gpt-4o" },
  });
  await app.waitFor("id:model-picker-btn");
  expect(app.texts()).toContain("GPT-4.1");
  expect(app.texts()).not.toContain("GPT-4o");

  await app.press("id:settings-btn");
  await app.waitFor("id:save-settings-btn");
  await app.press("id:save-settings-btn");
  await app.waitFor("Settings saved.");

  await app.press("id:settings-back-btn");
  await app.waitFor("id:model-picker-btn");
  expect(app.texts()).toContain("GPT-4.1");
  expect(app.texts()).not.toContain("GPT-4o");
});

test("onboarding skip enters workspace and lets user configure a provider in settings", async () => {
  const { stubs, app } = await openApp({ needsSetup: true, unconfigured: true });
  await app.waitFor("Welcome to MiuMiu");
  await app.press("id:onboarding-skip-btn");
  await app.waitFor("id:open-settings-cta");

  expect(stubs.wasSetupSkipped()).toBe(true);
  expect(app.texts()).toContain("Configure model");
  expect(app.texts()).toContain("Open Settings");

  await app.press("id:open-settings-cta");
  await app.waitFor("id:provider-key-openai");
  await app.type("id:provider-key-openai", "sk-later-key");
  await app.press("id:save-settings-btn");
  await app.waitFor("Settings saved.");

  await app.press("id:settings-back-btn");
  await app.waitFor("id:model-picker-btn");
  expect(app.texts()).toContain("GPT-4o");
  expect(app.shows("id:open-settings-cta")).toBe(false);
});

test("blocks message submission without clearing composer when provider is authenticated but chatRoute is absent", async () => {
  const { stubs, app } = await openApp({ needsSetup: true, authenticatedWithoutRoute: true });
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
  await app.waitFor("id:model-option-gpt-4o");
  await app.press("id:model-option-gpt-4o");
  await app.waitFor("GPT-4o");
  expect(app.shows("id:open-settings-cta")).toBe(false);

  await app.press("id:send-btn");
  expect(stubs.getSentMessages().length).toBe(1);
  expect(stubs.getSentMessages()[0].text).toBe("Hello before route");
});

test("a message the daemon refuses before admission stays in the composer", async () => {
  const { stubs, app } = await openApp({ needsSetup: false, sendRejected: true });
  await app.waitFor("id:composer-input");
  await app.type("id:composer-input", "Keep this draft");
  await app.press("id:send-btn");
  await app.waitFor("daemon returned HTTP 503 Service Unavailable");
  expect(stubs.getSentMessages().length).toBe(1);
  await app.waitFor("Keep this draft");
});

test("displays topic badges, reply-to-topic composer pill, and inspector workspace override", async () => {
  const topicA = "11111111-1111-4111-8111-111111111111";
  const topicB = "22222222-2222-4222-8222-222222222222";
  const { stubs, app } = await openApp({
    needsSetup: false,
    initialTopics: [
      {
        topicId: topicA,
        sessionId: "sess-1",
        revision: 1,
        title: "Storage Refactor",
        status: "active",
        createdAtTs: 100,
        updatedAtTs: 200,
      },
      {
        topicId: topicB,
        sessionId: "sess-1",
        revision: 1,
        title: "UI Polish",
        status: "waiting_user",
        createdAtTs: 150,
        updatedAtTs: 250,
      },
    ],
    initialFocusTopicId: topicA,
    initialTurns: [
      {
        schemaVersion: 1,
        sessionId: "sess-1",
        runId: "run-a",
        runKind: "chat",
        topicId: topicA,
        status: "completed",
        disposition: "visible",
        startedAtTs: 100,
        completedAtTs: 110,
        items: [
          {
            itemId: "item-a-user",
            sequence: 1,
            revision: 1,
            status: "completed",
            startedAtTs: 100,
            content: { type: "user_message", text: "Refactor storage layer" },
          },
          {
            itemId: "item-a-assistant",
            sequence: 2,
            revision: 1,
            status: "completed",
            startedAtTs: 105,
            content: { type: "assistant_message", text: "Storage plan ready." },
          },
        ],
        artifacts: [],
      },
      {
        schemaVersion: 1,
        sessionId: "sess-1",
        runId: "run-b-notice",
        runKind: "chat",
        topicId: topicB,
        status: "completed",
        disposition: "visible",
        startedAtTs: 200,
        completedAtTs: 201,
        items: [
          {
            itemId: "item-b-notice",
            sequence: 3,
            revision: 1,
            status: "completed",
            startedAtTs: 200,
            content: { type: "notice", level: "info", text: "Please confirm theme contrast" },
          },
        ],
        artifacts: [],
      },
    ],
  });

  await app.waitFor(`id:turn-topic-badge-run-a`);
  expect(app.texts()).toContain("Storage Refactor");
  expect(app.texts()).toContain("UI Polish");

  // Click Reply to topic on the notice card -> populates composer reply pill
  await app.press("id:reply-notice-item-b-notice");
  await app.waitFor("id:composer-reply-pill");
  expect(app.texts()).toContain("Replying to: UI Polish");

  // Submit message -> sends explicit topicId + replyToItemId and clears pill
  await app.type("id:composer-input", "Use high contrast");
  await app.press("id:send-btn");
  await app.waitFor("id:composer-reply-pill", { state: "gone" });
  expect(stubs.getSentMessages().length).toBe(1);
  expect(stubs.getSentMessages()[0].topicId).toBe(topicB);
  expect(stubs.getSentMessages()[0].replyToItemId).toBe("item-b-notice");

  // Open inspector -> filter by Topic A and set workspace override
  await app.press("id:inspector-toggle-btn");
  await app.waitFor("id:inspector-topics-section");

  await app.press(`id:inspector-topic-ws-toggle-${topicA}`);
  await app.waitFor(`id:inspector-topic-ws-input-${topicA}`);
  await app.type(`id:inspector-topic-ws-input-${topicA}`, "/tmp/topic-a-ws");
  await app.press(`id:inspector-topic-ws-save-${topicA}`);
  await app.waitFor(`id:inspector-topic-ws-label-${topicA}`);
  expect(stubs.getTopicPatches().length).toBe(1);
  expect(stubs.getTopicPatches()[0].topicId).toBe(topicA);
  expect(stubs.getTopicPatches()[0].patch.workspaceRoot).toBe("/tmp/topic-a-ws");

});

test("an expired session is marked, shows why it is empty, and takes no message", async () => {
  const { stubs, app } = await openApp({
    needsSetup: false,
    extraSessions: [
      {
        session_id: "sess-old",
        title: "Old trip",
        preview: "",
        source: "chat",
        status: "completed",
        turn_count: 3,
        created_at_ts: 0,
        updated_at_ts: 0,
        project_id: null,
        expired_at_ts: 5,
      },
    ],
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
  expect(app.enabled("id:send-btn")).toBe(false);
  expect(stubs.getSentMessages().length).toBe(0);

  await app.press("id:session-row-sess-1");
  await app.waitFor("id:expired-session-placeholder", { state: "gone" });
  expect(app.enabled("id:composer-input")).toBe(true);
  expect(app.shows("id:composer-blocked-reason")).toBe(false);
});

test("purging the open session shows what it erases, then opens the default session the daemon hands out", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  await app.press("id:purge-session-btn");
  await app.waitFor("id:purge-dialog");
  expect(app.texts()).toContain("Lives in Lyon");
  expect(app.texts()).toContain("Fork of the trip");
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
    purgeBlockers: [{ kind: "open_turn", run_id: "run-live" }],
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
    purgeBlockers: [{ kind: "open_turn", run_id: "run-live" }, { kind: "open_turn", run_id: "run-child" }],
  });
  await app.press("id:purge-session-btn");
  await app.waitFor("id:purge-blockers");
  const warning = "这个会话还有正在进行的回复，结束后再清除。";
  expect(app.texts().filter((text) => text === warning)).toEqual([warning]);
  expect(app.enabled("id:purge-confirm-btn")).toBe(false);
});

test("the memories view lists every page, and adds, edits, forgets and traces memories", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  expect(stubs.getMemoryRequests().length).toBe(0);
  await app.press("id:memories-btn");
  await app.waitFor("id:memory-m3");
  expect(app.texts()).toContain("Lives in Lyon");
  expect(app.texts()).toContain("Allergic to peanuts");
  expect(app.texts()).toContain("Distilled · Dec 3, 2026, 9:05 AM");
  expect(app.texts()).toContain("Hand-written · Dec 3, 2026, 9:05 AM");
  expect(app.texts()).toContain("Personal (2)");
  expect(app.texts()).toContain("Knowledge (1)");

  // Add a knowledge memory.
  await app.press("id:memory-add-class-knowledge");
  await app.type("id:memory-add-input", "The Seine is 777 km long");
  await app.press("id:memory-add-btn");
  await app.waitFor("The Seine is 777 km long");
  expect(app.texts()).toContain("Knowledge (2)");
  expect(stubs.getMemoryRequests().find((r) => r.method === "POST")?.body).toEqual({
    class: "knowledge",
    text: "The Seine is 777 km long",
  });

  // Edit one inline: a new revision, now the owner's.
  await app.press("id:memory-edit-btn-m1");
  await app.clear("id:memory-edit-input-m1");
  await app.type("id:memory-edit-input-m1", "Lives in Paris");
  await app.press("id:memory-save-btn-m1");
  await app.waitFor("Lives in Paris");
  expect(stubs.getMemoryRequests().find((r) => r.method === "PATCH")?.body).toEqual({
    text: "Lives in Paris",
    expectedRevision: 1,
  });

  // Sources on demand: an excerpt, or what became of the original.
  await app.press("id:memory-sources-btn-m3");
  await app.waitFor("id:memory-sources-m3");
  expect(app.texts()).toContain("I moved to Lyon last year");
  expect(app.texts()).toContain("Original expired");
  expect(app.texts()).toContain("Purged");

  // Forgetting a memory rewritten meanwhile is refused; the fresh list lets it go next time.
  stubs.reviseMemoryElsewhere("m2");
  await app.press("id:memory-forget-btn-m2");
  await app.waitFor("This memory was just changed. The latest version is shown; try again.");
  expect(app.shows("id:memory-m2")).toBe(true);
  await app.press("id:memory-forget-btn-m2");
  await app.waitFor("id:memory-m2", { state: "gone" });
  const forgets = stubs.getMemoryRequests().filter((r) => r.method === "DELETE").map((r) => r.path);
  expect(forgets).toEqual(["/v1/memories/m2?expectedRevision=3", "/v1/memories/m2?expectedRevision=4"]);

  await app.press("id:memories-back-btn");
  await app.waitFor("id:composer-input");
});

test("the memories view says when distillation is not running", async () => {
  const active = await openApp({ needsSetup: false });
  await active.app.press("id:memories-btn");
  await active.app.waitFor("id:memory-m3");
  expect(active.app.shows("id:memories-distillation-notice")).toBe(false);

  const unrouted = await openApp({ needsSetup: false, distillation: "unrouted" });
  await unrouted.app.press("id:memories-btn");
  await unrouted.app.waitFor("id:memories-distillation-notice");
  expect(unrouted.app.texts().some((text) => text.startsWith("Distillation is not running"))).toBe(true);

  const disabled = await openApp({ needsSetup: false, distillation: "disabled", locale: "zh-CN" });
  await disabled.app.press("id:memories-btn");
  await disabled.app.waitFor("id:memories-distillation-notice");
  expect(disabled.app.texts().some((text) => text.startsWith("记忆提炼已关闭"))).toBe(true);
});

test("clearing the distilled memories asks first and keeps the hand-written ones", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  await app.press("id:memories-btn");
  await app.waitFor("id:memory-m3");
  await app.press("id:memories-clear-btn");
  await app.waitFor("Forget all distilled memories? Hand-written ones stay.");
  expect(stubs.getMemoryRequests().some((r) => r.path === "/v1/memories/clear")).toBe(false);

  await app.press("id:memories-clear-confirm-btn");
  await app.waitFor("Distilled memories forgotten: 2.");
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
  expect(app.texts()).toContain("个人（2）");
  expect(app.texts()).toContain("提炼 · 2026年12月3日 09:05");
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

// Requests as miumiu-contracts' `ApprovalView` serializes them (approval.rs).
const commandRequest = (id: string, session: string, description: string) => ({
  id,
  root_session_id: session,
  session_id: session,
  description,
  source: "attempt",
  key: { run_id: `run-${id}`, attempt_id: "a-1", fence: 1 },
  approval_id: `call-${id}`,
  kind: "command",
  expires_at_ms: new Date(2026, 11, 20, 14, 7).getTime(),
});
const otherChat = {
  session_id: "sess-2",
  title: "Trip",
  preview: "",
  source: "chat",
  status: "idle",
  turn_count: 1,
  created_at_ts: 0,
  updated_at_ts: 0,
  project_id: null,
};

test("host approvals reach the waiting chat from Settings with the sidebar hidden", async () => {
  const { app } = await openApp({
    needsSetup: false,
    extraSessions: [otherChat],
    approvals: [commandRequest("ccccccccccc3", "sess-2", "shell · cargo test")],
  });
  await app.waitFor("id:attention-approvals");
  await app.press("id:sidebar-collapse-btn");
  await app.press("id:settings-btn");
  await app.waitFor("id:settings-back-btn");
  expect(app.shows("id:composer-input")).toBe(false);
  expect(app.texts()).toContain("Approvals 1");
  await app.press("id:attention-approvals");
  await app.waitFor("id:approval-card-ccccccccccc3");
  expect(app.shows("id:settings-back-btn")).toBe(false);
  await app.press("id:approval-decline-ccccccccccc3");
  await app.waitFor("id:attention-approvals", { state: "gone" });
  await app.press("id:reset-layout-btn");
  await app.waitFor("id:sidebar-collapse-btn");
});

test("the open session's requests show as cards answered by their id, and the sidebar counts them all", async () => {
  const { stubs, app } = await openApp({
    needsSetup: false,
    extraSessions: [otherChat],
    approvals: [
      commandRequest("aaaaaaaaaaa1", "sess-1", "shell · cargo test"),
      { ...commandRequest("bbbbbbbbbbb2", "sess-1", "Edit notes"), kind: "file-change" },
      commandRequest("ccccccccccc3", "sess-2", "shell · rm -rf build"),
    ],
  });
  await app.waitFor("id:approval-card-aaaaaaaaaaa1");
  expect(app.texts()).toContain("Run a command");
  expect(app.texts()).toContain("shell · cargo test");
  expect(app.texts()).toContain("Waits until 2:07 PM");
  expect(app.shows("id:approval-card-ccccccccccc3")).toBe(false);
  // The count is the only text that is a bare number.
  expect(app.texts()).toContain("3");
  expect(app.texts()).toContain("2 waiting");
  expect(app.texts()).toContain("1 waiting");
  expect(app.texts()).toContain("Change files");
  expect(app.shows("id:approval-accept-bbbbbbbbbbb2")).toBe(true);
  expect(app.shows("id:approval-acceptForSession-bbbbbbbbbbb2")).toBe(true);
  expect(app.shows("id:approval-cancel-bbbbbbbbbbb2")).toBe(true);

  await app.press("id:approval-acceptForSession-aaaaaaaaaaa1");
  await app.waitFor("id:approval-card-aaaaaaaaaaa1", { state: "gone" });
  await app.press("id:approval-decline-bbbbbbbbbbb2");
  await app.waitFor("id:approval-cards", { state: "gone" });
  expect(stubs.getApprovalAnswers()).toEqual([
    { id: "aaaaaaaaaaa1", decision: "acceptForSession" },
    { id: "bbbbbbbbbbb2", decision: "decline" },
  ]);
  expect(app.texts()).toContain("1");
  expect(app.texts()).not.toContain("3");
  expect(app.shows("id:session-pending-sess-1")).toBe(false);

  // The sidebar's pending row opens the session the last one waits in.
  await app.press("id:sidebar-pending");
  await app.waitFor("id:approval-card-ccccccccccc3");
  expect(stubs.getLoadedSessions().at(-1)).toBe("sess-2");

  // Answered elsewhere meanwhile: the card goes, and the app says why.
  stubs.answerElsewhere("ccccccccccc3");
  await app.press("id:approval-cancel-ccccccccccc3");
  await app.waitFor("This request no longer waits: it was answered elsewhere or it expired.");
  expect(app.shows("id:approval-card-ccccccccccc3")).toBe(false);
  expect(app.shows("id:sidebar-pending")).toBe(false);
});

test("on a Chinese system a request's card and the pending count are in Chinese", async () => {
  const { app } = await openApp({
    needsSetup: false,
    locale: "zh-CN",
    approvals: [commandRequest("aaaaaaaaaaa1", "sess-1", "shell · cargo test")],
  });
  await app.waitFor("id:approval-card-aaaaaaaaaaa1");
  for (const text of ["运行命令", "等到 14:07", "同意", "本会话内同意", "拒绝", "取消本轮", "待处理", "1 待处理"]) {
    expect(app.texts()).toContain(text);
  }
});

test("the mode picker sets what the session's turns ask for, and says why a harness runs another", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  await app.waitFor("id:mode-picker-btn");
  expect(app.texts()).toContain("Default");
  expect(app.texts()).toContain("Automatic");
  expect(app.shows("id:composer-mode-notice")).toBe(false);

  // Opening the picker changes nothing.
  await app.press("id:mode-picker-btn");
  await app.waitFor("id:mode-picker-popover");
  expect(stubs.getHarnessUpdates()).toEqual([]);
  for (const text of [
    "Approval required",
    "Auto-accept edits",
    "Full access",
    "Edits inside the workspace run; commands ask first.",
    "In every mode, an external agent decides which of its actions to ask about and may edit files or run commands without asking, even in Plan. MiuMiu answers only what it asks, by this mode; the rest never reaches you.",
  ]) {
    expect(app.texts()).toContain(text);
  }
  expect(app.shows("id:mode-picker-agents")).toBe(true);

  await app.press("id:mode-option-auto");
  await app.waitFor("builtin can't run Auto, so turns here run at Approval required.");
  expect(stubs.getHarnessUpdates()).toEqual([{ runtime_mode: "auto" }]);
  expect(stubs.getCandidateSelections().at(-1)).toEqual({ preference: null, runtime_mode: "auto", interaction_mode: null });

  await app.press("id:mode-picker-btn");
  await app.press("id:mode-plan-toggle");
  await app.waitFor("Plan · Auto");
  // Back to each harness's own default: the setting is cleared, not set to full access.
  await app.press("id:mode-option-default");
  await app.waitFor("id:composer-mode-notice", { state: "gone" });
  expect(app.texts()).toContain("Plan · Default");
  expect(stubs.getHarnessUpdates()).toEqual([{ runtime_mode: "auto" }, { interaction_mode: "plan" }, { runtime_mode: null }]);
});

test("the harness picker lists each harness and why one cannot run, and sets the session's preference", async () => {
  const { stubs, app } = await openApp({ needsSetup: false });
  await app.press("id:harness-picker-btn");
  await app.waitFor("id:harness-picker-popover");
  for (const text of [
    "Routing chooses for each turn.",
    "builtin",
    "Available",
    "claude",
    "reviewer",
    "Only reads: runs in Plan",
    "codex",
    "Unavailable: Codex 0.179.0 or later is required, got 0.178.0",
  ]) {
    expect(app.texts()).toContain(text);
  }
  expect(app.enabled("id:harness-option-codex")).toBe(false);
  expect(stubs.getHarnessUpdates()).toEqual([]);

  await app.press("id:harness-option-reviewer");
  await app.waitFor("reviewer only reads, so turns here run in Plan.");
  expect(stubs.getHarnessUpdates()).toEqual([{ preference: "reviewer" }]);
  expect(app.shows("id:harness-picker-popover")).toBe(false);

  await app.press("id:harness-picker-btn");
  await app.press("id:harness-option-auto");
  await app.waitFor("id:composer-mode-notice", { state: "gone" });
  expect(app.texts()).toContain("Automatic");
  expect(stubs.getHarnessUpdates().at(-1)).toEqual({ preference: null });
});

test("on a Chinese system the session's mode and why it falls back are in Chinese", async () => {
  const { app } = await openApp({ needsSetup: false, locale: "zh-CN", harnessSettings: { runtime_mode: "auto" } });
  await app.waitFor("builtin 跑不了「自动」，这里的轮次按「需要审批」运行。");
  expect(app.texts()).toContain("自动选择");
  await app.press("id:mode-picker-btn");
  for (const text of [
    "运行模式",
    "默认",
    "需要审批",
    "自动接受编辑",
    "完全访问",
    "计划",
    "在任何模式下，外部 agent 都自己决定哪些操作要问，可能不问就改文件、跑命令，计划模式也一样。MiuMiu 只回答它问的，按这里选的模式；其余的不会到你这里。",
  ]) {
    expect(app.texts()).toContain(text);
  }
});

test("a turn waiting for reconciliation shows a card that records how the owner says it ended", async () => {
  const key = { run_id: "run-doubt", attempt_id: "a-1", fence: 1 };
  const { stubs, app } = await openApp({
    needsSetup: false,
    awaitingReconciliation: [{ key, child: false }],
  });
  await app.waitFor("id:reconcile-card");
  expect(app.texts()).toContain("Reconcile 1");
  expect(app.texts()).toContain("How did this turn end?");
  // Nothing is recorded without what the owner checked.
  expect(app.enabled("id:reconcile-failed")).toBe(false);
  await app.type("id:reconcile-evidence-input", "The file is unchanged");
  expect(app.enabled("id:reconcile-failed")).toBe(true);

  await app.press("id:reconcile-settled");
  await app.waitFor("Couldn't record this outcome: the attempt has no answer to keep, so it cannot be reconciled as settled");
  expect(app.shows("id:reconcile-card")).toBe(true);
  await app.press("id:reconcile-failed");
  await app.waitFor("id:reconcile-card", { state: "gone" });
  expect(stubs.getReconciliations()).toEqual([
    { key, outcome: "settled", evidence: "The file is unchanged" },
    { key, outcome: "failed", evidence: "The file is unchanged" },
  ]);
});

test("the card for the next attempt waiting starts without what was written for the one before", async () => {
  // A delegated child's attempt waits ahead of the turn that delegated it, and the card says
  // so: once the owner reconciles the child, the view names the turn, and the card is about
  // the turn alone.
  const child = { run_id: "child-run-1", attempt_id: "a-child", fence: 1 };
  const parent = { run_id: "run-parent", attempt_id: "a-parent", fence: 1 };
  const { stubs, app } = await openApp({
    needsSetup: false,
    awaitingReconciliation: [
      { key: child, child: true },
      { key: parent, child: false },
    ],
  });
  await app.waitFor("How did the delegated sub-agent end?");
  expect(app.texts()).not.toContain("How did this turn end?");
  await app.type("id:reconcile-evidence-input", "The sub-agent wrote nothing");
  await app.press("id:reconcile-failed");

  await app.waitFor("How did this turn end?");
  expect(app.texts()).not.toContain("How did the delegated sub-agent end?");
  expect(app.value("id:reconcile-evidence-input")).toBe("");
  expect(app.enabled("id:reconcile-failed")).toBe(false);
  await app.type("id:reconcile-evidence-input", "The turn changed nothing either");
  await app.press("id:reconcile-failed");
  await app.waitFor("id:reconcile-card", { state: "gone" });
  expect(stubs.getReconciliations()).toEqual([
    { key: child, outcome: "failed", evidence: "The sub-agent wrote nothing" },
    { key: parent, outcome: "failed", evidence: "The turn changed nothing either" },
  ]);
});

test("a session that waits on no attempt shows no reconciliation card", async () => {
  const { app } = await openApp({ needsSetup: false });
  await app.waitFor("id:mode-picker-btn");
  expect(app.shows("id:reconcile-card")).toBe(false);
});

test("on a Chinese system the reconciliation card is in Chinese", async () => {
  const { app } = await openApp({
    needsSetup: false,
    locale: "zh-CN",
    awaitingReconciliation: [{ key: { run_id: "run-doubt", attempt_id: "a-1", fence: 1 }, child: false }],
  });
  await app.waitFor("id:reconcile-card");
  for (const text of ["这一轮最后怎样了？", "已完成", "已失败", "已取消"]) {
    expect(app.texts()).toContain(text);
  }
});

// A held reply as src/daemon/harness.rs serializes `awaiting_projection`, and a message queued
// behind it before the app opened (`queued[]`, with what the daemon gives back on withdraw: the
// typed text and its attachments).
const heldReply = {
  key: { run_id: "run-held", attempt_id: "attempt-1", fence: 2 },
  failed: 3,
  allowed: 12,
  next_try_at_ms: Date.now() + 90_000,
  tried_at_ms: Date.now() - 5_000,
  abandoning: false,
  last_error: "harness run record missing at <path>",
};
const queuedBefore = {
  receipt: { sessionId: "sess-1", messageId: "msg-earlier", requestId: "req-earlier", sequence: 4, kind: "followup", delivery: { phase: "pending" } },
  waits_for: { kind: "projection", ...heldReply },
  text: "What about the second file?",
};

test("a previous reply that waits to be saved shows a card that tries it now or stops waiting by its key", async () => {
  const { stubs, app } = await openApp({ needsSetup: false, awaitingProjection: heldReply, queued: [queuedBefore] });
  await app.waitFor("id:projection-card");
  expect(app.texts()).toContain("Unsaved replies 1");
  expect(app.texts()).toContain("Queued 1");
  expect(app.texts()).toContain("The previous reply isn't saved yet");
  expect(app.texts().some((text) => text.includes("3 of 12 tries failed"))).toBe(true);
  expect(app.texts()).toContain("Last error: harness run record missing at <path>");
  expect(app.texts()).toContain("Stop waiting ends that turn without its reply; the waiting message then starts.");

  await app.press("id:projection-retry-now");
  await app.waitUntil(() => stubs.getProjectionActions().length === 1);
  expect(app.shows("id:projection-card")).toBe(true);
  await app.press("id:projection-abandon");
  await app.waitFor("id:projection-card", { state: "gone" });
  expect(stubs.getProjectionActions()).toEqual([
    { action: "retry", key: heldReply.key },
    { action: "abandon", key: heldReply.key },
  ]);
});

test("stopping the wait for a reply already in the conversation says so", async () => {
  const { app } = await openApp({ needsSetup: false, awaitingProjection: heldReply, queued: [queuedBefore], replyAlreadyShown: true });
  await app.waitFor("id:projection-card");
  await app.press("id:projection-abandon");
  await app.waitFor("That reply is already in the conversation.");
});

test("a message queued before a relaunch shows as a row, and withdrawing it puts its text back", async () => {
  const { stubs, app } = await openApp({ needsSetup: false, awaitingProjection: heldReply, queued: [queuedBefore] });
  await app.waitFor("id:queued-input");
  expect(app.texts()).toContain("A message you sent waits to start");
  expect(app.texts()).toContain("Waiting for the previous reply to be saved");
  await app.press("id:queued-input-withdraw");
  await app.waitFor("id:queued-input", { state: "gone" });
  expect(stubs.getWithdrawals()).toEqual(["msg-earlier"]);
  expect(app.value("id:composer-input")).toBe("What about the second file?");
});

// Attachments as the daemon gives them back on withdraw: by the path it resolved, with their names.
const queuedAttachments = [
  { path: "/Users/me/Downloads/q3 (final).pdf", name: "q3 (final).pdf", mimeType: "application/pdf", isImage: false },
  { path: "/Users/me/Downloads/chart.png", name: "chart.png", mimeType: "image/png", isImage: true },
];

test("withdrawing a message puts its attachments back with its text", async () => {
  const withAttachments = { ...queuedBefore, text: "compare these", attachments: queuedAttachments };
  const { app } = await openApp({ needsSetup: false, awaitingProjection: heldReply, queued: [withAttachments] });
  await app.waitFor("id:queued-input");
  await app.press("id:queued-input-withdraw");
  await app.waitFor("id:queued-input", { state: "gone" });
  expect(app.value("id:composer-input")).toBe("compare these");
  expect(app.shows("id:pending-attachment-q3 (final).pdf")).toBe(true);
  expect(app.shows("id:pending-attachment-chart.png")).toBe(true);
});

test("withdrawing a message that was only attachments puts them back with no text", async () => {
  const onlyAttachments = { ...queuedBefore, text: "", attachments: queuedAttachments.slice(0, 1) };
  const { app } = await openApp({ needsSetup: false, awaitingProjection: heldReply, queued: [onlyAttachments] });
  await app.waitFor("id:queued-input");
  await app.press("id:queued-input-withdraw");
  await app.waitFor("id:queued-input", { state: "gone" });
  expect(app.value("id:composer-input")).toBe("");
  expect(app.shows("id:pending-attachment-q3 (final).pdf")).toBe(true);
});

test("a message withdrawn while a draft is in the composer comes back after the draft", async () => {
  const { app } = await openApp({ needsSetup: false, awaitingProjection: heldReply, queued: [queuedBefore] });
  await app.waitFor("id:queued-input");
  await app.type("id:composer-input", "A new thought");
  await app.press("id:queued-input-withdraw");
  await app.waitFor("id:queued-input", { state: "gone" });
  expect(app.value("id:composer-input")).toBe("A new thought\n\nWhat about the second file?");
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
      if (method === "GET") throw new Error("HTTP 404: absent");
      if (method === "DELETE") deletes.push(path);
      return JSON.stringify({ revision: method === "PUT" ? 1 : 2 });
    },
    approvals: [commandRequest("aaaaaaaaaaa1", "sess-1", "shell · cargo test")],
    keymap: [{ bindings: {
      "mod+shift+0": null, "mod+k": null, "mod+j": "miumiu::OpenMemories",
    } }],
  });
  await app.waitFor("id:attention-approvals");
  await app.keyboard.press("mod+k");
  expect(app.shows("id:command-palette")).toBe(false);
  await app.keyboard.press("mod+j");
  await app.waitFor("id:memories-back-btn");
  expect(app.shows("id:composer-input")).toBe(false);
  expect(app.shows("id:attention-approvals")).toBe(true);
  await app.wait(600);
  await app.keyboard.press("mod+shift+0");
  await app.waitFor("id:composer-input");
  expect(deletes).toEqual(["/v1/desktop/layout?expectedRevision=1"]);
  await app.keyboard.press("mod+j");
  expect(app.shows("id:memories-back-btn")).toBe(false);
  await app.keyboard.press("mod+k");
  await app.waitFor("id:command-palette");
  await app.keyboard.press("escape");
  expect(stubs.getSettingsUpdates()).toEqual([]);
  await app.press("id:memories-btn");
  await app.waitFor("id:memories-back-btn");
  await app.press("id:attention-approvals");
  await app.waitFor("id:approval-card-aaaaaaaaaaa1");
  await app.press("id:approval-accept-aaaaaaaaaaa1");
  await app.waitFor("id:attention-approvals", { state: "gone" });
  expect(stubs.getApprovalAnswers()).toEqual([{ id: "aaaaaaaaaaa1", decision: "accept" }]);
});

test("the approval strip selects chat behind the memories tab", async () => {
  const { app } = await openApp({
    needsSetup: false,
    approvals: [commandRequest("aaaaaaaaaaa1", "sess-1", "shell · cargo test")],
  });
  await app.waitFor("id:attention-approvals");
  await app.press("id:memories-btn");
  await app.waitFor("id:memories-back-btn");
  expect(app.shows("id:composer-input")).toBe(false);
  await app.press("id:attention-approvals");
  await app.waitFor("id:approval-card-aaaaaaaaaaa1");
  await app.press("id:tab-memories");
  await app.waitFor("id:memories-back-btn");
});

test("layout 404 stays unwritten, restart restores the edit, and conflict adopts the server", async () => {
  let record: Record<string, unknown> | null = null;
  const reviseElsewhere = () => { record = { ...record, revision: 2 }; };
  const requests: string[] = [];
  const opts: StubOptions = {
    needsSetup: false,
    layoutRequest(method, path, body) {
      requests.push(method);
      if (method === "GET") {
        if (!record) throw new Error("HTTP 404: absent");
        return JSON.stringify(record);
      }
      if (method === "DELETE") {
        expect(path).toBe("/v1/desktop/layout?expectedRevision=2");
        record = null;
        return JSON.stringify({ revision: 3 });
      }
      if (body.expectedRevision !== (record?.revision ?? 0)) throw new Error("HTTP 409: stale");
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
        if (failed) throw new Error("HTTP 503: offline");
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
