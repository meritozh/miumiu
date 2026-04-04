export type MemoryTier = 'short' | 'middle' | 'long';

export type MemoryAuditType =
  | 'memory_read'
  | 'memory_written'
  | 'memory_promoted'
  | 'memory_downgraded'
  | 'memory_conflicted'
  | 'memory_pruned';

export interface MemoryAuditEntry {
  memoryId: string;
  tier: MemoryTier;
  retrievalReason: string;
}

export type MemoryReadAuditDetail = { auditType: 'memory_read' } & MemoryAuditEntry;

export type MemoryNonReadAuditDetail =
  | {
      auditType: 'memory_written';
      memoryId: string;
      tier: MemoryTier;
      reason: string;
    }
  | {
      auditType: 'memory_promoted' | 'memory_downgraded';
      memoryId: string;
      fromTier: MemoryTier;
      toTier: MemoryTier;
      reason: string;
    }
  | {
      auditType: 'memory_conflicted' | 'memory_pruned';
      memoryId: string;
      tier: MemoryTier;
      reason: string;
    };

export type MemoryAuditDetail = MemoryReadAuditDetail | MemoryNonReadAuditDetail;

export interface MemoryAuditEvent {
  auditType: MemoryAuditType;
  sessionId: string;
  turnId: string;
  memoryId: string;
  detailJson: string;
  createdAtTs: number;
}
