import { Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import {
  formatMemoryTime,
  MEMORY_CLASS_LABELS,
  MEMORY_ORIGIN_LABELS,
  memorySourceText,
} from "../memoryLabels";
import {
  addMemory,
  clearDistilledMemories,
  editMemory,
  forgetMemory,
  mainPanel,
  memoryDetail,
  memoryList,
  memoryListError,
  memoryListLoading,
  sessions,
} from "../store";
import type { MemoryClass, MemorySourceView, MemoryView } from "../types";
import { Button, INPUT_CLASS, PillOption } from "./ui";

const CLASSES: MemoryClass[] = ["personal", "knowledge"];
const ROW_ACTION = "rounded-md px-2 py-0.5 hover:bg-secondary";
const ROW_ACTION_TEXT = "text-[12px] text-muted-foreground";

function sessionTitle(sessionId: string): string {
  return sessions().find((s) => s.session_id === sessionId)?.title || sessionId;
}

function MemorySources(props: { memoryId: string; sources: MemorySourceView[] }) {
  return (
    <View testID={`memory-sources-${props.memoryId}`} class="gap-1 rounded-lg bg-secondary px-2.5 py-2">
      <If
        when={props.sources.length > 0}
        else={<Text class="text-[12px] text-muted-foreground">手写的记忆没有来源。</Text>}
      >
        <Each of={props.sources} key={(s) => `${s.sessionId}:${s.sequence}`}>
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
  const editing = signal(false);
  const draft = signal("");
  const sources = signal<MemorySourceView[] | null>(null);
  const id = () => props.memory.id;

  const startEdit = () => {
    draft.set(props.memory.text);
    editing.set(true);
  };
  const saveEdit = async () => {
    const text = draft().trim();
    if (!text) return;
    if (text === props.memory.text || (await editMemory(props.memory, text))) editing.set(false);
  };
  const toggleSources = async () => {
    if (sources()) {
      sources.set(null);
      return;
    }
    const detail = await memoryDetail(id());
    if (detail) sources.set(detail.sources);
  };

  return (
    <View testID={`memory-${id()}`} class="rounded-xl border border-border bg-background p-3 gap-2">
      <If
        when={editing()}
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
      <View class="flex-row items-center justify-between">
        <Text class="text-[11px] text-muted-foreground">
          {MEMORY_ORIGIN_LABELS[props.memory.origin]} · {formatMemoryTime(props.memory.revisedAtMs)}
        </Text>
        <If
          when={editing()}
          else={
            <View class="flex-row items-center gap-1">
              <Button
                testID={`memory-sources-btn-${id()}`}
                label={sources() ? "收起来源" : "来源"}
                class={ROW_ACTION}
                textClass={ROW_ACTION_TEXT}
                onPress={() => void toggleSources()}
              />
              <Button
                testID={`memory-edit-btn-${id()}`}
                label="编辑"
                class={ROW_ACTION}
                textClass={ROW_ACTION_TEXT}
                onPress={startEdit}
              />
              <Button
                testID={`memory-forget-btn-${id()}`}
                label="遗忘"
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
              label="取消"
              class={ROW_ACTION}
              textClass={ROW_ACTION_TEXT}
              onPress={() => editing.set(false)}
            />
            <Button
              testID={`memory-save-btn-${id()}`}
              label="保存"
              class="rounded-md bg-primary px-2.5 py-0.5"
              textClass="text-[12px] font-medium text-white"
              onPress={() => void saveEdit()}
            />
          </View>
        </If>
      </View>
      <If when={sources()}>
        {(list) => <MemorySources memoryId={id()} sources={list()} />}
      </If>
    </View>
  );
}

function MemorySection(props: { memoryClass: MemoryClass; empty: string }) {
  const items = () => memoryList().filter((m) => m.class === props.memoryClass);
  return (
    <View testID={`memory-section-${props.memoryClass}`} class="rounded-2xl border border-border bg-card p-4 gap-3">
      <Text class="text-[14px] font-semibold text-foreground">
        {MEMORY_CLASS_LABELS[props.memoryClass]}（{items().length}）
      </Text>
      <If when={items().length > 0} else={<Text class="text-[12px] text-muted-foreground">{props.empty}</Text>}>
        <View class="gap-2">
          <Each of={items()} key={(m) => m.id}>
            {(m) => <MemoryRow memory={m()} />}
          </Each>
        </View>
      </If>
    </View>
  );
}

/** The owner's memories: personal and knowledge, distilled or hand-written (`/v1/memories`). */
export function MemoriesView() {
  const newClass = signal<MemoryClass>("personal");
  const newText = signal("");
  const confirmingClear = signal(false);
  const banner = signal<string | null>(null);

  const handleAdd = async () => {
    const text = newText().trim();
    if (!text) return;
    if (await addMemory(newClass(), text)) newText.set("");
  };
  const handleClear = async () => {
    confirmingClear.set(false);
    const forgotten = await clearDistilledMemories();
    if (forgotten !== null) banner.set(`已遗忘 ${forgotten} 条提炼的记忆。`);
  };

  return (
    <Scroll class="flex-1 bg-background" contentClass="px-8 py-6" scrollbar={true}>
      <View testID="memories-view" class="w-full max-w-[720px] self-center gap-6">
        <View class="flex-row items-center justify-between">
          <View class="flex-1 pr-4">
            <Text class="text-[20px] font-semibold text-foreground">记忆</Text>
            <Text class="text-[12px] text-muted-foreground mt-0.5">
              从聊天中提炼或由你手写。个人记忆每次对话都会带上，知识记忆在相关时带上。
            </Text>
          </View>
          <Button
            testID="memories-back-btn"
            label="Back to Chat"
            class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
            textClass="text-[13px] font-medium text-foreground"
            onPress={() => mainPanel.set("chat")}
          />
        </View>

        <If when={banner()}>
          {(text) => (
            <View testID="memories-banner" class="rounded-xl border border-primary/40 bg-primary/10 px-4 py-2.5">
              <Text class="text-[13px] text-foreground">{text()}</Text>
            </View>
          )}
        </If>

        <If when={memoryListError()}>
          {(err) => (
            <View testID="memories-error" class="rounded-xl border border-destructive/40 bg-destructive/10 px-4 py-2.5">
              <Text class="text-[13px] text-destructive">{err()}</Text>
            </View>
          )}
        </If>

        <View class="rounded-2xl border border-border bg-card p-4 gap-3">
          <Text class="text-[14px] font-semibold text-foreground">手写一条</Text>
          <View class="flex-row items-center gap-1.5">
            <Each of={CLASSES} key={(c) => c}>
              {(c) => (
                <PillOption
                  testID={`memory-add-class-${c()}`}
                  label={MEMORY_CLASS_LABELS[c()]}
                  active={newClass() === c()}
                  onPress={() => newClass.set(c())}
                />
              )}
            </Each>
          </View>
          <Input
            testID="memory-add-input"
            multiline={true}
            placeholder="例如：我对花生过敏"
            value={newText()}
            onChange={(e) => newText.set(e.value)}
            class={`min-h-[60px] ${INPUT_CLASS}`}
          />
          <View class="flex-row justify-end">
            <Button
              testID="memory-add-btn"
              label="添加"
              class={`rounded-lg px-4 py-1.5 ${newText().trim() ? "bg-primary" : "bg-muted"}`}
              textClass={`text-[13px] font-medium ${newText().trim() ? "text-white" : "text-muted-foreground"}`}
              onPress={() => void handleAdd()}
            />
          </View>
        </View>

        <If when={memoryListLoading() && memoryList().length === 0}>
          <Text class="text-[12px] text-muted-foreground">正在读取记忆…</Text>
        </If>

        <MemorySection memoryClass="personal" empty="还没有个人记忆。" />
        <MemorySection memoryClass="knowledge" empty="还没有知识记忆。" />

        <View class="rounded-2xl border border-border bg-card p-4 gap-3 mb-4">
          <Text class="text-[14px] font-semibold text-foreground">清除全部提炼的记忆</Text>
          <Text class="text-[12px] text-muted-foreground">
            遗忘所有从聊天中提炼的记忆；你手写或改写过的记忆保留。
          </Text>
          <If
            when={confirmingClear()}
            else={
              <Button
                testID="memories-clear-btn"
                label="清除全部提炼的记忆"
                class="self-start rounded-lg border border-destructive/40 px-3 py-1.5 hover:bg-destructive/10"
                textClass="text-[12px] font-medium text-destructive"
                onPress={() => confirmingClear.set(true)}
              />
            }
          >
            <View testID="memories-clear-confirm" class="flex-row items-center gap-2">
              <Text class="text-[12px] text-foreground flex-1">
                确定遗忘全部提炼的记忆吗？手写的记忆会保留。
              </Text>
              <Button
                testID="memories-clear-cancel-btn"
                label="取消"
                class="rounded-lg border border-border px-3 py-1.5 hover:bg-secondary"
                textClass="text-[12px] text-foreground"
                onPress={() => confirmingClear.set(false)}
              />
              <Button
                testID="memories-clear-confirm-btn"
                label="清除"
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
