import { cleanup, ErrorBoundary, linkedSignal, mount, Scroll, signal, Text, View } from "nsh";
import { Application } from "nsh/desktop";
import { dispatch, installCommands } from "./src/commands/registry";
import { Palette } from "./src/commands/Palette";
import * as adapters from "./src/panels/adapters";
import { DockArea, Input } from "nsh/base";
import { t } from "nsh/i18n";
import { PANELS, available, type PanelKind } from "./src/panels/registry";
import type { PanelContext } from "./src/panels/context";
import { AttentionStrip } from "./src/components/AttentionStrip";
import { MiuMiuIcon } from "./src/components/Icons";
import { ProjectModal } from "./src/components/ProjectModal";
import { PurgeDialog } from "./src/components/PurgeDialog";
import { SettingsView } from "./src/components/SettingsView";
import { TopBar } from "./src/components/TopBar";
import {
  Button,
  CenteredErrorView,
  ErrorBanner,
  Field,
  INPUT_CLASS,
  PillOption,
} from "./src/components/ui";
import {
  bootError,
  cleanupStore,
  grantedFeatures,
  memoriesOpen,
  completeOnboarding,
  dataRoot,
  dismissError,
  initApp,
  watchCore,
  resetState,
  restartCore,
  service,
  shutdownCore,
  phase,
  setupProviders,
  settingsOpen,
  layout,
  changeLayout,
  skipOnboarding,
  toastError,
} from "./src/store";

function OnboardingScreen() {
  const selectedId = linkedSignal(() => setupProviders()[0]?.id ?? "");
  const currentProvider = () =>
    setupProviders().find((p) => p.id === selectedId()) ?? setupProviders()[0];
  const apiKey = signal("");
  // The chosen provider's defaults; an edit holds until another provider is chosen.
  const baseUrl = linkedSignal(() => currentProvider()?.defaultBaseUrl ?? "");
  const model = linkedSignal(() => currentProvider()?.defaultModel ?? "");

  const handleSubmit = () => {
    const prov = currentProvider();
    if (!prov) return;
    void completeOnboarding({
      provider: prov.id,
      apiKey: apiKey().trim(),
      baseUrl: baseUrl().trim(),
      model: model().trim() || prov.defaultModel,
    });
  };

  return (
    <Scroll class="flex-1 bg-background" contentClass="flex-1 items-center justify-center p-8">
      <View class="w-full max-w-[480px] rounded-2xl border border-border bg-card p-6 gap-4 shadow-md">
        <View class="flex-row items-center gap-3.5">
          <MiuMiuIcon size={44} />
          <View class="flex-1">
            <Text class="text-[20px] font-semibold text-foreground">{t("onboarding.title")}</Text>
            <Text class="text-[13px] text-muted-foreground mt-1">
              {t("onboarding.intro", { dataRoot: dataRoot() })}
            </Text>
          </View>
        </View>

        <If when={toastError()}>
          {(err) => <ErrorBanner message={err()} onDismiss={dismissError} />}
        </If>

        <Field label={t("onboarding.provider")}>
          <View class="flex-row flex-wrap gap-1.5">
            <Each of={setupProviders()} key={(p) => p.id}>
              {(p) => (
                <PillOption
                  testID={`onboarding-provider-${p().id}`}
                  label={p().label}
                  active={currentProvider()?.id === p().id}
                  onPress={() => selectedId.set(p().id)}
                />
              )}
            </Each>
          </View>
        </Field>

        <If when={!currentProvider()?.usesSubscription}>
          <Field label={t("onboarding.apiKey")}>
            <Input
              testID="onboarding-apikey-input"
              masked={true}
              placeholder={t("onboarding.apiKeyPlaceholder")}
              value={apiKey()}
              onChange={(e) => apiKey.set(e.value)}
              class={INPUT_CLASS}
            />
          </Field>
        </If>

        <Field label={t("onboarding.baseUrl")}>
          <Input
            testID="onboarding-baseurl-input"
            placeholder={t("common.urlPlaceholder")}
            value={baseUrl()}
            onChange={(e) => baseUrl.set(e.value)}
            class={INPUT_CLASS}
          />
        </Field>

        <Field label={t("onboarding.defaultModel")}>
          <Input
            testID="onboarding-model-input"
            value={model()}
            onChange={(e) => model.set(e.value)}
            onSubmit={handleSubmit}
            class={INPUT_CLASS}
          />
        </Field>

        <View class="flex-row items-center gap-2.5 mt-2">
          <Button
            testID="onboarding-skip-btn"
            label={t("onboarding.skip")}
            class="flex-1 rounded-xl border border-border bg-background py-2.5 items-center hover:bg-secondary"
            textClass="text-[14px] font-medium text-foreground"
            onPress={() => void skipOnboarding()}
          />
          <Button
            testID="onboarding-submit-btn"
            label={t("onboarding.submit")}
            accessibilityLabel={t("onboarding.submitA11y")}
            class="flex-1 rounded-xl bg-primary py-2.5 items-center"
            textClass="text-[14px] font-semibold text-white"
            onPress={handleSubmit}
          />
        </View>
      </View>
    </Scroll>
  );
}

const cx: PanelContext = {
  t,
  memoriesEnabled: () => available("memories", grantedFeatures()),
  toggleMemories: () => dispatch(memoriesOpen() ? "miumiu::CloseMemories" : "miumiu::OpenMemories"),
  showChat: () => dispatch("miumiu::FocusChat"),
};

function Panel(props: { kind: PanelKind }) {
  const Render = () => adapters[props.kind](cx);
  return (
    <ErrorBoundary
      fallback={(error, reset) => (
        <CenteredErrorView
          title={cx.t("panel.failed")}
          message={String(error)}
          buttonLabel={cx.t("panel.reset")}
          accessibilityLabel={cx.t("panel.reset")}
          onRetry={reset}
        />
      )}
    >
      <Render />
    </ErrorBoundary>
  );
}

function MainWorkspace() {
  return (
    <DockArea
      class="flex-1 bg-background"
      layout={layout().dock}
      onLayoutChange={({ layout }) => changeLayout({ dock: layout })}
      panels={Object.values(PANELS).map(({ kind, closable }) => ({ id: kind, closable }))}
      renderPanel={({ id }) => <Panel kind={id as PanelKind} />}
      renderTab={({ panel, active }) => (
        <Text testID={`tab-${panel}`} class={`px-3 py-1 text-[12px] ${active ? "text-primary" : "text-muted-foreground"}`}>
          {t(PANELS[panel as PanelKind].titleKey)}
        </Text>
      )}
    />
  );
}

function HostFrame() {
  installCommands();
  return (
    <View class="flex-1 bg-background">
      <TopBar />
      <AttentionStrip />
      <If when={toastError()}>
        {(err) => <ErrorBanner message={err()} onDismiss={dismissError} class="mx-6 my-2 px-4" />}
      </If>
      <If when={settingsOpen()} else={<MainWorkspace />}>
        <SettingsView />
      </If>
      <ProjectModal />
      <PurgeDialog />
      <Palette />
    </View>
  );
}

function RecoveryScreen() {
  const confirm = signal(false);
  return (
    <View class="flex-1 items-center justify-center p-8">
      <View class="w-full max-w-[480px] rounded-2xl border border-border bg-card p-6 gap-4">
        <Text class="text-[18px] font-semibold text-foreground">{t("app.recovery.title")}</Text>
        <Text class="text-[13px] text-muted-foreground">
          {confirm() ? t("app.recovery.confirm") : t("app.recovery.detail")}
        </Text>
        <View class="flex-row justify-end gap-3">
          <If when={confirm()}>
            <Button testID="cancel-reset-btn" label={t("common.cancel")} class="px-4 py-2"
              textClass="text-foreground" onPress={() => confirm.set(false)} />
          </If>
          <Button testID={confirm() ? "confirm-reset-btn" : "reset-state-btn"}
            label={confirm() ? t("app.recovery.accept") : t("app.recovery.review")}
            class="rounded-lg bg-destructive px-4 py-2" textClass="text-white font-medium"
            onPress={() => confirm() ? resetState() : confirm.set(true)} />
        </View>
      </View>
    </View>
  );
}

function failureMessage() {
  const status = service();
  const reason = status?.failureKind === "busy" ? t("app.busy") : status?.reason || t("app.startFailed.unknown");
  return status?.logPath ? t("app.failure", { reason, path: status.logPath }) : reason;
}

export function App() {
  let quitting = false;
  const stopQuit = Application.on("quitRequest", async () => {
    if (quitting) return;
    quitting = true;
    try {
      await shutdownCore();
    } catch (error) {
      console.warn(error);
    } finally {
      Application.quit();
    }
  });
  Application.setQuitRequestOptions({ system: true });
  const stopCore = watchCore();
  void initApp();
  cleanup(() => {
    stopQuit();
    stopCore();
    cleanupStore();
  });

  return (
    <ErrorBoundary
      fallback={(error, reset) => (
        <CenteredErrorView
          title={t("app.crashed.title")}
          message={error instanceof Error ? error.message : String(error)}
          buttonLabel={t("app.crashed.reload")}
          accessibilityLabel={t("app.crashed.retryA11y")}
          onRetry={() => reset()}
        />
      )}
    >
      <View class="flex-1 bg-background">
        <If when={phase() === "loading"}>
          <View class="flex-1 items-center justify-center bg-background">
            <Text class="text-[14px] text-muted-foreground">{t("app.starting")}</Text>
          </View>
        </If>

        <If when={phase() === "stopping" || phase() === "restarting"}>
          <View class="flex-1 items-center justify-center">
            <Text class="text-[14px] text-muted-foreground">
              {phase() === "stopping" ? t("app.stopping") : t("app.restarting")}
            </Text>
          </View>
        </If>

        <If when={phase() === "recovery"}><RecoveryScreen /></If>

        <If when={phase() === "failed"}>
          <CenteredErrorView title={t("app.failed")} message={failureMessage()}
            buttonLabel={t("app.restart")} accessibilityLabel={t("app.restart")}
            testID="restart-core-btn" onRetry={restartCore} />
        </If>

        <If when={phase() === "error"}>
          <CenteredErrorView
            title={t("app.startFailed.title")}
            message={bootError() ?? t("app.startFailed.unknown")}
            buttonLabel={t("app.startFailed.retry")}
            accessibilityLabel={t("app.startFailed.retryA11y")}
            testID="retry-boot-btn"
            onRetry={() => void initApp()}
          />
        </If>

        <If when={phase() === "onboarding"}>
          <OnboardingScreen />
        </If>

        <If when={phase() === "ready"}>
          <HostFrame />
        </If>
      </View>
    </ErrorBoundary>
  );
}

mount(App);
