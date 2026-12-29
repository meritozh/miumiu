import { dispatch } from "../commands/registry";
import { linkedSignal, resource, Scroll, signal, Text, View } from "nsh";
import { MagpieFields, magpieDraft } from "./MagpieFields";
import { t } from "nsh/i18n";
import { bridge } from "../bridge";
import {
  appearance,
  chatRoute,
  defaultFollowers,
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
  SettingsSnapshot,
  UpdateSettingsRequest,
} from "../types";
import { Button, FolderField, PillOption } from "./ui";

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
  const notifPerm = resource(() => bridge.notifications.permission());
  const requestingPerm = signal(false);
  const enableNotifications = async () => {
    if (requestingPerm()) return;
    requestingPerm.set(true);
    try {
      const next = await bridge.notifications.requestPermission();
      notifPerm.mutate(next);
    } finally {
      requestingPerm.set(false);
    }
  };
  const wsDraft = draftOf((snap) => snap?.workspaceRoot ?? workspaceRoot());
  const draft = magpieDraft(settingsSnapshot);
  const effort = draftOf(snap => snap?.chatRoute?.reasoningEffort ?? null);
  const levels = () => draft.report()?.models.find(m => m.id === draft.model())?.reasoning ?? [];
  const chosenEffort = () => {
    const value = effort();
    return value && levels().includes(value) ? value : null;
  };
  const routeDirty = () => {
    const saved = settingsSnapshot()?.chatRoute;
    return draft.model() !== (saved?.model ?? "") ||
      (levels().length > 0 && chosenEffort() !== (saved?.reasoningEffort ?? null));
  };
  const saving = signal(false);
  const saved = signal(false);

  const handleBrowseWorkspace = async () => {
    const picked = await bridge.pickFolder();
    if (picked) wsDraft.set(picked);
  };

  const handleSave = async () => {
    if (saving()) return;
    saving.set(true);
    saved.set(false);
    try {
      const snap = settingsSnapshot();
      const nextWs = wsDraft().trim();
      const chosenModel = draft.model();
      const savePayload: UpdateSettingsRequest = {
        appearance: appearance(),
        language: language(),
        ...(draft.changed() ? { magpie: draft.patch() } : {}),
        ...(nextWs && nextWs !== (snap?.workspaceRoot ?? workspaceRoot())
          ? { workspaceRoot: nextWs }
          : {}),
        ...(chosenModel && routeDirty()
          ? { chatRoute: { model: chosenModel, reasoningEffort: chosenEffort() } }
          : {}),
      };

      const res = await saveSettingsPatch(savePayload);
      if (res) {
        // Replacing a key can leave the masked suffix unchanged.
        draft.apiKey.set("");
        draft.clear.set(false);
        saved.set(true);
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

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">{t("settings.notifications.title")}</Text>
          <If when={notifPerm() === "default"}>
            <Button testID="notifications-enable" label={t("settings.notifications.enable")}
              disabled={requestingPerm()}
              class="self-start rounded-lg bg-primary px-3 py-2 disabled:opacity-50" textClass="text-[13px] font-medium text-white"
              onPress={enableNotifications} />
          </If>
          <If when={notifPerm() && notifPerm() !== "default"}>
            <Text testID="notifications-status" class="text-[13px] text-muted-foreground">
              {notifPerm() === "granted" ? t("settings.notifications.granted")
                : notifPerm() === "denied" ? t("settings.notifications.denied")
                : t("settings.notifications.unavailable")}
            </Text>
          </If>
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
        </View>

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">{t("magpie.title")}</Text>
          <MagpieFields draft={draft} prefix="settings" />
          <If when={levels().length > 0}>
            <Text class="text-[12px] font-medium text-foreground">{t("settings.route.effort")}</Text>
            <View class="flex-row items-center gap-2">
              <PillOption testID="settings-effort-auto" label={formatReasoningEffort(null)}
                active={chosenEffort() === null} onPress={() => effort.set(null)} />
              <Each of={levels()} key={opt => opt}>
                {opt => (
                  <PillOption testID={`settings-effort-${opt()}`} label={formatReasoningEffort(opt())}
                    active={chosenEffort() === opt()} onPress={() => effort.set(opt())} />
                )}
              </Each>
            </View>
          </If>
          <If when={routeDirty() && defaultFollowers().count > 0}>
            <Text testID="settings-route-affected" class="text-[12px] text-foreground">
              {t("settings.route.affected", defaultFollowers())}
            </Text>
          </If>
          <If
            when={chatRoute()}
            else={<Text class="text-[12px] text-muted-foreground">{t("settings.route.none")}</Text>}
          >
            {(route) => (
              <Text class="text-[12px] text-muted-foreground">
                {route().reasoningEffort
                  ? t("settings.route.activeWithEffort", {
                      model: route().model,
                      effort: formatReasoningEffort(route().reasoningEffort),
                    })
                  : t("settings.route.active", { model: route().model })}
              </Text>
            )}
          </If>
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
