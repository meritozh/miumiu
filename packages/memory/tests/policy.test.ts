import { describe, expect, it } from 'vitest';
import { decideMemoryAction } from '../src/policy.js';

describe('decideMemoryAction', () => {
  it('promotes repeated identity memories to long-term', () => {
    const action = decideMemoryAction({
      mentionCount: 4,
      reuseCount: 2,
      importanceScore: 0.95,
      coreIdentityScore: 0.92,
      contradictionRisk: 0.05
    });

    expect(action).toEqual({ type: 'promote_to_long', reason: 'high importance and reinforced identity memory' });
  });

  it('marks risky contradictions instead of overwriting immediately', () => {
    const action = decideMemoryAction({
      mentionCount: 1,
      reuseCount: 0,
      importanceScore: 0.7,
      coreIdentityScore: 0.3,
      contradictionRisk: 0.88
    });

    expect(action).toEqual({ type: 'mark_conflicted', reason: 'contradiction risk exceeds overwrite threshold' });
  });
});
