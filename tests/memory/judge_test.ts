import { assert, assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import {
  createLlmJudge,
  heuristicJudge,
  IDENTITY_SIGNALS,
} from "../../src/memory/judge.ts";

describe("heuristicJudge", () => {
  it("scores identity-related content high", () => {
    const scores = heuristicJudge("My name is Alice");
    assert(scores.importanceScore >= 0.9);
    assert(scores.coreIdentityScore >= 0.9);
    assertEquals(scores.contradictionRisk, 0.05);
  });

  it("scores generic content with moderate scores", () => {
    const scores = heuristicJudge("User prefers dark mode");
    assertEquals(scores.importanceScore, 0.65);
    assertEquals(scores.coreIdentityScore, 0.35);
    assertEquals(scores.contradictionRisk, 0.2);
  });
});

describe("createLlmJudge", () => {
  it("falls back to heuristic when LLM router is null", async () => {
    const judge = createLlmJudge(null);
    const scores = await judge("My name is Alice");
    assert(scores.importanceScore >= 0.9);
  });
});
