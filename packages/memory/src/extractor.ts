export interface MemoryCandidate {
  content: string;
  kind: 'user';
  mentionCount: number;
  reuseCount: number;
}

export function extractMemoryCandidate(content: string): MemoryCandidate {
  return {
    content,
    kind: 'user',
    mentionCount: 1,
    reuseCount: 0
  };
}
