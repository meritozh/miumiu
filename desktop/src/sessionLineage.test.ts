import { expect, test } from "nsh/test";
import { branchOrigin, orderLineage } from "./sessionLineage";
import type { Mode, Session } from "./watch";

function session(id: string, source?: string): Session {
  const ceiling: Mode = { runtime: "auto", interaction: "default" };
  return {
    head: {
      id, parent: null, projectId: null, workspaceRoot: "/", agent: "test", memory: true, ceiling, visibleFrom: 0,
      route: { binding: "default", model: "old", reasoningEffort: null },
      forkedFrom: source ? { session: source, at: 1 } : null,
    },
    title: null, mode: { ...ceiling, fallback: false }, lastTurn: 1, state: null, lastActivityMs: 0, expiredAtMs: null,
  };
}

function order(rows: Session[]) {
  const result = orderLineage(rows);
  expect(result.map(r => r.session.head.id).sort()).toEqual(rows.map(r => r.head.id).sort());
  return result.map(r => [r.session.head.id, r.depth]);
}

test("lineage orders families by first activity and siblings by input order", () => {
  const src = session("src");
  const other = session("other");
  const child = session("child", "src");
  expect(order([src, other])).toEqual([["src", 0], ["other", 0]]);
  expect(order([src, other, child])).toEqual([["src", 0], ["child", 1], ["other", 0]]);
  expect(order([child, other, src])).toEqual([["src", 0], ["child", 1], ["other", 0]]);
  expect(order([child, session("next", "src"), src, session("leaf", "child")]))
    .toEqual([["src", 0], ["child", 1], ["leaf", 2], ["next", 1]]);
});

test("lineage promotes absent or self sources and terminates on cycles", () => {
  expect(order([session("a", "outside"), session("b", "b")])).toEqual([["a", 0], ["b", 0]]);
  expect(order([session("a", "b"), session("b", "a")])).toEqual([["a", 0], ["b", 1]]);
  expect(order([session("a", "b"), session("b", "c"), session("c", "b"), session("z")]))
    .toEqual([["b", 0], ["a", 1], ["c", 1], ["z", 0]]);
});

test("lineage caps indentation without losing descendants", () => {
  expect(order(["a", "b", "c", "d", "e", "f"].map((id, i, ids) => session(id, ids[i - 1]))))
    .toEqual([["a", 0], ["b", 1], ["c", 2], ["d", 3], ["e", 3], ["f", 3]]);
});

test("branch origin distinguishes roots, missing sources and live sources", () => {
  const src = session("a");
  const branch = session("b", "a");
  expect(branchOrigin(src, [], [])).toBe(null);
  expect(branchOrigin(branch, [], [])).toEqual({ source: null, sourceRunning: false, changes: [] });
  const states: Session["state"][] = ["running", "stopping", { ended: "completed" }, null];
  for (const state of states) {
    src.state = state;
    expect(branchOrigin(branch, [src], [])).toEqual({
      source: src, sourceRunning: state === "running" || state === "stopping", changes: [],
    });
  }
});

test("only the branch that drops memory announces Incognito", () => {
  const src = session("a");
  const branch = session("b", "a");
  branch.head.memory = false;
  expect(branchOrigin(branch, [src], [])?.changes).toEqual([{ kind: "memory", from: true, to: false }]);
  const next = session("c", "b");
  next.head.memory = false;
  expect(branchOrigin(next, [branch], [])?.changes).toEqual([]);
});

test("branch changes use immutable heads, resolve names and suppress route changes across agents", () => {
  const src = session("a");
  const branch = session("b", "a");
  branch.mode.runtime = "full-access";
  expect(branchOrigin(branch, [src], [])?.changes).toEqual([]);
  branch.head.route = { binding: "pinned", model: "new", reasoningEffort: "high" };
  expect(branchOrigin(branch, [src], [{
    id: "old", name: "Original", owner: "test", wire: "responses",
    limit: { context: 100, output: 10, input: null }, reasoning: [],
  }])?.changes).toEqual([
    { kind: "model", from: "Original", to: "new" },
    { kind: "effort", from: null, to: "high" },
  ]);
  branch.head.agent = "other";
  const agent = { kind: "agent", from: "test", to: "other" };
  expect(branchOrigin(branch, [src], [])?.changes).toEqual([agent]);
  branch.head.ceiling.interaction = "plan";
  const mode = { kind: "mode", from: src.head.ceiling, to: branch.head.ceiling };
  expect(branchOrigin(branch, [src], [])?.changes).toEqual([agent, mode]);
  branch.head.agent = src.head.agent;
  branch.head.route = null;
  expect(branchOrigin(branch, [src], [])?.changes).toEqual([mode]);
});
