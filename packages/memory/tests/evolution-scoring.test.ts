import { describe, expect, it } from 'vitest';

import { computeEvolutionSignals } from '../src/evolution-scoring.js';

describe('computeEvolutionSignals', () => {
  it('computes deterministic mention, reuse, correction, and staleness signals', () => {
    const signals = computeEvolutionSignals({
      mentionCount: 4,
      reuseCount: 2,
      correctedCount: 1,
      lastUsedAtTs: 10,
      nowTs: 110,
      contradictionCount: 0
    });

    expect(signals).toEqual({
      mentionStrength: 4,
      reuseStrength: 2,
      correctionPressure: 1,
      contradictionPressure: 0,
      staleness: 100,
      instability: 1
    });
  });
});
