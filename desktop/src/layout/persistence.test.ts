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
