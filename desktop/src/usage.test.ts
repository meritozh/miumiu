import { expect, test } from "nsh/test";
import { cacheHitRate, liveUsage, turnUsage } from "./usage";
import type { Entry, Usage } from "./watch";

const usage: Usage = {
  inputTokens: 20, outputTokens: 3, totalTokens: 23,
  cachedInputTokens: 5, cacheWriteTokens: 2, reasoningTokens: 1,
};
const acp = { ...usage, totalTokens: null, cachedInputTokens: null, cacheWriteTokens: null, reasoningTokens: null };
const end: Entry = { seq: 1, turn: 1, atMs: 0, kind: "turnEnd", outcome: "completed", usage: acp };
const step: Entry = { seq: 2, turn: 2, atMs: 1, kind: "model", items: [], usage };

test("cache hit rate distinguishes zero hits from missing ACP data or no input", () => {
  expect(cacheHitRate(usage)).toBe(0.25);
  expect(cacheHitRate({ ...usage, cachedInputTokens: 0 })).toBe(0);
  expect(cacheHitRate(acp)).toBe(null);
  expect(cacheHitRate({ ...usage, inputTokens: 0 })).toBe(null);
  expect(cacheHitRate({ ...usage, inputTokens: null })).toBe(null);
});

test("only unfinished steps accumulate and a missing field stays unknown", () => {
  const entries = [end, step, { ...step, seq: 3, usage: acp }, { ...step, seq: 4 }];
  expect(turnUsage(entries)).toEqual({ turn: 1, usage: acp });
  expect(liveUsage(entries)).toEqual({ turn: 2, usage: { ...acp, inputTokens: 60, outputTokens: 9 } });
  const finished = [...entries, { ...end, seq: 5, turn: 2, usage }];
  expect(liveUsage(finished)).toBe(null);
  expect(turnUsage(finished)).toEqual({ turn: 2, usage });
  expect(turnUsage([step])).toBe(null);
});
