import type { EvolutionSignals } from './evolution-types.js';

export interface EvolutionSignalInput {
  mentionCount: number;
  reuseCount: number;
  correctedCount: number;
  contradictionCount: number;
  lastUsedAtTs: number | null;
  nowTs: number;
}

export function computeEvolutionSignals(input: EvolutionSignalInput): EvolutionSignals {
  return {
    mentionStrength: input.mentionCount,
    reuseStrength: input.reuseCount,
    correctionPressure: input.correctedCount,
    contradictionPressure: input.contradictionCount,
    staleness: input.lastUsedAtTs === null ? input.nowTs : Math.max(0, input.nowTs - input.lastUsedAtTs),
    instability: input.correctedCount + input.contradictionCount
  };
}
