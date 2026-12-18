import { linkedSignal, Overlay, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { bridge } from "../bridge";
import { createProject, deleteProject, projectModal, updateProject } from "../store";
import { CloseIcon, TrashIcon } from "./Icons";
import { Button, Field, FolderField, IconButton, INPUT_CLASS } from "./ui";

export function ProjectModal() {
  // The fields start from the project being edited (empty for a new one) each time the modal opens.
  const editedProject = () => {
    const state = projectModal();
    return state?.mode === "edit" ? state.project : null;
  };
  const name = linkedSignal(() => editedProject()?.name ?? "");
  const workspace = linkedSignal(() => editedProject()?.workspaceRoot ?? "");
  const instructions = linkedSignal(() => editedProject()?.instructions ?? "");
  const saving = signal(false);

  const handleBrowse = async () => {
    const picked = await bridge.pickFolder();
    if (picked) workspace.set(picked);
  };

  const withSaving = async (fn: () => Promise<void>) => {
    if (saving()) return;
    saving.set(true);
    try {
      await fn();
    } finally {
      saving.set(false);
    }
  };

  const handleSubmit = () => {
    const state = projectModal();
    if (!state || !name().trim()) return;
    const payload = {
      name: name(),
      workspaceRoot: workspace() || null,
      instructions: instructions() || null,
    };
    return withSaving(async () => {
      if (state.mode === "create") {
        await createProject(payload);
      } else {
        await updateProject(state.project.id, payload);
      }
    });
  };

  const handleDelete = () => {
    const state = projectModal();
    if (!state || state.mode !== "edit") return;
    return withSaving(() => deleteProject(state.project.id));
  };

  const close = () => projectModal.set(null);

  return (
    <If when={projectModal()}>
      {(state) => (
        <Overlay
          onPressOutside={close}
          onCancel={close}
          class="inset-0 items-center justify-center bg-black/30 p-6"
        >
          <View class="w-[460px] rounded-2xl border border-border bg-card p-5 gap-4 shadow-xl">
            <View class="flex-row items-center justify-between">
              <Text class="text-[16px] font-semibold text-foreground">
                {state().mode === "create" ? t("project.new") : t("project.edit")}
              </Text>
              <IconButton testID="project-modal-close" accessibilityLabel={t("project.closeA11y")} onPress={close}>
                <CloseIcon size={14} />
              </IconButton>
            </View>

            <Field label={t("project.name")}>
              <Input
                testID="project-name-input"
                placeholder={t("project.namePlaceholder")}
                value={name()}
                onChange={(e) => name.set(e.value)}
                onSubmit={() => void handleSubmit()}
                class={INPUT_CLASS}
              />
            </Field>

            <FolderField
              label={t("project.workspace")}
              testID="project-workspace-input"
              browseTestID="project-browse-folder-btn"
              browseLabel={t("project.browseA11y")}
              placeholder={t("project.workspacePlaceholder")}
              value={workspace()}
              onChange={(v) => workspace.set(v)}
              onBrowse={() => void handleBrowse()}
            />

            <Field label={t("project.instructions")}>
              <Input
                testID="project-instructions-input"
                multiline={true}
                placeholder={t("project.instructionsPlaceholder")}
                value={instructions()}
                onChange={(e) => instructions.set(e.value)}
                class={`min-h-[84px] max-h-[160px] ${INPUT_CLASS}`}
              />
            </Field>

            <View class="flex-row items-center justify-between pt-2">
              <If when={state().mode === "edit"} else={<View />}>
                <View
                  testID="project-delete-btn"
                  role="button"
                  accessibilityLabel={t("project.deleteA11y")}
                  class="flex-row items-center gap-1.5 rounded-lg border border-destructive/40 px-3 py-2 hover:bg-destructive/10"
                  onPress={() => void handleDelete()}
                >
                  <TrashIcon size={13} color="#dc2626" />
                  <Text class="text-[12px] font-medium text-destructive">{t("project.delete")}</Text>
                </View>
              </If>

              <View class="flex-row items-center gap-2">
                <Button
                  testID="project-cancel-btn"
                  label={t("common.cancel")}
                  class="rounded-lg border border-border px-3.5 py-2 hover:bg-secondary"
                  textClass="text-[13px] text-foreground"
                  onPress={close}
                />
                <Button
                  testID="project-save-btn"
                  label={state().mode === "create" ? t("project.create") : t("common.save")}
                  accessibilityLabel={t("project.saveA11y")}
                  class={`rounded-lg px-4 py-2 ${name().trim() ? "bg-primary" : "bg-muted"}`}
                  textClass={`text-[13px] font-medium ${
                    name().trim() ? "text-white" : "text-muted-foreground"
                  }`}
                  onPress={() => void handleSubmit()}
                />
              </View>
            </View>
          </View>
        </Overlay>
      )}
    </If>
  );
}
