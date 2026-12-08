import { expect, open, test } from "nsh/test";

interface StubOptions {
  needsSetup: boolean;
  unconfigured?: boolean;
  authenticatedWithoutRoute?: boolean;
  bootstrapChatRoute?: { provider: string; model: string; reasoningEffort?: string | null } | null;
  settingsChatRoute?: { provider: string; model: string; reasoningEffort?: string | null } | null;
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
  const sentMessages: { sessionId: string; text: string; attachments?: unknown[] }[] = [];
  const authenticated = !opts.unconfigured;
  const route = opts.unconfigured || opts.authenticatedWithoutRoute ? null : { provider: "openai", model: "gpt-4o" };

  const bootstrap = {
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
    ],
    providers: [{ id: "openai", keySource: authenticated ? "Config" : "None", enabled: true, authenticated, modelCount: 2 }],
    models: [makeModel("gpt-4o", "GPT-4o", authenticated), makeModel("gpt-4.1", "GPT-4.1", authenticated)],
    chatRoute: opts.bootstrapChatRoute !== undefined ? opts.bootstrapChatRoute : route,
  };

  const settings = {
    appearance: "system",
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
      const req = body as {
        appearance?: string;
        workspaceRoot?: string;
        chatRoute?: { provider: string; model: string; reasoningEffort?: string | null };
        providers?: Record<string, { apiKey?: string }>;
      };
      if (req.appearance) settings.appearance = req.appearance;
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
        "MiuMiuNative.loadSession": (sessionId: string) => JSON.stringify({ sessionId, turns: [] }),
        "MiuMiuNative.subscribeEvents": () => null,
        "MiuMiuNative.readImageDataUrl": () => null,
        "MiuMiuNative.sendMessage": (sessionId: string, payloadJson: string, onEvent: (ev: string) => void) => {
          const payload = JSON.parse(payloadJson) as { text: string; attachments?: unknown[] };
          sentMessages.push({ sessionId, ...payload });
          onEvent(JSON.stringify({ type: "done", requestId: "req-1" }));
          return JSON.stringify({ requestId: "req-1", replay: false });
        },
      },
    },
    getSubmittedSetup: () => submittedSetup,
    wasSetupSkipped: () => skippedSetup,
    getSentMessages: () => sentMessages,
  };
}

async function openApp(opts: StubOptions) {
  const stubs = createNativeStubs(opts);
  const app = await open("./App.tsx", {
    width: 1280,
    height: 800,
    platform: "macos",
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
