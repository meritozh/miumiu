import { dispatch } from "../commands/registry";
import { linkedSignal, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { bridge } from "../bridge";
import {
  appearance,
  chatRoute,
  formatReasoningEffort,
  LANGUAGE_SETTINGS,
  language,
  restartCore,
  restartRequired,
  saveSettingsPatch,
  settingsSnapshot,
  updateAppearance,
  updateLanguage,
  workspaceRoot,
} from "../store";
import type {
  AppearanceMode,
  LanguageSetting,
  ProviderSettingsPatch,
  ProviderSettingsView,
  SettingsSnapshot,
  UpdateSettingsRequest,
} from "../types";
import { Button, Field, FolderField, INPUT_CLASS, PillOption } from "./ui";

const APPEARANCE_MODES: readonly AppearanceMode[] = ["system", "light", "dark"];

/** A language by its own name ("中文", "English"), so it reads in any language the app shows. */
function languageLabel(choice: LanguageSetting): string {
  return choice === "system" ? t("settings.language.system") : t("language.name", { locale: choice });
}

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
  const saved = signal(false);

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
    saved.set(false);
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
        language: language(),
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
        saved.set(true);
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
            <Text class="text-[20px] font-semibold text-foreground">{t("settings.title")}</Text>
            <Text class="text-[12px] text-muted-foreground mt-0.5">{t("settings.subtitle")}</Text>
          </View>
          <Button
            testID="settings-back-btn"
            label={t("common.backToChat")}
            class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
            textClass="text-[13px] font-medium text-foreground"
            onPress={() => dispatch("miumiu::CloseSettings")}
          />
        </View>

        <If when={saved() || restartRequired()}>
          <View testID="settings-status-banner" class="flex-row items-center gap-3 rounded-xl border border-primary/40 bg-primary/10 px-4 py-2.5">
            <Text class="flex-1 text-[13px] text-foreground">
              {restartRequired() ? t("settings.savedRestart") : t("settings.saved")}
            </Text>
            <If when={restartRequired()}>
              <Button testID="settings-restart-btn" label={t("app.restart")} onPress={restartCore}
                class="rounded-lg bg-primary px-3 py-2" textClass="text-[13px] font-medium text-white" />
            </If>
          </View>
        </If>

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">{t("settings.appearance.title")}</Text>
          <View class="flex-row items-center gap-1.5 rounded-xl bg-secondary p-1 self-start">
            <Each of={APPEARANCE_MODES} key={(m) => m}>
              {(mode) => (
                <PillOption
                  testID={`appearance-${mode()}`}
                  label={t(`settings.appearance.${mode()}`)}
                  accessibilityLabel={t("settings.appearance.optionA11y", {
                    mode: t(`settings.appearance.${mode()}`),
                  })}
                  active={appearance() === mode()}
                  class="px-4 py-1.5 rounded-lg"
                  idleClass="hover:bg-background/60"
                  textSize="text-[13px]"
                  onPress={() => void updateAppearance(mode())}
                />
              )}
            </Each>
          </View>
        </View>

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">{t("settings.language.title")}</Text>
          <View class="flex-row items-center gap-1.5 rounded-xl bg-secondary p-1 self-start">
            <Each of={LANGUAGE_SETTINGS} key={(choice) => choice}>
              {(choice) => (
                <PillOption
                  testID={`language-${choice()}`}
                  label={languageLabel(choice())}
                  accessibilityLabel={t("settings.language.optionA11y", { language: languageLabel(choice()) })}
                  active={language() === choice()}
                  class="px-4 py-1.5 rounded-lg"
                  idleClass="hover:bg-background/60"
                  textSize="text-[13px]"
                  onPress={() => void updateLanguage(choice())}
                />
              )}
            </Each>
          </View>
        </View>

        <View class="rounded-2xl border border-border bg-card p-4 gap-4">
          <Text class="text-[14px] font-semibold text-foreground">{t("settings.workspace.title")}</Text>
          <FolderField
            label={t("settings.workspace.folder")}
            testID="settings-workspace-input"
            browseTestID="settings-browse-workspace-btn"
            browseLabel={t("settings.workspace.browseA11y")}
            value={wsDraft()}
            onChange={(v) => wsDraft.set(v)}
            onBrowse={() => void handleBrowseWorkspace()}
          />
          <If
            when={chatRoute()}
            else={<Text class="text-[12px] text-muted-foreground">{t("settings.route.none")}</Text>}
          >
            {(route) => (
              <Text class="text-[12px] text-muted-foreground">
                {route().reasoningEffort
                  ? t("settings.route.activeWithEffort", {
                      provider: route().provider,
                      model: route().model,
                      effort: formatReasoningEffort(route().reasoningEffort),
                    })
                  : t("settings.route.active", { provider: route().provider, model: route().model })}
              </Text>
            )}
          </If>
          <Field label={t("settings.route.provider")}>
            <View class="flex-row flex-wrap gap-1.5">
              <Each of={settingsSnapshot()?.providers ?? []} key={(p) => p.id}>
                {(p) => (
                  <PillOption
                    testID={`settings-route-provider-${p().id}`}
                    label={p().label || p().id}
                    accessibilityLabel={t("settings.route.providerA11y", { name: p().label || p().id })}
                    active={defaultProviderDraft() === p().id}
                    onPress={() => handleSelectDefaultProvider(p())}
                  />
                )}
              </Each>
            </View>
          </Field>
          <Field label={t("settings.route.model")}>
            <Input
              testID="settings-default-model-input"
              placeholder={t("settings.route.modelPlaceholder")}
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
          <Text class="text-[14px] font-semibold text-foreground">{t("settings.providers.title")}</Text>
          <Each of={settingsSnapshot()?.providers ?? []} key={(p) => p.id}>
            {(prov) => (
              <View class="rounded-xl border border-border bg-background p-3 gap-2">
                <View class="flex-row items-center justify-between">
                  <Text class="text-[13px] font-semibold text-foreground">
                    {prov().label || prov().id}
                  </Text>
                  <Text class="text-[11px] text-muted-foreground">
                    {prov().authenticated
                      ? prov().apiKeyMasked || t("settings.providers.authenticated")
                      : t("settings.providers.notConfigured")}
                  </Text>
                </View>
                <If
                  when={prov().usesSubscription}
                  else={
                    <View class="gap-2">
                      <View class="gap-1">
                        <Text class="text-[11px] text-muted-foreground">{t("settings.providers.apiKey")}</Text>
                        <Input
                          testID={`provider-key-${prov().id}`}
                          masked={true}
                          placeholder={prov().apiKeyMasked || t("settings.providers.apiKeyPlaceholder")}
                          value={apiKeyDrafts()[prov().id] ?? ""}
                          onChange={(e) =>
                            apiKeyDrafts.update((prev) => ({ ...prev, [prov().id]: e.value }))
                          }
                          class={smallInputCls}
                        />
                      </View>
                      <View class="gap-1">
                        <Text class="text-[11px] text-muted-foreground">{t("settings.providers.baseUrl")}</Text>
                        <Input
                          testID={`provider-url-${prov().id}`}
                          placeholder={prov().defaultBaseUrl || t("common.urlPlaceholder")}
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
                  <Text class="text-[12px] text-muted-foreground">{t("settings.providers.subscription")}</Text>
                </If>
              </View>
            )}
          </Each>
        </View>

        <View class="flex-row items-center justify-end pb-4">
          <Button
            testID="save-settings-btn"
            label={saving() ? t("settings.saving") : t("settings.save")}
            accessibilityLabel={t("settings.save")}
            class="rounded-xl bg-primary px-5 py-2.5"
            textClass="text-[13px] font-semibold text-white"
            onPress={() => void handleSave()}
          />
        </View>
      </View>
    </Scroll>
  );
}
