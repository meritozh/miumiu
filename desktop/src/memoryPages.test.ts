import { expect, test } from "nsh/test";
import { appendPage, firstSlice, sectionHeading } from "./memoryPages";
import type { MemoryView } from "./types";

const row = (id: string, revisedAtMs = 0): MemoryView => ({
  id, revisedAtMs, revision: 1, text: id, tier: "observed", class: "personal", scope: "Global", sources: [],
});

test("a pending-only class page still has a continuation", () => {
  const slice = firstSlice("personal", { memories: [row("a"), { ...row("b"), tier: "inferred" }], next: "more" });
  expect(slice.items).toEqual([]);
  expect(slice.next).toBe("more");
  expect(sectionHeading(slice)).toEqual({ count: 0, more: true });
});

test("review preserves server order and the first occurrence across pages", () => {
  const first = firstSlice("review", { memories: [row("a", 1), row("b", 2)], next: "more" });
  const last = appendPage("review", first, { memories: [row("a", 3), row("c", 4)], next: null }, "cycle");
  expect(last.items).toEqual([row("a", 1), row("b", 2), row("c", 4)]);
  expect(sectionHeading(last)).toEqual({ count: 3, more: false });
});

test("a cursor cycle fails with the supplied message without advancing the slice", () => {
  const first = firstSlice("review", { memories: [], next: "a" });
  const second = appendPage("review", first, { memories: [], next: "b" }, "cycle");
  expect(() => appendPage("review", second, { memories: [], next: "a" }, "repeated cursor"))
    .toThrow("repeated cursor");
  expect(second.seen).toEqual(["a", "b"]);
});
