import { describe, expect, it } from 'vitest';

import { runPiTurn } from '../src/piSessionHost.js';

describe('runPiTurn', () => {
  it('generates a fallback audit for skill requests through the retriever query object API', () => {
    const response = runPiTurn({
      kind: 'skill',
      name: 'remember',
      args: ['Please', 'call', 'the', 'user', 'Mina']
    });

    expect(response.text).toBe('skill:remember Please call the user Mina');
    expect(response.audit).toHaveLength(1);
    expect(response.audit[0]).toEqual({
      memoryId: 'request:skill',
      tier: 'short',
      retrievalReason: 'high-importance identity memory'
    });
  });
});
