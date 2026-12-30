import { expect, test } from "nsh/test";
import { attentionOf, attentionSections, markSeen, reconcileSeen, settledTurn } from "./sessionAttention";
import type { Mode, Outcome, Session } from "./watch";

function session(id: string, state: Session["state"], lastTurn = 3): Session {
  const ceiling: Mode = { runtime: "auto", interaction: "default" };
  return {
    head: { id, parent: null, forkedFrom: null, projectId: null, workspaceRoot: "/", agent: "test", route: null, memory: true, ceiling, visibleFrom: 0 },
    title: null, mode: { ...ceiling, fallback: false }, lastTurn, state, lastActivityMs: 0, expiredAtMs: null,
  };
}

test("unseen results distinguish replies, failures and owner stops", () => {
  const failures: Outcome[] = ["interrupted", { failed: "error" }, { faulted: "fault" }];
  for (const ended of failures) {
    expect(attentionOf(session("a", { ended }), 0, 2).kind).toBe("failedUnseen");
  }
  expect(attentionOf(session("a", { ended: "completed" }), 0, 2).kind).toBe("finishedUnseen");
  expect(attentionOf(session("a", { ended: "cancelled" }), 0, 2).kind).toBe("idle");
  expect(attentionOf(session("a", null), 0, 2).kind).toBe("idle");
});

test("gates override expiry and expiry overrides work and results", () => {
  const states: Session["state"][] = ["running", "stopping", { ended: "completed" }, { ended: "interrupted" }, null];
  for (const state of states) {
    const row = session("a", state);
    const expired = { ...row, expiredAtMs: 1 };
    for (const candidate of [row, expired]) {
      const attention = attentionOf(candidate, 2, 0);
      expect(attention.kind).toBe("needsOwner");
      expect(attention.kind === "needsOwner" && attention.gates).toBe(2);
    }
    expect(attentionOf(expired, 0, 0).kind).toBe("expired");
  }
  expect(attentionOf(session("a", "running"), 0, 0).kind).toBe("working");
  expect(attentionOf(session("a", "stopping"), 0, 0).kind).toBe("working");
  expect(settledTurn(session("a", "stopping", 0))).toBe(0);
});

test("a running turn can finish unseen or be interrupted across reconnect", () => {
  const seen = reconcileSeen({}, [session("a", "running")], null);
  expect(seen.a).toBe(2);
  const done = session("a", { ended: "completed" });
  const interrupted = session("a", { ended: "interrupted" });
  expect(attentionOf(done, 0, reconcileSeen(seen, [done], null).a).kind).toBe("finishedUnseen");
  expect(attentionOf(interrupted, 0, reconcileSeen(seen, [interrupted], null).a).kind).toBe("failedUnseen");
});

test("reading acknowledges results, inherited turns start quiet and absent ids disappear", () => {
  const done = session("a", { ended: "completed" });
  const fork = session("fork", { ended: "completed" }, 5);
  const seen = reconcileSeen({ a: 2, gone: 1 }, [done, fork], "a");
  expect(seen.a).toBe(3);
  expect(seen.fork).toBe(5);
  expect("gone" in seen).toBe(false);
  expect(attentionOf(fork, 0, seen.fork).kind).toBe("idle");
  expect(attentionOf(fork, 0, undefined).kind).toBe("idle");
});

test("marking seen never regresses or replaces an unchanged baseline", () => {
  const done = session("a", { ended: "completed" });
  const seen = markSeen({}, done);
  expect(seen.a).toBe(3);
  expect(markSeen(seen, done) === seen).toBe(true);
  expect(markSeen(seen, session("a", "stopping")) === seen).toBe(true);
});

test("sections follow priority, omit empty groups and retain session order", () => {
  const rows = [session("z", "running"), session("b", null), session("a", "stopping"),
    session("c", { ended: "completed" }), session("d", null)];
  const sections = attentionSections(rows, { b: 1 }, { c: 2 });
  expect(sections.map(s => s.kind).join()).toBe("needsOwner,working,finishedUnseen");
  expect(sections[1].sessions.map(s => s.head.id).join()).toBe("z,a");
});
