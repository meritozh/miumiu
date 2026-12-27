import { expect, test } from "nsh/test";
import { defaultLayout, LAYOUT_FORMAT, openPanel, sanitize, togglePanel, visible } from "./doc";

const features = ["knowledge/memory"];
const initial = defaultLayout(features);

test("the workspace starts with chat and sessions and opens memories as a center tab", () => {
  expect(initial.dock.left?.size).toBe(250);
  expect(initial.dock.right?.size).toBe(300);
  expect(visible(initial, "sessions")).toBe(true);
  expect(visible(initial, "inspector")).toBe(false);
  expect(visible(initial, "chat")).toBe(true);
  const next = openPanel(initial, "memories", features);
  expect(visible(next, "chat")).toBe(false);
  expect(visible(next, "memories")).toBe(true);
  expect(visible(openPanel(next, "chat", features), "chat")).toBe(true);
  expect(openPanel(initial, "memories", [])).toEqual(initial);
  expect(visible(togglePanel(initial, "inspector", features), "inspector")).toBe(true);
});

test("read filters unknown, duplicate and unavailable tabs, restores chat and defaults an empty center", () => {
  const raw = { format: LAYOUT_FORMAT, value: { dock: {
    center: { type: "tabs", panels: ["unknown", "memories", "memories"] },
  } } };
  expect(sanitize(raw, [])).toEqual(initial);
  expect(sanitize({ ...raw, format: "future" }, features)).toEqual(initial);
  expect(sanitize(raw, features).dock.center).toEqual({
    type: "split", axis: "horizontal",
    children: [{ type: "tabs", panels: ["memories", "chat"], activeIndex: 0 }],
  });
  raw.value.dock.center.panels = [];
  expect(sanitize(raw, features)).toEqual(initial);
});
