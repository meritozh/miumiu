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
      if (++reads === 2) throw Object.assign(new Error("offline"), { code: "Unavailable" });
      return { format: LAYOUT_FORMAT, revision: reads, value: remote };
    },
    async putLayout(revision) {
      writes.push(revision);
      if (writes.length === 1) throw Object.assign(new Error("offline"), { code: "Unavailable" });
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

for (const action of ["edit", "reset"] as const) {
  test(`a late refresh cannot undo a local ${action} or its commit`, async () => {
    const initial = defaultLayout([]);
    const remote = togglePanel(initial, "sessions", []);
    const adopted: unknown[] = [];
    const writes: unknown[] = [];
    const errors: unknown[] = [];
    let reads = 0;
    let release!: () => void;
    const held = new Promise<void>(resolve => { release = resolve; });
    const sync = layoutPersistence({
      async readLayout() {
        if (++reads === 2) await held;
        return { format: LAYOUT_FORMAT, revision: reads === 3 ? 6 : 4, value: remote };
      },
      async putLayout(revision, doc) {
        writes.push(["PUT", revision, doc.dock.left?.open]);
        return { revision: 5 };
      },
      async deleteLayout(revision) {
        writes.push(["DELETE", revision]);
        return { revision: 5 };
      },
    }, () => [], doc => adopted.push(doc.dock.left?.open), error => errors.push(error));
    await sync.read();
    const refresh = sync.read();
    if (action === "edit") sync.edit(initial);
    else sync.reset();
    await new Promise<void>(resolve => setTimeout(resolve, 550));
    release();
    await refresh;
    expect(adopted).toEqual([false]);
    await sync.read(5);
    await sync.read(4);
    expect(reads).toBe(2);
    expect(writes).toEqual(action === "edit" ? [["PUT", 4, true]] : [["DELETE", 4]]);
    expect(errors).toEqual([]);
    await sync.read(6);
    expect(reads).toBe(3);
    sync.dispose();
  });
}

test("reset after a failed load obtains a revision before deleting on recovery", async () => {
  const remote = togglePanel(defaultLayout([]), "sessions", []);
  const adopted: unknown[] = [];
  const deletes: number[] = [];
  const errors: unknown[] = [];
  let offline = true;
  const sync = layoutPersistence({
    async readLayout() {
      if (offline) throw new Error("offline");
      return { format: LAYOUT_FORMAT, revision: 7, value: remote };
    },
    async putLayout() { throw new Error("unexpected PUT"); },
    async deleteLayout(revision) {
      deletes.push(revision);
      return { revision: 8 };
    },
  }, () => [], doc => adopted.push(doc.dock.left?.open), error => errors.push(error));
  await sync.read();
  sync.reset();
  await Promise.resolve();
  expect(deletes).toEqual([]);
  offline = false;
  await sync.read();
  expect(deletes).toEqual([7]);
  expect(adopted).toEqual([true]);
  expect(errors.length).toBe(2);
  sync.dispose();
});
