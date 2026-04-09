import type { EvolutionActionType, EvolutionSignals } from "./types.ts";

// --- Signal Computation ---

export interface EvolutionSignalInput {
  mentionCount: number;
  reuseCount: number;
  correctedCount: number;
  contradictionCount: number;
  lastUsedAtTs: number | null;
  nowTs: number;
}

export function computeEvolutionSignals(
  input: EvolutionSignalInput,
): EvolutionSignals {
  return {
    mentionStrength: input.mentionCount,
    reuseStrength: input.reuseCount,
    correctionPressure: input.correctedCount,
    contradictionPressure: input.contradictionCount,
    staleness: input.lastUsedAtTs === null
      ? input.nowTs
      : Math.max(0, input.nowTs - input.lastUsedAtTs),
    instability: input.correctedCount + input.contradictionCount,
  };
}

// --- Foreground Evolution ---

export interface ForegroundInput {
  isIdentityCritical: boolean;
  mentionStrength: number;
  correctionPressure: number;
  contradictionPressure: number;
}

export interface EvolutionDecision {
  type: EvolutionActionType;
  reason: string;
}

export function decideForegroundAction(
  input: ForegroundInput,
): EvolutionDecision {
  if (
    input.isIdentityCritical ||
    input.correctionPressure > 0 ||
    input.contradictionPressure > 0
  ) {
    return {
      type: "candidate_created",
      reason: "defer risky evolution to dream",
    };
  }

  if (input.mentionStrength >= 3) {
    return {
      type: "memory_promoted",
      reason: "foreground reinforcement threshold reached",
    };
  }

  return {
    type: "candidate_created",
    reason: "collect more evidence before mutation",
  };
}

// --- Dream Evolution ---

export interface DreamInput {
  isIdentityCritical: boolean;
  mentionStrength: number;
  reuseStrength: number;
  staleness: number;
  contradictionPressure: number;
}

export function decideDreamAction(input: DreamInput): EvolutionDecision {
  if (input.isIdentityCritical && input.contradictionPressure > 0) {
    return {
      type: "memory_conflicted",
      reason: "identity-critical memory requires review",
    };
  }

  if (
    input.staleness >= 10_000 &&
    input.mentionStrength === 0 &&
    input.reuseStrength === 0
  ) {
    return { type: "memory_pruned", reason: "stale low-signal memory" };
  }

  if (input.reuseStrength >= 3) {
    return {
      type: "memory_promoted",
      reason: "dream confirmed durable usefulness",
    };
  }

  return {
    type: "memory_downgraded",
    reason: "dream reduced retention priority",
  };
}

// --- Tier Promotion Policy ---

export type TierAction =
  | "mark_conflicted"
  | "promote_to_long"
  | "promote_to_middle"
  | "keep_short";

export interface TierInput {
  importanceScore: number;
  coreIdentityScore: number;
  mentionCount: number;
  reuseCount: number;
  contradictionRisk: number;
}

export function decideTierAction(input: TierInput): TierAction {
  if (input.contradictionRisk >= 0.8) return "mark_conflicted";

  if (
    input.importanceScore >= 0.9 &&
    input.coreIdentityScore >= 0.9 &&
    input.mentionCount >= 3
  ) {
    return "promote_to_long";
  }

  if (
    input.importanceScore >= 0.6 ||
    input.mentionCount >= 2 ||
    input.reuseCount >= 2
  ) {
    return "promote_to_middle";
  }

  return "keep_short";
}
