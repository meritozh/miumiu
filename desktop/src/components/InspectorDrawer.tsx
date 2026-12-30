import { type JSX, locale, Scroll, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import {
  agentOptions,
  activeProject,
  activeWorkspaceRoot,
  formatSeconds,
  inspectorOpen,
  isStreamingActive,
  openArtifact,
  refreshWorkspaceFiles,
  type RunActivityRow,
  sessionArtifacts,
  sessionUsage,
  sessionRunActivity,
  streamingElapsedSec,
  workspaceFileQuery,
  workspaceFiles,
} from "../store";
import { shownOptionValue } from "../agentOptions";
import { optionLabels } from "../harnessLabels";
import { cacheHitRate } from "../usage";
import { FileDocIcon } from "./Icons";
import { SessionCapabilities } from "./SessionCapabilities";
import { accentBlue } from "./ui";

function resolveWorkspacePath(file: string): string {
  if (file.startsWith("/")) return file;
  const root = activeWorkspaceRoot().replace(/\/+$/, "");
  return root && root !== "." ? `${root}/${file}` : file;
}

function activityRowText(row: RunActivityRow): string {
  return row.summary ? t("inspector.activityRow", { tool: row.tool, summary: row.summary }) : row.tool;
}

function Section(props: { title: string; class?: string; children?: JSX.Element }) {
  return (
    <View class={props.class ?? "gap-1.5"}>
      <Text class="text-[11px] font-semibold text-muted-foreground">{props.title}</Text>
      {props.children}
    </View>
  );
}

function usageRows() {
  const current = sessionUsage();
  if (!current) return [];
  const { usage } = current;
  const numbers = new Intl.NumberFormat(locale());
  const count = (value: number | null) => value === null ? t("inspector.usage.unknown") : numbers.format(value);
  const rate = cacheHitRate(usage);
  const cached = count(usage.cachedInputTokens);
  return [
    [t("inspector.usage.input"), count(usage.inputTokens)],
    [t("inspector.usage.cached"), rate === null ? cached : t("inspector.usage.hits", {
      count: cached, rate: new Intl.NumberFormat(locale(), { style: "percent", maximumFractionDigits: 1 }).format(rate),
    })],
    [t("inspector.usage.write"), count(usage.cacheWriteTokens)],
    [t("inspector.usage.output"), count(usage.outputTokens)],
    [t("inspector.usage.reasoning"), count(usage.reasoningTokens)],
  ];
}

export function InspectorDrawer() {
  return (
    <If when={inspectorOpen()}>
      <View
        testID="inspector-drawer"
        class="flex-1 h-full bg-sidebar border-l border-sidebar-border flex-col"
      >
        <View class="px-4 py-3 border-b border-sidebar-border">
          <Text class="text-[13px] font-semibold text-sidebar-foreground">{t("inspector.title")}</Text>
          <Text class="line-clamp-1 text-[11px] text-muted-foreground mt-0.5">
            {activeProject() ? t("inspector.project", { name: activeProject()!.name }) : activeWorkspaceRoot()}
          </Text>
        </View>

        <Scroll class="flex-1 px-3.5 py-3" scrollbar={true}>
          <View class="gap-5">
            <Section title={t("inspector.usage.title")}>
              <If when={sessionUsage()} else={<Text class="text-[12px] text-muted-foreground">{t("inspector.usage.empty")}</Text>}>
                {current => (
                  <View class="gap-1">
                    <Text class="text-[12px] text-muted-foreground">
                      {"live" in current() ? t("inspector.usage.live", { turn: current().turn })
                        : t("inspector.usage.turn", { turn: current().turn })}
                    </Text>
                    <Each of={usageRows()} key={row => row[0]}>
                      {row => (
                        <View class="flex-row justify-between">
                          <Text class="text-[12px] text-muted-foreground">{row()[0]}</Text>
                          <Text class="text-[12px] text-foreground">{row()[1]}</Text>
                        </View>
                      )}
                    </Each>
                  </View>
                )}
              </If>
            </Section>

            <If when={agentOptions()}>
              {confirmed => (
                <Section title={t("inspector.agentOptions.title")}>
                  <Text class="text-[12px] text-muted-foreground">
                    {t("inspector.agentOptions.turn", { turn: confirmed().turn })}
                  </Text>
                  <Each of={confirmed().options} key={option => option.id}>
                    {option => (
                      <Text class="text-[12px] text-foreground">
                        {`${option().name} → ${shownOptionValue(option(), undefined, optionLabels())}`}
                      </Text>
                    )}
                  </Each>
                </Section>
              )}
            </If>

            <Section title={t("inspector.artifacts")}>
              <If
                when={sessionArtifacts().length > 0}
                else={<Text class="text-[12px] text-muted-foreground">{t("inspector.noArtifacts")}</Text>}
              >
                <View class="gap-1">
                  <Each of={sessionArtifacts()} key={(a) => a.path}>
                    {(art) => (
                      <View class="flex-row items-center gap-2 rounded-lg px-2 py-1.5 hover:bg-sidebar-accent">
                        <View
                          testID={`inspector-artifact-${art().name}`}
                          role="button"
                          accessibilityLabel={t("common.open", { name: art().name })}
                          class="flex-1 flex-row items-center gap-2"
                          onPress={() => void openArtifact(art().path, false)}
                        >
                          <FileDocIcon size={14} color={accentBlue()} />
                          <Text class="line-clamp-1 text-[12px] text-sidebar-foreground flex-1">
                            {art().name}
                          </Text>
                        </View>
                        <View
                          role="button"
                          accessibilityLabel={t("inspector.revealA11y", { name: art().name })}
                          class="px-1.5 py-0.5 rounded bg-background/70 hover:bg-background"
                          onPress={() => void openArtifact(art().path, true)}
                        >
                          <Text class="text-[10px] text-muted-foreground">{t("inspector.reveal")}</Text>
                        </View>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </Section>

            <Section title={t("inspector.files")} class="gap-2">
              <Input
                testID="inspector-file-search"
                placeholder={t("inspector.filterFiles")}
                value={workspaceFileQuery()}
                onChange={(e) => void refreshWorkspaceFiles(e.value)}
                class="rounded-lg border border-input bg-background px-2.5 py-1.5 text-[12px] text-foreground"
              />
              <If
                when={workspaceFiles().length > 0}
                else={<Text class="text-[12px] text-muted-foreground">{t("inspector.noFiles")}</Text>}
              >
                <View class="gap-0.5">
                  <Each of={workspaceFiles()} key={(file) => file}>
                    {(file) => (
                      <View
                        testID={`workspace-file-${file()}`}
                        role="button"
                        accessibilityLabel={file()}
                        class="rounded-md px-2 py-1 hover:bg-sidebar-accent"
                        onPress={() => void openArtifact(resolveWorkspacePath(file()), true)}
                      >
                        <Text class="line-clamp-1 text-[12px] text-sidebar-foreground">
                          {file()}
                        </Text>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </Section>

            <Section title={t("inspector.activity")}>
              <If when={isStreamingActive()}>
                <View class="rounded-lg border border-primary/40 bg-primary/10 px-2.5 py-2">
                  <Text class="text-[12px] font-medium text-foreground">
                    {t("inspector.runningTurn", { duration: formatSeconds(streamingElapsedSec()) })}
                  </Text>
                </View>
              </If>
              <If
                when={sessionRunActivity().length > 0}
                else={
                  <If when={!isStreamingActive()}>
                    <Text class="text-[12px] text-muted-foreground">{t("inspector.noActivity")}</Text>
                  </If>
                }
              >
                <View class="gap-1">
                  <Each of={sessionRunActivity()} key={(row, i) => `${row.runId}-${i}`}>
                    {(row) => (
                      <View class="rounded-lg border border-border bg-background/70 px-2.5 py-1.5">
                        <Text class="line-clamp-2 text-[12px] text-foreground">{activityRowText(row())}</Text>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </Section>

            <Section title={t("inspector.capabilities.title")}>
              <SessionCapabilities />
            </Section>
          </View>
        </Scroll>
      </View>
    </If>
  );
}
