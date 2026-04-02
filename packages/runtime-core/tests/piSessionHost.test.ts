import { describe, expect, it } from 'vitest';

import { runPiTurn } from '../src/piSessionHost.js';

describe('runPiTurn', () => {
  it('generates a fallback memory audit when callers do not provide one', () => {
    const response = runPiTurn({
      kind: 'chat',
      text: 'Please remember that I prefer concise updates.'
    });

    expect(response.audit).toHaveLength(1);
    expect(response.audit[0]).toEqual({
      memoryId: 'request:chat',
      tier: 'short',
      retrievalReason: 'recent contextual memory'
    });
  });
});
