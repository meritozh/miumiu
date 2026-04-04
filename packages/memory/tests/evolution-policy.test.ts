import { describe, expect, it } from 'vitest';

import {
  decideDreamEvolutionAction,
  decideForegroundEvolutionAction
} from '../src/evolution-policy.js';

describe('evolution policy', () => {
  it('foreground risky evolution defers to dream', () => {
    expect(
      decideForegroundEvolutionAction({
        isIdentityCritical: true,
        correctionPressure: 0,
        contradictionPressure: 0,
        mentionStrength: 5
      })
    ).toEqual({
      type: 'candidate_created',
      reason: 'defer risky evolution to dream'
    });
  });

  it('foreground reinforcement promotes memory after enough mentions', () => {
    expect(
      decideForegroundEvolutionAction({
        isIdentityCritical: false,
        correctionPressure: 0,
        contradictionPressure: 0,
        mentionStrength: 3
      })
    ).toEqual({
      type: 'memory_promoted',
      reason: 'foreground reinforcement threshold reached'
    });
  });

  it('foreground low-signal memory stays a candidate by default', () => {
    expect(
      decideForegroundEvolutionAction({
        isIdentityCritical: false,
        correctionPressure: 0,
        contradictionPressure: 0,
        mentionStrength: 2
      })
    ).toEqual({
      type: 'candidate_created',
      reason: 'collect more evidence before mutation'
    });
  });

  it('dream conflict marks identity-critical contradictions for review', () => {
    expect(
      decideDreamEvolutionAction({
        isIdentityCritical: true,
        staleness: 0,
        mentionStrength: 1,
        reuseStrength: 0,
        contradictionPressure: 1
      })
    ).toEqual({
      type: 'memory_conflicted',
      reason: 'identity-critical memory requires review'
    });
  });

  it('dream conflict takes precedence over prune signals', () => {
    expect(
      decideDreamEvolutionAction({
        isIdentityCritical: true,
        staleness: 10_000,
        mentionStrength: 0,
        reuseStrength: 0,
        contradictionPressure: 1
      })
    ).toEqual({
      type: 'memory_conflicted',
      reason: 'identity-critical memory requires review'
    });
  });

  it('dream stale weak memory prunes', () => {
    expect(
      decideDreamEvolutionAction({
        isIdentityCritical: false,
        staleness: 10_000,
        mentionStrength: 0,
        reuseStrength: 0,
        contradictionPressure: 0
      })
    ).toEqual({
      type: 'memory_pruned',
      reason: 'stale low-signal memory'
    });
  });

  it('dream reuse promotes memory after durable reuse', () => {
    expect(
      decideDreamEvolutionAction({
        isIdentityCritical: false,
        staleness: 0,
        mentionStrength: 0,
        reuseStrength: 3,
        contradictionPressure: 0
      })
    ).toEqual({
      type: 'memory_promoted',
      reason: 'dream confirmed durable usefulness'
    });
  });

  it('dream default path downgrades memory when no stronger rule applies', () => {
    expect(
      decideDreamEvolutionAction({
        isIdentityCritical: false,
        staleness: 9_999,
        mentionStrength: 1,
        reuseStrength: 2,
        contradictionPressure: 0
      })
    ).toEqual({
      type: 'memory_downgraded',
      reason: 'dream reduced retention priority'
    });
  });

  it('dream conflict takes precedence over dream promotion signals', () => {
    expect(
      decideDreamEvolutionAction({
        isIdentityCritical: true,
        staleness: 0,
        mentionStrength: 1,
        reuseStrength: 3,
        contradictionPressure: 1
      })
    ).toEqual({
      type: 'memory_conflicted',
      reason: 'identity-critical memory requires review'
    });
  });
});
