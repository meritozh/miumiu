import { linkedSignal, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { MEMORY_SECTIONS, pending, sectionHeading, type MemorySectionKey } from "../memoryPages";
import { distillationErrorLabel, formatMemoryTime, memoryClassLabel, memoryTierLabel, memorySourceText } from "../memoryLabels";
import {
  activeProject,
  addMemory,
  confirmMemory,
  clearDistilledMemories,
  dismissDistillationFailure,
  dismissedDistillationStreak,
  distillationFailure,
  distillationHealth,
  editMemory,
  forgetMemory,
  memoryDetail,
  memoryDistillation,
  loadMoreMemories,
  memorySections,
  memoryListEmpty,
  memoryListError,
  memoryListLoading,
  type MemoryListError,
  sessions,
  undoMerge,
} from "../store";
import type { MemoryClass, MemoryDetail, MemoryView } from "../types";
import { Button, INPUT_CLASS, PillOption } from "./ui";

const CLASSES = MEMORY_SECTIONS.filter(key => key !== "review");
const ROW_ACTION = "rounded-md px-2 py-0.5 hover:bg-secondary";
const ROW_ACTION_TEXT = "text-[12px] text-muted-foreground";

function memoryListErrorText(error: MemoryListError): string {
  return error.kind === "disabled" ? t("errors.memoryNotEnabled") : error.message;
}

function sessionTitle(sessionId: string): string {
  return sessions().find((s) => s.head.id === sessionId)?.title || sessionId;
}

function MemorySources(props: { detail: MemoryDetail }) {
  return (
    <View testID={`memory-sources-${props.detail.memory.id}`} class="gap-1 rounded-lg bg-secondary px-2.5 py-2">
      <If when={props.detail.merged?.length}>
        <Text class="text-[12px] font-medium text-foreground">
          {pending(props.detail.memory) ? t("memories.row.replaces") : t("memories.row.mergedFrom")}
        </Text>
        <Each of={props.detail.merged ?? []} key={(m) => m.memory.id}>
          {(member) => (
            <View class="gap-0.5">
              <Text class="text-[12px] text-foreground">{member().memory.text}</Text>
              <If when={pending(props.detail.memory) && !member().current}>
                <Text class="text-[11px] text-destructive">{t("memories.row.changed")}</Text>
              </If>
            </View>
          )}
        </Each>
      </If>
      <If
        when={props.detail.sources.length > 0}
        else={<Text class="text-[12px] text-muted-foreground">{t("memories.sources.none")}</Text>}
      >
        <Each of={props.detail.sources} key={(s) => `${s.sessionId}:${s.sequence}`}>
          {(source) => (
            <View class="gap-0.5">
              <Text class="text-[11px] text-muted-foreground">{sessionTitle(source().sessionId)}</Text>
              <Text class="text-[12px] text-foreground">{memorySourceText(source())}</Text>
            </View>
          )}
        </Each>
      </If>
    </View>
  );
}

function MemoryRow(props: { memory: MemoryView }) {
  // An inbox hint may replace the row while the owner is typing.
  const editBase = signal<MemoryView | null>(null);
  const draft = signal("");
  // A member can change without changing the proposal revision.
  const sources = linkedSignal((): MemoryDetail | null => {
    void props.memory;
    return null;
  });
  const isMerge = () => (props.memory.merges?.length ?? 0) > 0;
  const id = () => props.memory.id;

  const startEdit = () => {
    draft.set(props.memory.text);
    editBase.set(props.memory);
  };
  const saveEdit = async () => {
    const text = draft().trim();
    const base = editBase();
    if (!text || !base) return;
    const saved = pending(base)
      ? await confirmMemory(base, text)
      : text === base.text || await editMemory(base, text);
    if (saved) editBase.set(null);
  };
  const toggleSources = async () => {
    if (sources()) {
      sources.set(null);
      return;
    }
    const row = props.memory;
    const detail = await memoryDetail(row.id);
    if (detail && row === props.memory) sources.set(detail);
  };

  return (
    <View testID={`memory-${id()}`} class="rounded-xl border border-border bg-background p-3 gap-2">
      <If
        when={editBase() !== null}
        else={<Text class="text-[13px] text-foreground">{props.memory.text}</Text>}
      >
        <Input
          testID={`memory-edit-input-${id()}`}
          multiline={true}
          value={draft()}
          onChange={(e) => draft.set(e.value)}
          class={`min-h-[60px] ${INPUT_CLASS}`}
        />
      </If>
      <If when={editBase() !== null && editBase()?.revision !== props.memory.revision}>
        <Text class="text-[12px] text-muted-foreground">{t("memories.row.latest", { text: props.memory.text })}</Text>
      </If>
      <View class="flex-row items-center gap-2">
        <View class="rounded-md bg-secondary px-2 py-0.5">
          <Text class="text-[11px] font-medium text-foreground">{memoryTierLabel(props.memory.tier)}</Text>
        </View>
        <If when={isMerge()}>
          <View class="rounded-md bg-primary/10 px-2 py-0.5">
            <Text class="text-[11px] font-medium text-primary">
              {pending(props.memory) ? t("memories.row.merge") : t("memories.row.merged")}
            </Text>
          </View>
        </If>
        <Text class="text-[11px] text-muted-foreground">{memoryClassLabel(props.memory.class)}</Text>
        <Text class="text-[11px] text-muted-foreground">{formatMemoryTime(props.memory.revisedAtMs)}</Text>
      </View>
      <If when={props.memory.scope !== "Global"}>
        <Text class="text-[12px] text-muted-foreground">
          {t("memories.row.project", { id: props.memory.scope === "Global" ? "" : props.memory.scope.Project })}
        </Text>
      </If>
      <View class="flex-row justify-end">
        <If
          when={editBase() !== null}
          else={
            <View class="flex-row items-center gap-1">
              <Button
                testID={`memory-sources-btn-${id()}`}
                label={sources() ? t("memories.row.hideSources") : t("memories.row.sources")}
                class={ROW_ACTION}
                textClass={ROW_ACTION_TEXT}
                onPress={() => void toggleSources()}
              />
              <If when={isMerge() && !pending(props.memory)}>
                <Button
                  testID={`memory-undo-merge-${id()}`}
                  label={t("memories.row.undoMerge")}
                  class={ROW_ACTION}
                  textClass={ROW_ACTION_TEXT}
                  onPress={() => void undoMerge(props.memory)}
                />
              </If>
              <If when={pending(props.memory)}>
                <Button
                  testID={`memory-confirm-btn-${id()}`}
                  label={t("memories.row.confirm")}
                  class="rounded-md bg-primary px-2 py-0.5"
                  textClass="text-[12px] font-medium text-white"
                  onPress={() => void confirmMemory(props.memory)}
                />
              </If>
              <Button
                testID={`memory-edit-btn-${id()}`}
                label={pending(props.memory) ? t("memories.row.editConfirm") : t("memories.row.edit")}
                class={ROW_ACTION}
                textClass={ROW_ACTION_TEXT}
                onPress={startEdit}
              />
              <Button
                testID={`memory-forget-btn-${id()}`}
                label={t("memories.row.forget")}
                class={ROW_ACTION}
                textClass="text-[12px] text-destructive"
                onPress={() => void forgetMemory(props.memory)}
              />
            </View>
          }
        >
          <View class="flex-row items-center gap-1">
            <Button
              testID={`memory-cancel-btn-${id()}`}
              label={t("common.cancel")}
              class={ROW_ACTION}
              textClass={ROW_ACTION_TEXT}
              onPress={() => editBase.set(null)}
            />
            <Button
              testID={`memory-save-btn-${id()}`}
              label={pending(props.memory) ? t("memories.row.confirm") : t("common.save")}
              class="rounded-md bg-primary px-2.5 py-0.5"
              textClass="text-[12px] font-medium text-white"
              onPress={() => void saveEdit()}
            />
          </View>
        </If>
      </View>
      <If when={sources()}>
        {(detail) => <MemorySources detail={detail()} />}
      </If>
    </View>
  );
}

function emptyMessage(key: MemorySectionKey): string {
  switch (key) {
    case "review": return t("memories.empty.review");
    case "personal": return t("memories.empty.personal");
    case "feedback": return t("memories.empty.feedback");
    case "project": return t("memories.empty.project");
    case "knowledge": return t("memories.empty.knowledge");
  }
}

function MemorySection(props: { memoryClass: MemorySectionKey }) {
  const slice = () => memorySections()[props.memoryClass];
  const heading = () => {
    const label = props.memoryClass === "review" ? t("memories.review") : memoryClassLabel(props.memoryClass);
    const { count, more } = sectionHeading(slice());
    return more ? t("memories.sectionMore", { label, count }) : t("memories.section", { label, count });
  };
  return (
    <View testID={`memory-section-${props.memoryClass}`} class="rounded-2xl border border-border bg-card p-4 gap-3">
      <Text class="text-[14px] font-semibold text-foreground">{heading()}</Text>
      <If when={slice().items.length === 0 && slice().next === null}>
        <Text class="text-[12px] text-muted-foreground">{emptyMessage(props.memoryClass)}</Text>
      </If>
      <If when={slice().items.length > 0}>
        <View class="gap-2">
          <Each of={slice().items} key={(m) => m.id}>
            {(m) => <MemoryRow memory={m()} />}
          </Each>
        </View>
      </If>
      <If when={slice().error}>
        {(err) => (
          <Text testID={`memory-load-more-error-${props.memoryClass}`} class="text-[12px] text-destructive">{err()}</Text>
        )}
      </If>
      <If when={slice().next !== null}>
        <Button
          testID={`memory-load-more-${props.memoryClass}`}
          label={slice().loading ? t("memories.loadingMore") : t("memories.loadMore")}
          class={ROW_ACTION}
          textClass="text-[13px] font-medium text-foreground"
          disabled={slice().loading || memoryListLoading()}
          onPress={() => void loadMoreMemories(props.memoryClass)}
        />
      </If>
    </View>
  );
}

/** Proposals stay in Review until the owner confirms or forgets them. */
export function MemoriesView(props: { showChat: () => void }) {
  const newClass = signal<MemoryClass>("personal");
  const newText = signal("");
  const confirmingClear = signal(false);
  const visibleFailure = () => {
    const failure = distillationFailure();
    return failure && failure.sinceMs !== dismissedDistillationStreak() ? failure : null;
  };
  const lastSuccessTime = () => {
    const ms = distillationHealth()?.lastSuccessMs;
    return ms == null ? null : formatMemoryTime(ms);
  };
  /** How many distilled memories the last clear forgot. */
  const forgottenCount = signal<number | null>(null);

  const handleAdd = async () => {
    const text = newText().trim();
    if (!text) return;
    const project = activeProject();
    if (newClass() === "project" && !project) return;
    const scope = newClass() === "project" && project ? { Project: project.id } : "Global";
    if (await addMemory(newClass(), text, scope)) newText.set("");
  };
  const handleClear = async () => {
    confirmingClear.set(false);
    const forgotten = await clearDistilledMemories();
    if (forgotten !== null) forgottenCount.set(forgotten);
  };

  return (
    <Scroll class="flex-1 bg-background" contentClass="px-8 py-6" scrollbar={true}>
      <View testID="memories-view" class="w-full max-w-[720px] self-center gap-6">
        <View class="flex-row items-center justify-between">
          <View class="flex-1 pr-4">
            <Text class="text-[20px] font-semibold text-foreground">{t("memories.title")}</Text>
            <Text class="text-[12px] text-muted-foreground mt-0.5">{t("memories.subtitle")}</Text>
          </View>
          <Button
            testID="memories-back-btn"
            label={t("common.backToChat")}
            class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
            textClass="text-[13px] font-medium text-foreground"
            onPress={props.showChat}
          />
        </View>

        <If when={memoryDistillation() === "disabled" || memoryDistillation() === "unrouted"}>
          <View testID="memories-distillation-notice" class="rounded-xl border border-border bg-secondary px-4 py-2.5">
            <Text class="text-[13px] text-foreground">
              {memoryDistillation() === "disabled" ? t("memories.distillation.disabled") : t("memories.distillation.unrouted")}
            </Text>
          </View>
        </If>

        <If when={visibleFailure()}>
          {(failure) => (
            <View testID="memories-distillation-failure" class="rounded-xl border border-destructive/40 bg-destructive/10 px-4 py-3 gap-1.5">
              <View class="flex-row items-center justify-between">
                <Text class="flex-1 text-[13px] font-semibold text-foreground">{t("memories.distillation.failing.title")}</Text>
                <Button
                  testID="memories-distillation-dismiss"
                  label={t("common.dismiss")}
                  class={ROW_ACTION}
                  textClass={ROW_ACTION_TEXT}
                  onPress={() => dismissDistillationFailure(failure().sinceMs)}
                />
              </View>
              <Text class="text-[13px] text-foreground">{distillationErrorLabel(failure().kind)}</Text>
              <If when={failure().sessions > 0}>
                <Text class="text-[12px] text-muted-foreground">
                  {t("memories.distillation.failing.sessions", { count: failure().sessions })}
                </Text>
              </If>
              <Text class="text-[12px] text-muted-foreground">
                {t("memories.distillation.failing.retry", { time: formatMemoryTime(failure().nextRetryMs) })}
              </Text>
              <If when={lastSuccessTime()}>
                {(time) => (
                  <Text class="text-[12px] text-muted-foreground">
                    {t("memories.distillation.failing.lastSuccess", { time: time() })}
                  </Text>
                )}
              </If>
            </View>
          )}
        </If>

        <If when={forgottenCount() !== null}>
          <View testID="memories-banner" class="rounded-xl border border-primary/40 bg-primary/10 px-4 py-2.5">
            <Text class="text-[13px] text-foreground">{t("memories.forgotten", { count: forgottenCount() ?? 0 })}</Text>
          </View>
        </If>

        <If when={memoryListError()}>
          {(err) => (
            <View testID="memories-error" class="rounded-xl border border-destructive/40 bg-destructive/10 px-4 py-2.5">
              <Text class="text-[13px] text-destructive">{memoryListErrorText(err())}</Text>
            </View>
          )}
        </If>

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">{t("memories.add.title")}</Text>
          <View class="flex-row items-center gap-1.5">
            <Each of={CLASSES.filter(c => c !== "project" || activeProject() !== null)} key={(c) => c}>
              {(c) => (
                <PillOption
                  testID={`memory-add-class-${c()}`}
                  label={memoryClassLabel(c())}
                  active={newClass() === c()}
                  onPress={() => newClass.set(c())}
                />
              )}
            </Each>
          </View>
          <If when={newClass() === "project"}>
            <Text class="text-[12px] text-muted-foreground">{t("memories.row.project", { id: activeProject()?.name ?? "" })}</Text>
          </If>
          <Input
            testID="memory-add-input"
            multiline={true}
            placeholder={t("memories.add.placeholder")}
            value={newText()}
            onChange={(e) => newText.set(e.value)}
            class={`min-h-[60px] ${INPUT_CLASS}`}
          />
          <View class="flex-row justify-end">
            <Button
              testID="memory-add-btn"
              label={t("memories.add.button")}
              class={`rounded-lg px-4 py-1.5 ${newText().trim() ? "bg-primary" : "bg-muted"}`}
              textClass={`text-[13px] font-medium ${newText().trim() ? "text-white" : "text-muted-foreground"}`}
              onPress={() => void handleAdd()}
            />
          </View>
        </View>

        <If when={memoryListLoading() && memoryListEmpty()}>
          <Text class="text-[12px] text-muted-foreground">{t("memories.loading")}</Text>
        </If>

        <MemorySection memoryClass="review" />
        <Each of={CLASSES} key={(c) => c}>
          {(c) => <MemorySection memoryClass={c()} />}
        </Each>

        <View class="rounded-2xl border border-border bg-card p-4 gap-3 mb-4">
          <Text class="text-[14px] font-semibold text-foreground">{t("memories.clear.title")}</Text>
          <Text class="text-[12px] text-muted-foreground">{t("memories.clear.body")}</Text>
          <If
            when={confirmingClear()}
            else={
              <Button
                testID="memories-clear-btn"
                label={t("memories.clear.button")}
                class="self-start rounded-lg border border-destructive/40 px-3 py-1.5 hover:bg-destructive/10"
                textClass="text-[12px] font-medium text-destructive"
                onPress={() => confirmingClear.set(true)}
              />
            }
          >
            <View testID="memories-clear-confirm" class="flex-row items-center gap-2">
              <Text class="text-[12px] text-foreground flex-1">{t("memories.clear.confirm")}</Text>
              <Button
                testID="memories-clear-cancel-btn"
                label={t("common.cancel")}
                class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
                textClass="text-[12px] text-foreground"
                onPress={() => confirmingClear.set(false)}
              />
              <Button
                testID="memories-clear-confirm-btn"
                label={t("common.clear")}
                class="rounded-lg bg-destructive px-3 py-1.5"
                textClass="text-[12px] font-medium text-white"
                onPress={() => void handleClear()}
              />
            </View>
          </If>
        </View>
      </View>
    </Scroll>
  );
}
