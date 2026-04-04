import { describe, expect, it } from 'vitest';

import { cosineSimilarity, normalizeVectorRecord } from '../src/vector.js';

describe('vector helpers', () => {
  it('normalizes vector records and computes cosine similarity', () => {
    const record = normalizeVectorRecord('mem-1', 'test-embedding', [1, 0, 0], 10);

    expect(record).toEqual({
      memoryId: 'mem-1',
      embeddingModel: 'test-embedding',
      vector: [1, 0, 0],
      createdAtTs: 10
    });
    expect(cosineSimilarity([1, 0], [1, 0])).toBe(1);
    expect(cosineSimilarity([1, 0], [0, 1])).toBe(0);
  });

  it('copies the input vector during normalization', () => {
    const inputVector = [1, 0, 0];
    const record = normalizeVectorRecord('mem-1', 'test-embedding', inputVector, 10);

    inputVector[0] = 99;

    expect(record.vector).toEqual([1, 0, 0]);
    expect(record.vector).not.toBe(inputVector);
  });

  it('returns zero cosine similarity for mismatched, empty, or zero-magnitude vectors', () => {
    expect(cosineSimilarity([1, 0], [1, 0, 0])).toBe(0);
    expect(cosineSimilarity([], [])).toBe(0);
    expect(cosineSimilarity([0, 0], [1, 0])).toBe(0);
    expect(cosineSimilarity([1, 0], [0, 0])).toBe(0);
  });
});
