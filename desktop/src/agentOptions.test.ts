import { expect, test } from "nsh/test";
import { latestAgentOptions, shownOptionValue } from "./agentOptions";
import type { AgentOption, Entry } from "./watch";

const model: AgentOption = {
  id: "model", name: "Model", category: "model", value: { choice: "a" },
  choices: [{ value: "a", name: "Alpha" }, { value: "b", name: "Beta" }],
};
const confirmed: Entry = {
  kind: "external", seq: 3, turn: 1, atMs: 0, update: { configOptions: { options: [model] } },
};

test("options survive later activity but never cross the fork point", () => {
  const entries: Entry[] = [confirmed, { ...confirmed, seq: 4, turn: 2, update: "accepted" }];
  expect(latestAgentOptions(entries, { forkedFrom: null })).toEqual({ turn: 1, options: [model] });
  const head = { forkedFrom: { session: "parent", at: 3 } };
  expect(latestAgentOptions(entries, head)).toBe(null);
  entries.push({ ...confirmed, turn: 2, seq: 5, update: { configOptions: { options: [] } } });
  expect(latestAgentOptions(entries, head)).toEqual({ turn: 2, options: [] });
});

test("chosen values override confirmation including false and unknown choices remain visible", () => {
  const labels = { on: "开", off: "关" };
  expect(shownOptionValue(model, undefined, labels)).toBe("Alpha");
  expect(shownOptionValue(model, { choice: "b" }, labels)).toBe("Beta");
  expect(shownOptionValue(model, { choice: "old" }, labels)).toBe("old");
  const toggle = { ...model, value: { toggle: true }, choices: [] };
  expect(shownOptionValue(toggle, undefined, labels)).toBe("开");
  expect(shownOptionValue(toggle, { toggle: false }, labels)).toBe("关");
});
