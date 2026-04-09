import { assertEquals } from "jsr:@std/assert";
import { describe, it } from "jsr:@std/testing/bdd";
import {
  computeEvolutionSignals,
  decideDreamAction,
  decideForegroundAction,
  decideTierAction,
} from "../../src/memory/evolution.ts";

describe("computeEvolutionSignals", () => {
  it("computes all signals from input", () => {
    const signals = computeEvolutionSignals({
      mentionCount: 3,
      reuseCount: 2,
      correctedCount: 1,
      contradictionCount: 0,
      lastUsedAtTs: 1000,
      nowTs: 5000,
    });
    assertEquals(signals.mentionStrength, 3);
    assertEquals(signals.reuseStrength, 2);
    assertEquals(signals.correctionPressure, 1);
    assertEquals(signals.contradictionPressure, 0);
    assertEquals(signals.staleness, 4000);
    assertEquals(signals.instability, 1);
  });

  it("handles null lastUsedAtTs as max staleness", () => {
    const signals = computeEvolutionSignals({
      mentionCount: 0,
      reuseCount: 0,
      correctedCount: 0,
      contradictionCount: 0,
      lastUsedAtTs: null,
      nowTs: 5000,
    });
    assertEquals(signals.staleness, 5000);
  });
});

describe("decideForegroundAction", () => {
  it("defers identity-critical to dream", () => {
    const action = decideForegroundAction({
      isIdentityCritical: true,
      mentionStrength: 5,
      correctionPressure: 0,
      contradictionPressure: 0,
    });
    assertEquals(action.type, "candidate_created");
  });

  it("defers when contradiction pressure exists", () => {
    const action = decideForegroundAction({
      isIdentityCritical: false,
      mentionStrength: 5,
      correctionPressure: 0,
      contradictionPressure: 1,
    });
    assertEquals(action.type, "candidate_created");
  });

  it("promotes when mention strength >= 3", () => {
    const action = decideForegroundAction({
      isIdentityCritical: false,
      mentionStrength: 3,
      correctionPressure: 0,
      contradictionPressure: 0,
    });
    assertEquals(action.type, "memory_promoted");
  });

  it("collects evidence by default", () => {
    const action = decideForegroundAction({
      isIdentityCritical: false,
      mentionStrength: 1,
      correctionPressure: 0,
      contradictionPressure: 0,
    });
    assertEquals(action.type, "candidate_created");
  });
});

describe("decideDreamAction", () => {
  it("conflicts identity-critical with contradictions", () => {
    const action = decideDreamAction({
      isIdentityCritical: true,
      mentionStrength: 0,
      reuseStrength: 0,
      staleness: 0,
      contradictionPressure: 1,
    });
    assertEquals(action.type, "memory_conflicted");
  });

  it("prunes stale low-signal memories", () => {
    const action = decideDreamAction({
      isIdentityCritical: false,
      mentionStrength: 0,
      reuseStrength: 0,
      staleness: 10_000,
      contradictionPressure: 0,
    });
    assertEquals(action.type, "memory_pruned");
  });

  it("promotes durable memories", () => {
    const action = decideDreamAction({
      isIdentityCritical: false,
      mentionStrength: 1,
      reuseStrength: 3,
      staleness: 500,
      contradictionPressure: 0,
    });
    assertEquals(action.type, "memory_promoted");
  });

  it("downgrades by default", () => {
    const action = decideDreamAction({
      isIdentityCritical: false,
      mentionStrength: 1,
      reuseStrength: 1,
      staleness: 500,
      contradictionPressure: 0,
    });
    assertEquals(action.type, "memory_downgraded");
  });
});

describe("decideTierAction", () => {
  it("marks conflicted at high contradiction risk", () => {
    const action = decideTierAction({
      importanceScore: 0.5,
      coreIdentityScore: 0.5,
      mentionCount: 5,
      reuseCount: 5,
      contradictionRisk: 0.8,
    });
    assertEquals(action, "mark_conflicted");
  });

  it("promotes to long tier", () => {
    const action = decideTierAction({
      importanceScore: 0.9,
      coreIdentityScore: 0.9,
      mentionCount: 3,
      reuseCount: 0,
      contradictionRisk: 0.1,
    });
    assertEquals(action, "promote_to_long");
  });

  it("promotes to middle tier", () => {
    const action = decideTierAction({
      importanceScore: 0.6,
      coreIdentityScore: 0.3,
      mentionCount: 0,
      reuseCount: 0,
      contradictionRisk: 0.1,
    });
    assertEquals(action, "promote_to_middle");
  });

  it("keeps short by default", () => {
    const action = decideTierAction({
      importanceScore: 0.3,
      coreIdentityScore: 0.2,
      mentionCount: 0,
      reuseCount: 0,
      contradictionRisk: 0.1,
    });
    assertEquals(action, "keep_short");
  });
});
