import { Scroll, Text, View } from "nsh";
import { Input } from "nsh/base";
import {
  activeProject,
  activeWorkspaceRoot,
  inspectorOpen,
  isStreamingActive,
  openArtifact,
  refreshWorkspaceFiles,
  sessionArtifacts,
  sessionRunActivity,
  streamingElapsedSec,
  workspaceFileQuery,
  workspaceFiles,
} from "../store";
import { FileDocIcon } from "./Icons";

function resolveWorkspacePath(file: string): string {
  if (file.startsWith("/")) return file;
  const root = activeWorkspaceRoot().replace(/\/+$/, "");
  return root && root !== "." ? `${root}/${file}` : file;
}

export function InspectorDrawer() {
  return (
    <If when={inspectorOpen()}>
      <View
        testID="inspector-drawer"
        class="w-[300px] h-full bg-sidebar border-l border-sidebar-border flex-col"
      >
        <View class="px-4 py-3 border-b border-sidebar-border">
          <Text class="text-[13px] font-semibold text-sidebar-foreground">
            Inspector
          </Text>
          <Text
            numberOfLines={1}
            class="text-[11px] text-muted-foreground mt-0.5"
          >
            {activeProject() ? `Project: ${activeProject()!.name}` : activeWorkspaceRoot()}
          </Text>
        </View>

        <Scroll class="flex-1 px-3.5 py-3" scrollbar={true}>
          <View class="gap-5">
            {/* Artifacts Section */}
            <View class="gap-1.5">
              <Text class="text-[11px] font-semibold text-muted-foreground">
                Session Artifacts
              </Text>
              <If
                when={sessionArtifacts().length > 0}
                else={
                  <Text class="text-[12px] text-muted-foreground">
                    No files generated yet.
                  </Text>
                }
              >
                <View class="gap-1">
                  <Each of={sessionArtifacts()} key={(a) => a.path}>
                    {(art) => (
                      <View class="flex-row items-center gap-2 rounded-lg px-2 py-1.5 hover:bg-sidebar-accent">
                        <View
                          testID={`inspector-artifact-${art().name}`}
                          role="button"
                          accessibilityLabel={`Open ${art().name}`}
                          class="flex-1 flex-row items-center gap-2"
                          onPress={() => void openArtifact(art().path, false)}
                        >
                          <FileDocIcon size={14} color="#007AFF" />
                          <Text
                            numberOfLines={1}
                            class="text-[12px] text-sidebar-foreground flex-1"
                          >
                            {art().name}
                          </Text>
                        </View>
                        <View
                          role="button"
                          accessibilityLabel={`Reveal ${art().name}`}
                          class="px-1.5 py-0.5 rounded bg-background/70 hover:bg-background"
                          onPress={() => void openArtifact(art().path, true)}
                        >
                          <Text class="text-[10px] text-muted-foreground">
                            Reveal
                          </Text>
                        </View>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </View>

            {/* Workspace Files Section */}
            <View class="gap-2">
              <Text class="text-[11px] font-semibold text-muted-foreground">
                Workspace Files
              </Text>
              <Input
                testID="inspector-file-search"
                placeholder="Filter workspace files..."
                value={workspaceFileQuery()}
                onChange={(e) => void refreshWorkspaceFiles(e.value)}
                class="rounded-lg border border-input bg-background px-2.5 py-1.5 text-[12px] text-foreground"
              />
              <If
                when={workspaceFiles().length > 0}
                else={
                  <Text class="text-[12px] text-muted-foreground">
                    No matching files.
                  </Text>
                }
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
                        <Text
                          numberOfLines={1}
                          class="text-[12px] text-sidebar-foreground"
                        >
                          {file()}
                        </Text>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </View>

            {/* Run & Tool Activity Section */}
            <View class="gap-1.5">
              <Text class="text-[11px] font-semibold text-muted-foreground">
                Run Activity
              </Text>
              <If when={isStreamingActive()}>
                <View class="rounded-lg border border-primary/40 bg-primary/10 px-2.5 py-2">
                  <Text class="text-[12px] font-medium text-foreground">
                    Running active turn ({streamingElapsedSec()}s)
                  </Text>
                </View>
              </If>
              <If
                when={sessionRunActivity().length > 0}
                else={
                  <If when={!isStreamingActive()}>
                    <Text class="text-[12px] text-muted-foreground">
                      No recent tool or command runs.
                    </Text>
                  </If>
                }
              >
                <View class="gap-1">
                  <Each
                    of={sessionRunActivity()}
                    key={(row, i) => `${row.runId}-${i}`}
                  >
                    {(row) => (
                      <View class="rounded-lg border border-border bg-background/70 px-2.5 py-1.5">
                        <Text
                          numberOfLines={2}
                          class="text-[12px] text-foreground"
                        >
                          {row().label}
                        </Text>
                      </View>
                    )}
                  </Each>
                </View>
              </If>
            </View>
          </View>
        </Scroll>
      </View>
    </If>
  );
}
