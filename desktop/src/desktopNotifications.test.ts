import { expect, test } from "nsh/test";
import { noticeId, pressTarget, stepNotifications, type NotifySnapshot } from "./desktopNotifications";
import type { Gate, Mode, Outcome, Session } from "./watch";

const root = "sess-1";
const ceiling: Mode = { runtime: "auto", interaction: "default" };
const running: Session = {
  head: { id: root, parent: null, projectId: null, workspaceRoot: "/", agent: "test", route: null, ceiling, visibleFrom: 0 },
  title: null, mode: { ...ceiling, fallback: false }, lastTurn: 3, state: "running", lastActivityMs: 0, expiredAtMs: null,
};
const gate: Gate = {
  root, session: "child", id: "g", revision: 1, closed: false, ask: { kind: "approval", description: "Private" },
};
const base: NotifySnapshot = {
  era: "a", gates: [], sessions: [running], quiet: false, reading: root, active: false,
};
const initial = stepNotifications(null, base).ledger;
const done = (ended: Outcome): Session => ({ ...running, state: { ended } });
const changed = { ...base, gates: [gate], sessions: [done("completed")] };

test("boot, era changes and quiet refreshes absorb gates and results", () => {
  expect(stepNotifications(null, changed).actions).toEqual([]);
  expect(stepNotifications(initial, { ...changed, era: "b" }).actions).toEqual([]);
  expect(stepNotifications(initial, { ...changed, era: null })).toEqual({ ledger: null, actions: [] });
  const quiet = stepNotifications(initial, { ...changed, quiet: true });
  expect(quiet.actions).toEqual([]);
  expect(stepNotifications(quiet.ledger, changed).actions).toEqual([]);
});

test("each new gate wins over the result and follows its revision silently", () => {
  const asks: Gate["ask"][] = [gate.ask, { kind: "question", text: "?" }, { kind: "confirmEffect", claim: "x", call: "y" }];
  for (const ask of asks) {
    const { actions, ledger } = stepNotifications(initial, { ...changed, gates: [{ ...gate, ask }] });
    expect(actions).toEqual([{ kind: "show", root, notice: ask.kind, silent: false }]);
    const target = (revision: number) => ({ kind: "gate", locator: { era: "a", root, session: "child", gateId: "g", revision } });
    const revised = stepNotifications(ledger, { ...changed, gates: [{ ...gate, ask, revision: 2 }] });
    expect(revised.actions).toEqual([]);
    expect(pressTarget(revised.ledger, noticeId(root))).toEqual(target(2));
    expect(pressTarget(ledger, noticeId(root))).toEqual(target(1));
  }
});

test("only known roots notify on completion or failure", () => {
  const finish = (ended: Outcome) => stepNotifications(initial, { ...base, sessions: [done(ended)] }).actions;
  expect(finish("completed")).toEqual([{ kind: "show", root, notice: "replyReady", silent: true }]);
  const failures: Outcome[] = ["interrupted", { failed: "x" }, { faulted: "y" }];
  for (const ended of failures) {
    expect(finish(ended)).toEqual([{ kind: "show", root, notice: "turnFailed", silent: false }]);
  }
  expect(finish("cancelled")).toEqual([]);
  const fork = { ...done("completed"), head: { ...running.head, id: "fork" } };
  expect(stepNotifications(initial, { ...base, sessions: [fork] }).actions).toEqual([]);
});

test("active reading suppresses without replay and closes existing notices like gate resolution", () => {
  const read = stepNotifications(initial, { ...changed, active: true });
  expect(read.actions).toEqual([]);
  expect(stepNotifications(read.ledger, changed).actions).toEqual([]);
  const other = stepNotifications(initial, { ...changed, active: true, reading: "other" });
  expect(other.actions.length).toBe(1);
  for (const snapshot of [{ ...changed, active: true }, { ...changed, gates: [] }]) {
    const closed = stepNotifications(other.ledger, snapshot);
    expect(closed.actions).toEqual([{ kind: "close", root }]);
    expect(closed.ledger?.shown).toEqual({});
  }
});

test("presses fall back to the root on cold start and ignore invalid IDs", () => {
  for (const ledger of [initial, null]) {
    expect(pressTarget(ledger, noticeId(root))).toEqual({ kind: "session", root });
    for (const id of ["", "session:", "foreign:x"]) expect(pressTarget(ledger, id)).toBe(null);
  }
});
