import { expect, open, test } from "nsh/test";

function createNativeStubs(opts: {
  needsSetup: boolean;
  unconfigured?: boolean;
  authenticatedWithoutRoute?: boolean;
  bootstrapChatRoute?: { provider: string; model: string; reasoningEffort?: string | null };
  settingsChatRoute?: { provider: string; model: string; reasoningEffort?: string | null };
}) {
  let needsSetup = opts.needsSetup;
  let submittedSetup: Record<string, unknown> | null = null;
  let skippedSetup = false;
  const sentMessages: { sessionId: string; text: string; attachments?: unknown[] }[] = [];
  const unconfigured = Boolean(opts.unconfigured);
  const authenticated = !unconfigured;
  const hasInitialRoute = authenticated && !opts.authenticatedWithoutRoute;

  const bootstrap = {
    apiVersion: 2,
    processId: 1,
    bundleName: "standard",
    compiledFeatures: ["bundle-standard"],
    dataRoot: "/tmp/miumiu-test",
    workspaceRoot: "/tmp/miumiu-ws",
    defaultSessionId: "sess-default",
    featureSnapshot: { activeBundle: "standard", modules: [] },
    tools: [],
    projects: [],
    sessions: [
      {
        session_id: "sess-default",
        title: "New Chat",
        preview: "",
        source: "chat",
        status: "idle",
        turn_count: 0,
        created_at_ts: 1000,
        updated_at_ts: 1000,
        project_id: null,
      },
    ],
    tasks: [],
    subAgents: [],
    providers: [
      {
        id: "openai",
        keySource: authenticated ? "Config" : "None",
        enabled: true,
        authenticated,
        modelCount: 2,
      },
    ],
    models: [
      {
        info: {
          id: "gpt-4o",
          provider: "openai",
          name: "GPT-4o",
          limit: { context: 128000, output: 16384 },
          capabilities: {
            tools: true,
            reasoning: false,
            attachment: true,
            modalities: { input: ["text", "image"], output: ["text"] },
          },
        },
        source: "catalog",
        selectable: authenticated,
      },
      {
        info: {
          id: "gpt-4.1",
          provider: "openai",
          name: "GPT-4.1",
          limit: { context: 128000, output: 16384 },
          capabilities: {
            tools: true,
            reasoning: true,
            attachment: true,
            modalities: { input: ["text", "image"], output: ["text"] },
          },
        },
        source: "catalog",
        selectable: authenticated,
      },
    ],
    chatRoute: hasInitialRoute
      ? (opts.bootstrapChatRoute ?? { provider: "openai", model: "gpt-4o" })
      : null,
    metrics: { totalTurns: 0, totalToolCalls: 0, totalTokens: 0 },
    mcp: [],
    skills: [],
    workflows: [],
    rhaiWorkflows: [],
  };

  const settings = {
    appearance: "system",
    workspaceRoot: "/tmp/miumiu-ws",
    chatRoute: hasInitialRoute
      ? (opts.settingsChatRoute ?? { provider: "openai", model: "gpt-4o" })
      : null,
    providers: [
      {
        id: "openai",
        label: "OpenAI",
        usesSubscription: false,
        defaultBaseUrl: "https://api.openai.com/v1",
        defaultModel: "gpt-4o",
        baseUrl: unconfigured ? null : "https://api.openai.com/v1",
        hasApiKey: authenticated,
        apiKeyMasked: authenticated ? "sk-****" : null,
        enabled: true,
        authenticated,
        keySource: authenticated ? "Config" : "None",
      },
    ],
    dataRoot: "/tmp/miumiu-test",
  };

  const modules = {
    "miumiu/native": {
      "MiuMiuNative.getLaunchState": () =>
        JSON.stringify({
          needsSetup,
          appearance: "system",
          dataRoot: "/tmp/miumiu-test",
          setupProviders: [
            {
              id: "openai",
              label: "OpenAI",
              usesSubscription: false,
              defaultBaseUrl: "https://api.openai.com/v1",
              defaultModel: "gpt-4o",
            },
          ],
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
      "MiuMiuNative.connectBootstrap": () =>
        JSON.stringify({ bootstrap, settings }),
      "MiuMiuNative.loadSession": (sessionId: string) =>
        JSON.stringify({
          sessionId,
          turns: [],
          tools: [],
          nextCursor: null,
        }),
      "MiuMiuNative.listWorkspaceFiles": () =>
        JSON.stringify({ files: ["README.md"] }),
      "MiuMiuNative.subscribeEvents": () => null,
      "MiuMiuNative.readImageDataUrl": () => null,
      "MiuMiuNative.sendMessage": (
        sessionId: string,
        payloadJson: string,
        onEvent: (evJson: string) => void,
      ) => {
        const payload = JSON.parse(payloadJson) as {
          text: string;
          attachments?: unknown[];
        };
        sentMessages.push({ sessionId, ...payload });
        onEvent(JSON.stringify({ type: "done", requestId: "req-1" }));
        return JSON.stringify({ requestId: "req-1", replay: false });
      },
      "MiuMiuNative.setChatRoute": (payloadJson: string) => {
        const nextRoute = JSON.parse(payloadJson) as {
          provider: string;
          model: string;
          reasoningEffort?: string | null;
        };
        bootstrap.chatRoute = nextRoute;
        settings.chatRoute = nextRoute;
        return JSON.stringify({ ok: true, route: nextRoute });
      },
      "MiuMiuNative.updateSettings": (payloadJson: string) => {
        const req = JSON.parse(payloadJson) as {
          appearance?: string;
          workspaceRoot?: string;
          chatRoute?: { provider: string; model: string; reasoningEffort?: string | null };
          providers?: Record<string, { apiKey?: string; baseUrl?: string | null }>;
        };
        if (req.appearance) {
          settings.appearance = req.appearance;
        }
        const openaiPatch = req.providers?.openai;
        if (openaiPatch?.apiKey) {
          settings.providers[0].hasApiKey = true;
          settings.providers[0].authenticated = true;
          settings.providers[0].apiKeyMasked = "••••key";
          settings.providers[0].keySource = "Config";
          bootstrap.providers[0].authenticated = true;
          bootstrap.providers[0].keySource = "Config";
          for (const m of bootstrap.models) {
            m.selectable = true;
          }
          if (!bootstrap.chatRoute && !req.chatRoute) {
            const autoRoute = { provider: "openai", model: "gpt-4o" };
            bootstrap.chatRoute = autoRoute;
            settings.chatRoute = autoRoute;
          }
        }
        if (req.chatRoute) {
          bootstrap.chatRoute = req.chatRoute;
          settings.chatRoute = req.chatRoute;
        }
        return JSON.stringify({
          saved: true,
          restartRequired: Boolean(req.workspaceRoot && req.workspaceRoot !== settings.workspaceRoot),
          settings,
        });
      },
    },
  };

  return {
    modules,
    getSubmittedSetup: () => submittedSetup,
    wasSetupSkipped: () => skippedSetup,
    getSentMessages: () => sentMessages,
  };
}

test("onboarding submits setup and enters workspace", async () => {
  const stubs = createNativeStubs({ needsSetup: true });
  const app = await open("./App.tsx", {
    width: 1280,
    height: 800,
    platform: "macos",
    modules: stubs.modules,
  });

  await app.waitFor("Welcome to MiuMiu");
  await app.type("id:onboarding-apikey-input", "sk-test-key");
  await app.press("id:onboarding-submit-btn");
  await app.waitFor("id:new-chat-btn");

  const submitted = stubs.getSubmittedSetup();
  expect(submitted).not.toBeNull();
  expect(submitted?.provider).toBe("openai");
  expect(submitted?.apiKey).toBe("sk-test-key");
  expect(app.texts()).toContain("New Chat");
  expect(app.texts()).toContain("Settings");
});

test("ready workspace renders sidebar, toggles inspector, and opens settings", async () => {
  const stubs = createNativeStubs({ needsSetup: false });
  const app = await open("./App.tsx", {
    width: 1280,
    height: 800,
    platform: "macos",
    modules: stubs.modules,
  });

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
  const stubs = createNativeStubs({
    needsSetup: false,
    bootstrapChatRoute: { provider: "openai", model: "gpt-4.1", reasoningEffort: "high" },
    settingsChatRoute: { provider: "openai", model: "gpt-4o" },
  });
  const app = await open("./App.tsx", {
    width: 1280,
    height: 800,
    platform: "macos",
    modules: stubs.modules,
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
  const stubs = createNativeStubs({ needsSetup: true, unconfigured: true });
  const app = await open("./App.tsx", {
    width: 1280,
    height: 800,
    platform: "macos",
    modules: stubs.modules,
  });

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
  const stubs = createNativeStubs({
    needsSetup: true,
    authenticatedWithoutRoute: true,
  });
  const app = await open("./App.tsx", {
    width: 1280,
    height: 800,
    platform: "macos",
    modules: stubs.modules,
  });

  await app.waitFor("Welcome to MiuMiu");
  await app.press("id:onboarding-skip-btn");
  await app.waitFor("id:open-settings-cta");

  expect(stubs.wasSetupSkipped()).toBe(true);
  expect(app.texts()).toContain("Select model");
  expect(app.texts()).not.toContain("GPT-4o");
  expect(app.texts()).not.toContain("GPT-4.1");

  await app.type("id:composer-input", "Hello before route");
  await app.press("id:send-btn");
  await app.waitFor(
    "No chat model selected yet. Choose a model below or set a default in Settings.",
  );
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
