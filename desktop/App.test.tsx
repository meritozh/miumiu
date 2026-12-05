import { expect, open, test } from "nsh/test";

function createNativeStubs(opts: {
  needsSetup: boolean;
  bootstrapChatRoute?: { provider: string; model: string; reasoningEffort?: string | null };
  settingsChatRoute?: { provider: string; model: string; reasoningEffort?: string | null };
}) {
  let needsSetup = opts.needsSetup;
  let submittedSetup: Record<string, unknown> | null = null;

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
        keySource: "Config",
        enabled: true,
        authenticated: true,
        modelCount: 1,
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
        selectable: true,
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
        selectable: true,
      },
    ],
    chatRoute: opts.bootstrapChatRoute ?? { provider: "openai", model: "gpt-4o" },
    metrics: { totalTurns: 0, totalToolCalls: 0, totalTokens: 0 },
    mcp: [],
    skills: [],
    workflows: [],
    rhaiWorkflows: [],
  };

  const settings = {
    appearance: "system",
    workspaceRoot: "/tmp/miumiu-ws",
    chatRoute: opts.settingsChatRoute ?? { provider: "openai", model: "gpt-4o" },
    providers: [
      {
        id: "openai",
        baseUrl: "https://api.openai.com/v1",
        hasApiKey: true,
        apiKeyMasked: "sk-****",
        enabled: true,
        authenticated: true,
        keySource: "Config",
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
      "MiuMiuNative.updateSettings": () =>
        JSON.stringify({
          saved: true,
          restartRequired: false,
          settings,
        }),
    },
  };

  return {
    modules,
    getSubmittedSetup: () => submittedSetup,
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
