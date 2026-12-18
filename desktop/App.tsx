import { cleanup, effect, ErrorBoundary, mount, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { Composer } from "./src/components/Composer";
import { InspectorDrawer } from "./src/components/InspectorDrawer";
import { MemoriesView } from "./src/components/MemoriesView";
import { MessageList } from "./src/components/MessageList";
import { ProjectModal } from "./src/components/ProjectModal";
import { PurgeDialog } from "./src/components/PurgeDialog";
import { SettingsView } from "./src/components/SettingsView";
import { Sidebar } from "./src/components/Sidebar";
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
  completeOnboarding,
  dataRoot,
  dismissError,
  initApp,
  phase,
  setupProviders,
  mainPanel,
  sidebarOpen,
  skipOnboarding,
  toastError,
} from "./src/store";

function OnboardingScreen() {
  const selectedId = signal("");
  const apiKey = signal("");
  const baseUrl = signal("");
  const model = signal("");
  const initialized = signal(false);

  effect(() => {
    const list = setupProviders();
    if (!initialized() && list.length > 0) {
      initialized.set(true);
      selectedId.set(list[0].id);
      baseUrl.set(list[0].defaultBaseUrl);
      model.set(list[0].defaultModel);
    }
  });

  const currentProvider = () =>
    setupProviders().find((p) => p.id === selectedId()) ?? setupProviders()[0];

  const handleSelectProvider = (id: string) => {
    const found = setupProviders().find((p) => p.id === id);
    selectedId.set(id);
    if (found) {
      baseUrl.set(found.defaultBaseUrl);
      model.set(found.defaultModel);
    }
  };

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
        <View>
          <Text class="text-[20px] font-semibold text-foreground">Welcome to MiuMiu</Text>
          <Text class="text-[13px] text-muted-foreground mt-1">
            Configure a model provider now, or skip and set it up later in Settings ({dataRoot()}).
          </Text>
        </View>

        <If when={toastError()}>
          {(err) => <ErrorBanner message={err()} onDismiss={dismissError} />}
        </If>

        <Field label="Provider">
          <View class="flex-row flex-wrap gap-1.5">
            <Each of={setupProviders()} key={(p) => p.id}>
              {(p) => (
                <PillOption
                  testID={`onboarding-provider-${p().id}`}
                  label={p().label}
                  active={currentProvider()?.id === p().id}
                  onPress={() => handleSelectProvider(p().id)}
                />
              )}
            </Each>
          </View>
        </Field>

        <If when={!currentProvider()?.usesSubscription}>
          <Field label="API Key">
            <Input
              testID="onboarding-apikey-input"
              masked={true}
              placeholder="sk-..."
              value={apiKey()}
              onChange={(e) => apiKey.set(e.value)}
              class={INPUT_CLASS}
            />
          </Field>
        </If>

        <Field label="Base URL (Optional)">
          <Input
            testID="onboarding-baseurl-input"
            placeholder="https://..."
            value={baseUrl()}
            onChange={(e) => baseUrl.set(e.value)}
            class={INPUT_CLASS}
          />
        </Field>

        <Field label="Default Model">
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
            label="Skip for now"
            class="flex-1 rounded-xl border border-border bg-background py-2.5 items-center hover:bg-secondary"
            textClass="text-[14px] font-medium text-foreground"
            onPress={() => void skipOnboarding()}
          />
          <Button
            testID="onboarding-submit-btn"
            label="Save & Continue"
            accessibilityLabel="Save and Continue"
            class="flex-1 rounded-xl bg-primary py-2.5 items-center"
            textClass="text-[14px] font-semibold text-white"
            onPress={handleSubmit}
          />
        </View>
      </View>
    </Scroll>
  );
}

function MainWorkspace() {
  return (
    <View class="flex-1 flex-row bg-background">
      <If when={sidebarOpen()}>
        <Sidebar />
      </If>

      <View class="flex-1 flex-col bg-background">
        <TopBar />

        <If when={toastError()}>
          {(err) => (
            <ErrorBanner message={err()} onDismiss={dismissError} class="mx-6 my-2 px-4" />
          )}
        </If>

        <If when={mainPanel() === "chat"}>
          <View class="flex-1 flex-col">
            <MessageList />
            <Composer />
          </View>
        </If>
        <If when={mainPanel() === "settings"}>
          <SettingsView />
        </If>
        <If when={mainPanel() === "memories"}>
          <MemoriesView />
        </If>
      </View>

      <InspectorDrawer />
      <ProjectModal />
      <PurgeDialog />
    </View>
  );
}

export function App() {
  void initApp();
  cleanup(() => cleanupStore());

  return (
    <ErrorBoundary
      fallback={(error, reset) => (
        <CenteredErrorView
          title="MiuMiu Desktop encountered an error"
          message={error instanceof Error ? error.message : String(error)}
          buttonLabel="Reload"
          accessibilityLabel="Retry"
          onRetry={() => reset()}
        />
      )}
    >
      <View class="flex-1 bg-background">
        <If when={phase() === "loading"}>
          <View class="flex-1 items-center justify-center bg-background">
            <Text class="text-[14px] text-muted-foreground">Starting MiuMiu...</Text>
          </View>
        </If>

        <If when={phase() === "error"}>
          <CenteredErrorView
            title="Failed to start MiuMiu"
            message={bootError() ?? "Unknown startup error"}
            buttonLabel="Retry"
            accessibilityLabel="Retry startup"
            testID="retry-boot-btn"
            onRetry={() => void initApp()}
          />
        </If>

        <If when={phase() === "onboarding"}>
          <OnboardingScreen />
        </If>

        <If when={phase() === "ready"}>
          <MainWorkspace />
        </If>
      </View>
    </ErrorBoundary>
  );
}

mount(App);
