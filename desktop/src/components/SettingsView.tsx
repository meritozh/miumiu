import { effect, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { bridge } from "../bridge";
import {
  appearance,
  chatRoute,
  formatReasoningEffort,
  saveSettingsPatch,
  settingsOpen,
  settingsSnapshot,
  updateAppearance,
  workspaceRoot,
} from "../store";
import type {
  AppearanceMode,
  ProviderSettingsPatch,
  ProviderSettingsView,
  ReasoningEffort,
} from "../types";

const APPEARANCE_MODES: { value: AppearanceMode; label: string }[] = [
  { value: "system", label: "System" },
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
];

export function SettingsView() {
  const wsDraft = signal("");
  const apiKeyDrafts = signal<Record<string, string>>({});
  const baseUrlDrafts = signal<Record<string, string>>({});
  const defaultProviderDraft = signal("");
  const defaultModelDraft = signal("");
  const routeDirty = signal(false);
  const saving = signal(false);
  const statusBanner = signal<string | null>(null);

  effect(() => {
    const snap = settingsSnapshot();
    wsDraft.set(snap?.workspaceRoot ?? workspaceRoot());
    const urls: Record<string, string> = {};
    for (const p of snap?.providers ?? []) {
      urls[p.id] = p.baseUrl ?? "";
    }
    baseUrlDrafts.set(urls);
    apiKeyDrafts.set({});
    defaultProviderDraft.set(snap?.chatRoute?.provider ?? "");
    defaultModelDraft.set(snap?.chatRoute?.model ?? "");
    routeDirty.set(false);
  });

  const handleBrowseWorkspace = async () => {
    const picked = await bridge.pickFolder();
    if (picked) wsDraft.set(picked);
  };

  const handleSelectDefaultProvider = (p: ProviderSettingsView) => {
    const prevProvider = (settingsSnapshot()?.providers ?? []).find(
      (item) => item.id === defaultProviderDraft(),
    );
    const prevDefaultModel = prevProvider?.defaultModel ?? "";
    const currentModel = defaultModelDraft().trim();
    defaultProviderDraft.set(p.id);
    if (!currentModel || currentModel === prevDefaultModel) {
      defaultModelDraft.set(p.defaultModel ?? "");
    }
    routeDirty.set(true);
  };

  const handleSave = async () => {
    if (saving()) return;
    saving.set(true);
    statusBanner.set(null);
    try {
      const patchProviders: Record<string, ProviderSettingsPatch> = {};
      const keys = apiKeyDrafts();
      const urls = baseUrlDrafts();
      const snap = settingsSnapshot();
      for (const p of snap?.providers ?? []) {
        const nextKey = keys[p.id]?.trim();
        const nextUrl = urls[p.id]?.trim() ?? "";
        const oldUrl = p.baseUrl ?? "";
        const patch: ProviderSettingsPatch = {};
        if (nextKey) patch.apiKey = nextKey;
        if (nextUrl !== oldUrl) patch.baseUrl = nextUrl || null;
        if (patch.apiKey !== undefined || patch.baseUrl !== undefined) {
          patchProviders[p.id] = patch;
        }
      }

      const baselineWs = snap?.workspaceRoot ?? workspaceRoot();
      const nextWs = wsDraft().trim();
      const savePayload: {
        appearance: AppearanceMode;
        workspaceRoot?: string;
        chatRoute?: {
          provider: string;
          model: string;
          reasoningEffort?: ReasoningEffort | null;
        };
        providers: Record<string, ProviderSettingsPatch>;
      } = {
        appearance: appearance(),
        providers: patchProviders,
      };
      if (nextWs && nextWs !== baselineWs) {
        savePayload.workspaceRoot = nextWs;
      }
      const chosenProvider = defaultProviderDraft().trim();
      const chosenModel = defaultModelDraft().trim();
      if (routeDirty() && chosenProvider && chosenModel) {
        savePayload.chatRoute = {
          provider: chosenProvider,
          model: chosenModel,
        };
      }

      const res = await saveSettingsPatch(savePayload);
      if (res) {
        apiKeyDrafts.set({});
        statusBanner.set(
          res.restartRequired
            ? "Settings saved. Restart the daemon to apply workspace folder updates."
            : "Settings saved.",
        );
      }
    } finally {
      saving.set(false);
    }
  };

  return (
    <Scroll class="flex-1 bg-background" contentClass="px-8 py-6" scrollbar={true}>
      <View class="w-full max-w-[720px] self-center gap-6">
        <View class="flex-row items-center justify-between">
          <View>
            <Text class="text-[20px] font-semibold text-foreground">
              Settings
            </Text>
            <Text class="text-[12px] text-muted-foreground mt-0.5">
              Appearance, default workspace, and provider credentials
            </Text>
          </View>
          <View
            testID="settings-back-btn"
            role="button"
            accessibilityLabel="Back to Chat"
            class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
            onPress={() => settingsOpen.set(false)}
          >
            <Text class="text-[13px] font-medium text-foreground">
              Back to Chat
            </Text>
          </View>
        </View>

        <If when={statusBanner()}>
          {(banner) => (
            <View
              testID="settings-status-banner"
              class="rounded-xl border border-primary/40 bg-primary/10 px-4 py-2.5"
            >
              <Text class="text-[13px] text-foreground">{banner()}</Text>
            </View>
          )}
        </If>

        {/* Appearance Section */}
        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">
            Appearance
          </Text>
          <View class="flex-row items-center gap-1.5 rounded-xl bg-secondary p-1 self-start">
            <Each of={APPEARANCE_MODES} key={(m) => m.value}>
              {(mode) => {
                const active = () => appearance() === mode().value;
                return (
                  <View
                    testID={`appearance-${mode().value}`}
                    role="button"
                    accessibilityLabel={`Appearance ${mode().label}`}
                    class={`px-4 py-1.5 rounded-lg ${
                      active()
                        ? "bg-[#007AFF] dark:bg-[#0A84FF]"
                        : "hover:bg-background/60"
                    }`}
                    onPress={() => void updateAppearance(mode().value)}
                  >
                    <Text
                      class={`text-[13px] font-medium ${
                        active() ? "text-white" : "text-foreground"
                      }`}
                    >
                      {mode().label}
                    </Text>
                  </View>
                );
              }}
            </Each>
          </View>
        </View>

        {/* Default Workspace & Route */}
        <View class="rounded-2xl border border-border bg-card p-4 gap-4">
          <Text class="text-[14px] font-semibold text-foreground">
            Workspace & Model Default
          </Text>
          <View class="gap-1.5">
            <Text class="text-[12px] font-medium text-muted-foreground">
              Default Workspace Folder
            </Text>
            <View class="flex-row items-center gap-2">
              <Input
                testID="settings-workspace-input"
                value={wsDraft()}
                onChange={(e) => wsDraft.set(e.value)}
                class="flex-1 rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
              />
              <View
                testID="settings-browse-workspace-btn"
                role="button"
                accessibilityLabel="Browse default workspace"
                class="rounded-lg border border-border bg-secondary px-3 py-2 hover:bg-accent"
                onPress={() => void handleBrowseWorkspace()}
              >
                <Text class="text-[12px] font-medium text-foreground">
                  Browse
                </Text>
              </View>
            </View>
          </View>
          <If
            when={chatRoute()}
            else={
              <Text class="text-[12px] text-muted-foreground">
                No default model configured yet.
              </Text>
            }
          >
            {(route) => (
              <Text class="text-[12px] text-muted-foreground">
                Active route: {route().provider} / {route().model}
                {route().reasoningEffort
                  ? ` (${formatReasoningEffort(route().reasoningEffort)})`
                  : ""}
              </Text>
            )}
          </If>
          <View class="gap-1.5">
            <Text class="text-[12px] font-medium text-muted-foreground">
              Default Provider
            </Text>
            <View class="flex-row flex-wrap gap-1.5">
              <Each of={settingsSnapshot()?.providers ?? []} key={(p) => p.id}>
                {(p) => {
                  const active = () => defaultProviderDraft() === p().id;
                  return (
                    <View
                      testID={`settings-route-provider-${p().id}`}
                      role="button"
                      accessibilityLabel={`Default provider ${p().label || p().id}`}
                      class={`rounded-lg border px-3 py-1.5 ${
                        active()
                          ? "border-[#007AFF] bg-[#007AFF] dark:border-[#0A84FF] dark:bg-[#0A84FF]"
                          : "border-border bg-background hover:bg-secondary"
                      }`}
                      onPress={() => handleSelectDefaultProvider(p())}
                    >
                      <Text
                        class={`text-[12px] font-medium ${
                          active() ? "text-white" : "text-foreground"
                        }`}
                      >
                        {p().label || p().id}
                      </Text>
                    </View>
                  );
                }}
              </Each>
            </View>
          </View>
          <View class="gap-1.5">
            <Text class="text-[12px] font-medium text-muted-foreground">
              Default Model
            </Text>
            <Input
              testID="settings-default-model-input"
              placeholder="Select a provider or enter model ID..."
              value={defaultModelDraft()}
              onChange={(e) => {
                defaultModelDraft.set(e.value);
                routeDirty.set(true);
              }}
              class="rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
            />
          </View>
        </View>

        {/* Providers Configuration */}
        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">
            Providers
          </Text>
          <Each of={settingsSnapshot()?.providers ?? []} key={(p) => p.id}>
            {(prov) => (
              <View class="rounded-xl border border-border bg-background p-3 gap-2">
                <View class="flex-row items-center justify-between">
                  <Text class="text-[13px] font-semibold text-foreground">
                    {prov().label || prov().id}
                  </Text>
                  <Text class="text-[11px] text-muted-foreground">
                    {prov().authenticated
                      ? prov().apiKeyMasked || "Authenticated"
                      : "Not configured"}
                  </Text>
                </View>
                <If
                  when={prov().usesSubscription}
                  else={
                    <View class="gap-2">
                      <View class="gap-1">
                        <Text class="text-[11px] text-muted-foreground">
                          API Key (leave blank to keep current)
                        </Text>
                        <Input
                          testID={`provider-key-${prov().id}`}
                          masked={true}
                          placeholder={prov().apiKeyMasked || "Enter API key..."}
                          value={apiKeyDrafts()[prov().id] ?? ""}
                          onChange={(e) =>
                            apiKeyDrafts.update((prev) => ({
                              ...prev,
                              [prov().id]: e.value,
                            }))
                          }
                          class="rounded-lg border border-input bg-card px-2.5 py-1.5 text-[12px] text-foreground"
                        />
                      </View>
                      <View class="gap-1">
                        <Text class="text-[11px] text-muted-foreground">
                          Base URL
                        </Text>
                        <Input
                          testID={`provider-url-${prov().id}`}
                          placeholder={prov().defaultBaseUrl || "https://..."}
                          value={baseUrlDrafts()[prov().id] ?? ""}
                          onChange={(e) =>
                            baseUrlDrafts.update((prev) => ({
                              ...prev,
                              [prov().id]: e.value,
                            }))
                          }
                          class="rounded-lg border border-input bg-card px-2.5 py-1.5 text-[12px] text-foreground"
                        />
                      </View>
                    </View>
                  }
                >
                  <Text class="text-[12px] text-muted-foreground">
                    Uses ChatGPT subscription (run `codex login` if not signed in).
                  </Text>
                </If>
              </View>
            )}
          </Each>
        </View>

        <View class="flex-row items-center justify-end pb-4">
          <View
            testID="save-settings-btn"
            role="button"
            accessibilityLabel="Save Settings"
            class="rounded-xl bg-[#007AFF] dark:bg-[#0A84FF] px-5 py-2.5"
            onPress={() => void handleSave()}
          >
            <Text class="text-[13px] font-semibold text-white">
              {saving() ? "Saving..." : "Save Settings"}
            </Text>
          </View>
        </View>
      </View>
    </Scroll>
  );
}
