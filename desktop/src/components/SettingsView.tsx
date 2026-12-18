import { linkedSignal, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { bridge } from "../bridge";
import {
  appearance,
  chatRoute,
  formatReasoningEffort,
  saveSettingsPatch,
  mainPanel,
  settingsSnapshot,
  updateAppearance,
  workspaceRoot,
} from "../store";
import type {
  AppearanceMode,
  ProviderSettingsPatch,
  ProviderSettingsView,
  SettingsSnapshot,
  UpdateSettingsRequest,
} from "../types";
import { Button, Field, FolderField, INPUT_CLASS, PillOption } from "./ui";

const APPEARANCE_MODES: { value: AppearanceMode; label: string }[] = [
  { value: "system", label: "System" },
  { value: "light", label: "Light" },
  { value: "dark", label: "Dark" },
];

/** A draft that starts from the saved settings and starts over when they change (after a save). */
function draftOf<T>(fromSaved: (snap: SettingsSnapshot | null) => T) {
  return linkedSignal(() => fromSaved(settingsSnapshot()));
}

export function SettingsView() {
  const wsDraft = draftOf((snap) => snap?.workspaceRoot ?? workspaceRoot());
  const apiKeyDrafts = draftOf<Record<string, string>>(() => ({}));
  const baseUrlDrafts = draftOf((snap) => {
    const urls: Record<string, string> = {};
    for (const p of snap?.providers ?? []) urls[p.id] = p.baseUrl ?? "";
    return urls;
  });
  const defaultProviderDraft = draftOf((snap) => snap?.chatRoute?.provider ?? "");
  const defaultModelDraft = draftOf((snap) => snap?.chatRoute?.model ?? "");
  const routeDirty = draftOf(() => false);
  const saving = signal(false);
  const statusBanner = signal<string | null>(null);

  const handleBrowseWorkspace = async () => {
    const picked = await bridge.pickFolder();
    if (picked) wsDraft.set(picked);
  };

  const handleSelectDefaultProvider = (p: ProviderSettingsView) => {
    const prev = (settingsSnapshot()?.providers ?? []).find((x) => x.id === defaultProviderDraft());
    const curModel = defaultModelDraft().trim();
    defaultProviderDraft.set(p.id);
    if (!curModel || curModel === (prev?.defaultModel ?? "")) {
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
        const patch: ProviderSettingsPatch = {};
        if (nextKey) patch.apiKey = nextKey;
        if (nextUrl !== (p.baseUrl ?? "")) patch.baseUrl = nextUrl || null;
        if (patch.apiKey !== undefined || patch.baseUrl !== undefined) {
          patchProviders[p.id] = patch;
        }
      }

      const nextWs = wsDraft().trim();
      const chosenProvider = defaultProviderDraft().trim();
      const chosenModel = defaultModelDraft().trim();
      const savePayload: UpdateSettingsRequest = {
        appearance: appearance(),
        providers: patchProviders,
        ...(nextWs && nextWs !== (snap?.workspaceRoot ?? workspaceRoot())
          ? { workspaceRoot: nextWs }
          : {}),
        ...(routeDirty() && chosenProvider && chosenModel
          ? { chatRoute: { provider: chosenProvider, model: chosenModel } }
          : {}),
      };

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

  const smallInputCls = "rounded-lg border border-input bg-card px-2.5 py-1.5 text-[12px] text-foreground";

  return (
    <Scroll class="flex-1 bg-background" contentClass="px-8 py-6" scrollbar={true}>
      <View class="w-full max-w-[720px] self-center gap-6">
        <View class="flex-row items-center justify-between">
          <View>
            <Text class="text-[20px] font-semibold text-foreground">Settings</Text>
            <Text class="text-[12px] text-muted-foreground mt-0.5">
              Appearance, default workspace, and provider credentials
            </Text>
          </View>
          <Button
            testID="settings-back-btn"
            label="Back to Chat"
            class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
            textClass="text-[13px] font-medium text-foreground"
            onPress={() => mainPanel.set("chat")}
          />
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

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">Appearance</Text>
          <View class="flex-row items-center gap-1.5 rounded-xl bg-secondary p-1 self-start">
            <Each of={APPEARANCE_MODES} key={(m) => m.value}>
              {(mode) => (
                <PillOption
                  testID={`appearance-${mode().value}`}
                  label={mode().label}
                  accessibilityLabel={`Appearance ${mode().label}`}
                  active={appearance() === mode().value}
                  class="px-4 py-1.5 rounded-lg"
                  idleClass="hover:bg-background/60"
                  textSize="text-[13px]"
                  onPress={() => void updateAppearance(mode().value)}
                />
              )}
            </Each>
          </View>
        </View>

        <View class="rounded-2xl border border-border bg-card p-4 gap-4">
          <Text class="text-[14px] font-semibold text-foreground">Workspace & Model Default</Text>
          <FolderField
            label="Default Workspace Folder"
            testID="settings-workspace-input"
            browseTestID="settings-browse-workspace-btn"
            browseLabel="Browse default workspace"
            value={wsDraft()}
            onChange={(v) => wsDraft.set(v)}
            onBrowse={() => void handleBrowseWorkspace()}
          />
          <If
            when={chatRoute()}
            else={<Text class="text-[12px] text-muted-foreground">No default model configured yet.</Text>}
          >
            {(route) => (
              <Text class="text-[12px] text-muted-foreground">
                Active route: {route().provider} / {route().model}
                {route().reasoningEffort ? ` (${formatReasoningEffort(route().reasoningEffort)})` : ""}
              </Text>
            )}
          </If>
          <Field label="Default Provider">
            <View class="flex-row flex-wrap gap-1.5">
              <Each of={settingsSnapshot()?.providers ?? []} key={(p) => p.id}>
                {(p) => (
                  <PillOption
                    testID={`settings-route-provider-${p().id}`}
                    label={p().label || p().id}
                    accessibilityLabel={`Default provider ${p().label || p().id}`}
                    active={defaultProviderDraft() === p().id}
                    onPress={() => handleSelectDefaultProvider(p())}
                  />
                )}
              </Each>
            </View>
          </Field>
          <Field label="Default Model">
            <Input
              testID="settings-default-model-input"
              placeholder="Select a provider or enter model ID..."
              value={defaultModelDraft()}
              onChange={(e) => {
                defaultModelDraft.set(e.value);
                routeDirty.set(true);
              }}
              class={INPUT_CLASS}
            />
          </Field>
        </View>

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">Providers</Text>
          <Each of={settingsSnapshot()?.providers ?? []} key={(p) => p.id}>
            {(prov) => (
              <View class="rounded-xl border border-border bg-background p-3 gap-2">
                <View class="flex-row items-center justify-between">
                  <Text class="text-[13px] font-semibold text-foreground">
                    {prov().label || prov().id}
                  </Text>
                  <Text class="text-[11px] text-muted-foreground">
                    {prov().authenticated ? prov().apiKeyMasked || "Authenticated" : "Not configured"}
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
                            apiKeyDrafts.update((prev) => ({ ...prev, [prov().id]: e.value }))
                          }
                          class={smallInputCls}
                        />
                      </View>
                      <View class="gap-1">
                        <Text class="text-[11px] text-muted-foreground">Base URL</Text>
                        <Input
                          testID={`provider-url-${prov().id}`}
                          placeholder={prov().defaultBaseUrl || "https://..."}
                          value={baseUrlDrafts()[prov().id] ?? ""}
                          onChange={(e) =>
                            baseUrlDrafts.update((prev) => ({ ...prev, [prov().id]: e.value }))
                          }
                          class={smallInputCls}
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
          <Button
            testID="save-settings-btn"
            label={saving() ? "Saving..." : "Save Settings"}
            accessibilityLabel="Save Settings"
            class="rounded-xl bg-primary px-5 py-2.5"
            textClass="text-[13px] font-semibold text-white"
            onPress={() => void handleSave()}
          />
        </View>
      </View>
    </Scroll>
  );
}
