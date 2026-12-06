import { cleanup, effect, ErrorBoundary, mount, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { Composer } from "./src/components/Composer";
import { InspectorDrawer } from "./src/components/InspectorDrawer";
import { MessageList } from "./src/components/MessageList";
import { ProjectModal } from "./src/components/ProjectModal";
import { SettingsView } from "./src/components/SettingsView";
import { Sidebar } from "./src/components/Sidebar";
import { TopBar } from "./src/components/TopBar";
import {
  bootError,
  cleanupStore,
  completeOnboarding,
  dataRoot,
  dismissError,
  initApp,
  phase,
  setupProviders,
  settingsOpen,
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
          <Text class="text-[20px] font-semibold text-foreground">
            Welcome to MiuMiu
          </Text>
          <Text class="text-[13px] text-muted-foreground mt-1">
            Configure a model provider now, or skip and set it up later in Settings ({dataRoot()}).
          </Text>
        </View>

        <If when={toastError()}>
          {(err) => (
            <View class="flex-row items-center justify-between rounded-xl border border-destructive/40 bg-destructive/10 px-3 py-2">
              <Text class="text-[12px] text-destructive flex-1 pr-3">{err()}</Text>
              <View
                role="button"
                accessibilityLabel="Dismiss error"
                onPress={() => dismissError()}
              >
                <Text class="text-[12px] font-medium text-destructive">Dismiss</Text>
              </View>
            </View>
          )}
        </If>

        <View class="gap-1.5">
          <Text class="text-[12px] font-medium text-muted-foreground">
            Provider
          </Text>
          <View class="flex-row flex-wrap gap-1.5">
            <Each of={setupProviders()} key={(p) => p.id}>
              {(p) => {
                const active = () => currentProvider()?.id === p().id;
                return (
                  <View
                    testID={`onboarding-provider-${p().id}`}
                    role="button"
                    accessibilityLabel={p().label}
                    class={`rounded-lg border px-3 py-1.5 ${
                      active()
                        ? "border-[#007AFF] bg-[#007AFF] dark:border-[#0A84FF] dark:bg-[#0A84FF]"
                        : "border-border bg-background hover:bg-secondary"
                    }`}
                    onPress={() => handleSelectProvider(p().id)}
                  >
                    <Text
                      class={`text-[12px] font-medium ${
                        active() ? "text-white" : "text-foreground"
                      }`}
                    >
                      {p().label}
                    </Text>
                  </View>
                );
              }}
            </Each>
          </View>
        </View>

        <If when={!currentProvider()?.usesSubscription}>
          <View class="gap-1.5">
            <Text class="text-[12px] font-medium text-muted-foreground">
              API Key
            </Text>
            <Input
              testID="onboarding-apikey-input"
              masked={true}
              placeholder="sk-..."
              value={apiKey()}
              onChange={(e) => apiKey.set(e.value)}
              class="rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
            />
          </View>
        </If>

        <View class="gap-1.5">
          <Text class="text-[12px] font-medium text-muted-foreground">
            Base URL (Optional)
          </Text>
          <Input
            testID="onboarding-baseurl-input"
            placeholder="https://..."
            value={baseUrl()}
            onChange={(e) => baseUrl.set(e.value)}
            class="rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
          />
        </View>

        <View class="gap-1.5">
          <Text class="text-[12px] font-medium text-muted-foreground">
            Default Model
          </Text>
          <Input
            testID="onboarding-model-input"
            value={model()}
            onChange={(e) => model.set(e.value)}
            onSubmit={handleSubmit}
            class="rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
          />
        </View>

        <View class="flex-row items-center gap-2.5 mt-2">
          <View
            testID="onboarding-skip-btn"
            role="button"
            accessibilityLabel="Skip for now"
            class="flex-1 rounded-xl border border-border bg-background py-2.5 items-center hover:bg-secondary"
            onPress={() => void skipOnboarding()}
          >
            <Text class="text-[14px] font-medium text-foreground">
              Skip for now
            </Text>
          </View>
          <View
            testID="onboarding-submit-btn"
            role="button"
            accessibilityLabel="Save and Continue"
            class="flex-1 rounded-xl bg-[#007AFF] dark:bg-[#0A84FF] py-2.5 items-center"
            onPress={handleSubmit}
          >
            <Text class="text-[14px] font-semibold text-white">
              Save & Continue
            </Text>
          </View>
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
            <View class="mx-6 my-2 flex-row items-center justify-between rounded-xl border border-destructive/40 bg-destructive/10 px-4 py-2">
              <Text class="text-[12px] text-destructive flex-1 pr-3">{err()}</Text>
              <View
                role="button"
                accessibilityLabel="Dismiss error"
                onPress={() => dismissError()}
              >
                <Text class="text-[12px] font-medium text-destructive">Dismiss</Text>
              </View>
            </View>
          )}
        </If>

        <If
          when={settingsOpen()}
          else={
            <View class="flex-1 flex-col">
              <MessageList />
              <Composer />
            </View>
          }
        >
          <SettingsView />
        </If>
      </View>

      <InspectorDrawer />
      <ProjectModal />
    </View>
  );
}

export function App() {
  void initApp();
  cleanup(() => cleanupStore());

  return (
    <ErrorBoundary
      fallback={(error, reset) => (
        <View class="flex-1 items-center justify-center bg-background p-8 gap-3">
          <Text class="text-[16px] font-semibold text-destructive">
            MiuMiu Desktop encountered an error
          </Text>
          <Text class="text-[13px] text-muted-foreground">
            {error instanceof Error ? error.message : String(error)}
          </Text>
          <View
            role="button"
            accessibilityLabel="Retry"
            class="rounded-lg bg-[#007AFF] px-4 py-2"
            onPress={() => reset()}
          >
            <Text class="text-[13px] font-medium text-white">Reload</Text>
          </View>
        </View>
      )}
    >
      <View class="flex-1 bg-background">
        <If when={phase() === "loading"}>
          <View class="flex-1 items-center justify-center bg-background">
            <Text class="text-[14px] text-muted-foreground">
              Starting MiuMiu...
            </Text>
          </View>
        </If>

        <If when={phase() === "error"}>
          <View class="flex-1 items-center justify-center bg-background p-8 gap-3">
            <Text class="text-[16px] font-semibold text-destructive">
              Failed to start MiuMiu
            </Text>
            <Text class="text-[13px] text-muted-foreground">
              {bootError() ?? "Unknown startup error"}
            </Text>
            <View
              testID="retry-boot-btn"
              role="button"
              accessibilityLabel="Retry startup"
              class="rounded-lg bg-[#007AFF] px-4 py-2"
              onPress={() => void initApp()}
            >
              <Text class="text-[13px] font-medium text-white">Retry</Text>
            </View>
          </View>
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
