export interface MemoryVectorRecord {
  memoryId: string;
  embeddingModel: string;
  vector: number[];
  createdAtTs: number;
}

export function normalizeVectorRecord(
  memoryId: string,
  embeddingModel: string,
  vector: number[],
  createdAtTs: number
): MemoryVectorRecord {
  return {
    memoryId,
    embeddingModel,
    vector: [...vector],
    createdAtTs
  };
}

export function cosineSimilarity(left: number[], right: number[]): number {
  if (left.length === 0 || left.length !== right.length) {
    return 0;
  }

  let dotProduct = 0;
  let leftMagnitudeSquared = 0;
  let rightMagnitudeSquared = 0;

  for (let index = 0; index < left.length; index += 1) {
    const leftValue = left[index]!;
    const rightValue = right[index]!;

    dotProduct += leftValue * rightValue;
    leftMagnitudeSquared += leftValue * leftValue;
    rightMagnitudeSquared += rightValue * rightValue;
  }

  if (leftMagnitudeSquared === 0 || rightMagnitudeSquared === 0) {
    return 0;
  }

  return dotProduct / Math.sqrt(leftMagnitudeSquared * rightMagnitudeSquared);
}
