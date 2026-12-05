import { effect, Overlay, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { bridge } from "../bridge";
import {
  createProject,
  deleteProject,
  projectModal,
  updateProject,
} from "../store";
import { CloseIcon, TrashIcon } from "./Icons";

export function ProjectModal() {
  const name = signal("");
  const workspace = signal("");
  const instructions = signal("");
  const saving = signal(false);

  effect(() => {
    const state = projectModal();
    if (!state) return;
    if (state.mode === "edit") {
      name.set(state.project.name);
      workspace.set(state.project.workspaceRoot ?? "");
      instructions.set(state.project.instructions ?? "");
    } else {
      name.set("");
      workspace.set("");
      instructions.set("");
    }
  });

  const handleBrowse = async () => {
    const picked = await bridge.pickFolder();
    if (picked) workspace.set(picked);
  };

  const handleSubmit = async () => {
    const state = projectModal();
    if (!state || !name().trim() || saving()) return;
    saving.set(true);
    try {
      if (state.mode === "create") {
        await createProject({
          name: name(),
          workspaceRoot: workspace() || null,
          instructions: instructions() || null,
        });
      } else {
        await updateProject(state.project.id, {
          name: name(),
          workspaceRoot: workspace() || null,
          instructions: instructions() || null,
        });
      }
    } finally {
      saving.set(false);
    }
  };

  const handleDelete = async () => {
    const state = projectModal();
    if (!state || state.mode !== "edit" || saving()) return;
    saving.set(true);
    try {
      await deleteProject(state.project.id);
    } finally {
      saving.set(false);
    }
  };

  return (
    <If when={projectModal()}>
      {(state) => (
        <Overlay
          onPressOutside={() => projectModal.set(null)}
          onCancel={() => projectModal.set(null)}
          class="inset-0 items-center justify-center bg-black/30 p-6"
        >
          <View class="w-[460px] rounded-2xl border border-border bg-card p-5 gap-4 shadow-xl">
            <View class="flex-row items-center justify-between">
              <Text class="text-[16px] font-semibold text-foreground">
                {state().mode === "create" ? "New Project" : "Edit Project"}
              </Text>
              <View
                testID="project-modal-close"
                role="button"
                accessibilityLabel="Close modal"
                class="p-1.5 rounded-md hover:bg-secondary"
                onPress={() => projectModal.set(null)}
              >
                <CloseIcon size={14} />
              </View>
            </View>

            <View class="gap-1.5">
              <Text class="text-[12px] font-medium text-muted-foreground">
                Project Name
              </Text>
              <Input
                testID="project-name-input"
                placeholder="e.g. Paris trip"
                value={name()}
                onChange={(e) => name.set(e.value)}
                onSubmit={() => void handleSubmit()}
                class="rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
              />
            </View>

            <View class="gap-1.5">
              <Text class="text-[12px] font-medium text-muted-foreground">
                Workspace Folder (Optional)
              </Text>
              <View class="flex-row items-center gap-2">
                <Input
                  testID="project-workspace-input"
                  placeholder="/path/to/workspace"
                  value={workspace()}
                  onChange={(e) => workspace.set(e.value)}
                  class="flex-1 rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
                />
                <View
                  testID="project-browse-folder-btn"
                  role="button"
                  accessibilityLabel="Browse workspace folder"
                  class="rounded-lg border border-border bg-secondary px-3 py-2 hover:bg-accent"
                  onPress={() => void handleBrowse()}
                >
                  <Text class="text-[12px] font-medium text-foreground">
                    Browse
                  </Text>
                </View>
              </View>
            </View>

            <View class="gap-1.5">
              <Text class="text-[12px] font-medium text-muted-foreground">
                Project Instructions (Optional)
              </Text>
              <Input
                testID="project-instructions-input"
                multiline={true}
                placeholder="Shared system instructions for chats in this project..."
                value={instructions()}
                onChange={(e) => instructions.set(e.value)}
                class="min-h-[84px] max-h-[160px] rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground"
              />
            </View>

            <View class="flex-row items-center justify-between pt-2">
              <If when={state().mode === "edit"} else={<View />}>
                <View
                  testID="project-delete-btn"
                  role="button"
                  accessibilityLabel="Delete Project"
                  class="flex-row items-center gap-1.5 rounded-lg border border-destructive/40 px-3 py-2 hover:bg-destructive/10"
                  onPress={() => void handleDelete()}
                >
                  <TrashIcon size={13} color="#dc2626" />
                  <Text class="text-[12px] font-medium text-destructive">
                    Delete
                  </Text>
                </View>
              </If>

              <View class="flex-row items-center gap-2">
                <View
                  testID="project-cancel-btn"
                  role="button"
                  accessibilityLabel="Cancel"
                  class="rounded-lg border border-border px-3.5 py-2 hover:bg-secondary"
                  onPress={() => projectModal.set(null)}
                >
                  <Text class="text-[13px] text-foreground">Cancel</Text>
                </View>
                <View
                  testID="project-save-btn"
                  role="button"
                  accessibilityLabel="Save Project"
                  class={`rounded-lg px-4 py-2 ${
                    name().trim()
                      ? "bg-[#007AFF] dark:bg-[#0A84FF]"
                      : "bg-muted"
                  }`}
                  onPress={() => void handleSubmit()}
                >
                  <Text
                    class={`text-[13px] font-medium ${
                      name().trim() ? "text-white" : "text-muted-foreground"
                    }`}
                  >
                    {state().mode === "create" ? "Create Project" : "Save"}
                  </Text>
                </View>
              </View>
            </View>
          </View>
        </Overlay>
      )}
    </If>
  );
}
