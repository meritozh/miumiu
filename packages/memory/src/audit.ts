export type MemoryTier = 'short' | 'middle' | 'long';

export interface MemoryAuditEntry {
  memoryId: string;
  tier: MemoryTier;
  retrievalReason: 'high-importance identity memory' | 'recent contextual memory';
}
