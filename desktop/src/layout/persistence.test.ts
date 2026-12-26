import { expect, test } from "nsh/test";
import { defaultLayout, LAYOUT_FORMAT, togglePanel } from "./doc";
import { layoutPersistence } from "./persistence";

test("a remote refresh recovers from failure but cannot replace a pending edit", async () => {
  let reads = 0;
  const initial = defaultLayout([]);
  const remote = togglePanel(initial, "sessions", []);
  const adopted: unknown[] = [];
  const errors: unknown[] = [];
  const sync = layoutPersistence({
    async readLayout() {
      if (++reads === 1) throw new Error("offline");
      return { format: LAYOUT_FORMAT, revision: 1, value: remote };
    },
    async putLayout() { throw new Error("unexpected PUT"); },
    async deleteLayout() { throw new Error("unexpected DELETE"); },
  }, () => [], doc => adopted.push(doc.dock.left?.open), error => errors.push(error));
  await sync.read();
  sync.edit(remote);
  await sync.read();
  sync.edit(initial);
  await sync.read();
  sync.dispose();
  expect(reads).toBe(2);
  expect(adopted).toEqual([true, false]);
  expect(errors.length).toBe(1);
});

test("a failed PUT and refresh keep the workspace and pause writes until recovery", async () => {
  const remote = togglePanel(defaultLayout([]), "sessions", []);
  const edited = togglePanel(remote, "inspector", []);
  const adopted: unknown[] = [];
  const writes: number[] = [];
  const errors: unknown[] = [];
  let reads = 0;
  const sync = layoutPersistence({
    async readLayout() {
      if (++reads === 2) throw new Error("HTTP 503: offline");
      return { format: LAYOUT_FORMAT, revision: reads, value: remote };
    },
    async putLayout(revision) {
      writes.push(revision);
      if (writes.length === 1) throw new Error("HTTP 503: offline");
      return { revision: revision + 1 };
    },
    async deleteLayout() { throw new Error("unexpected DELETE"); },
  }, () => [], doc => adopted.push(doc.dock.left?.open), error => errors.push(error));
  const waitForDebounce = () => new Promise<void>(resolve => setTimeout(resolve, 550));
  await sync.read();
  sync.edit(edited);
  await waitForDebounce();
  expect(reads).toBe(2);
  expect(errors.length).toBe(2);
  expect(adopted).toEqual([false]);
  sync.edit(defaultLayout([]));
  await waitForDebounce();
  expect(writes).toEqual([1]);
  await sync.read();
  expect(adopted).toEqual([false, false]);
  sync.edit(edited);
  await waitForDebounce();
  expect(writes).toEqual([1, 3]);
  sync.dispose();
});
