import { expect, test } from "nsh/test";
import { nextRequest, resolveGate, triage } from "./inboxTriage";
import type { Gate, Mode, Session } from "./watch";

const approval: Gate = {
  id: "a", root: "root", session: "child", revision: 2, closed: false,
  ask: { kind: "approval", request: null, sessionGrant: true, description: "Run tool" },
};
const question: Gate = {
  ...approval, id: "q", root: "other", session: "other", ask: { kind: "question", text: "Where?" },
};
const effect: Gate = {
  ...question, id: "e", ask: { kind: "confirmEffect", claim: "Rename", call: "mv" },
};

test("triage preserves arrival order within each group and identifies delegated work by its root", () => {
  const ceiling: Mode = { runtime: "auto", interaction: "default" };
  const root: Session = {
    head: { id: "root", parent: null, forkedFrom: null, projectId: "p", workspaceRoot: "/", agent: "test", route: null, memory: true, ceiling, visibleFrom: 0 },
    title: "Trip", mode: { ...ceiling, fallback: false }, lastTurn: 1, state: null, lastActivityMs: 0, expiredAtMs: null,
  };
  const project = { id: "p", name: "Travel", revision: 1, createdAtTs: 0, updatedAtTs: 0 };
  const { requests, verify } = triage("era", [question, effect, approval], [root], [project]);
  expect(requests.map(r => r.preview)).toEqual(["Where?", "Run tool"]);
  expect(requests[0].childSession).toBe(null);
  expect(requests[0].title).toBe(null);
  expect(requests[1]).toEqual({
    locator: { era: "era", root: "root", session: "child", gateId: "a", revision: 2 },
    kind: "approval", title: "Trip", childSession: "child", projectName: "Travel", preview: "Run tool",
  });
  expect(verify.map(r => r.preview)).toEqual(["Rename"]);
  expect(triage(null, [approval], [], [])).toEqual({ requests: [], verify: [] });
});

test("a locator must match the current era and every gate coordinate", () => {
  const loc = triage("era", [approval], [], []).requests[0].locator;
  expect(resolveGate("era", [approval], loc)).toBe(approval);
  expect(resolveGate(null, [approval], loc)).toBe(null);
  for (const change of [{ era: "old" }, { revision: 1 }, { root: "other" }, { session: "root" }, { gateId: "q" }]) {
    expect(resolveGate("era", [approval], { ...loc, ...change })).toBe(null);
  }
});

test("next request prefers another root, then requests before verification", () => {
  const next = (gates: Gate[]) => nextRequest(triage("era", gates, [], []), "root");
  expect(next([effect, approval, question])?.gateId).toBe("q");
  expect(next([approval, effect])?.gateId).toBe("e");
  expect(next([approval])?.gateId).toBe("a");
  expect(next([])).toBe(null);
});
