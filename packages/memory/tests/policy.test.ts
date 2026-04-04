import { describe, expect, it } from 'vitest';
import type {
  MemoryAuditDetail,
  MemoryAuditEntry,
  MemoryAuditEvent,
  MemoryAuditType,
  MemoryTier
} from '../src/audit.js';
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

  it('promotes memory to middle-term storage when it meets the retention threshold', () => {
    const action = decideMemoryAction({
      mentionCount: 2,
      reuseCount: 0,
      importanceScore: 0.45,
      coreIdentityScore: 0.2,
      contradictionRisk: 0.1
    });

    expect(action).toEqual({
      type: 'promote_to_middle',
      reason: 'memory met retention threshold for middle-term storage'
    });
  });

  it('keeps weak low-risk memory in short-term storage', () => {
    const action = decideMemoryAction({
      mentionCount: 1,
      reuseCount: 0,
      importanceScore: 0.2,
      coreIdentityScore: 0.1,
      contradictionRisk: 0.1
    });

    expect(action).toEqual({
      type: 'keep_short',
      reason: 'memory should remain in short-term storage for now'
    });
  });

  it('keeps audit model examples aligned with the exported memory types', () => {
    const tier: MemoryTier = 'middle';
    const auditType: MemoryAuditType = 'memory_read';
    const auditEntry: MemoryAuditEntry = {
      memoryId: 'mem_123',
      tier,
      retrievalReason: 'semantic retrieval for active turn context'
    };
    const auditEvent: MemoryAuditEvent = {
      auditType,
      sessionId: 'session_123',
      turnId: 'turn_123',
      memoryId: auditEntry.memoryId,
      detailJson: JSON.stringify(auditEntry),
      createdAtTs: 1_712_345_678_000
    };

    expect(auditEntry).toEqual({
      memoryId: 'mem_123',
      tier: 'middle',
      retrievalReason: 'semantic retrieval for active turn context'
    });
    expect(auditEvent.auditType).toBe('memory_read');
    expect(auditEvent.memoryId).toBe('mem_123');
  });

  it('supports non-read audit detail shapes without stretching the read-specific entry model', () => {
    const auditDetail: MemoryAuditDetail = {
      auditType: 'memory_promoted',
      memoryId: 'mem_456',
      fromTier: 'short',
      toTier: 'middle',
      reason: 'retention threshold reached after repeated mentions'
    };

    const auditEvent: MemoryAuditEvent = {
      auditType: auditDetail.auditType,
      sessionId: 'session_456',
      turnId: 'turn_456',
      memoryId: auditDetail.memoryId,
      detailJson: JSON.stringify(auditDetail),
      createdAtTs: 1_712_345_679_000
    };

    expect(auditDetail).toEqual({
      auditType: 'memory_promoted',
      memoryId: 'mem_456',
      fromTier: 'short',
      toTier: 'middle',
      reason: 'retention threshold reached after repeated mentions'
    });
    expect(auditEvent.auditType).toBe('memory_promoted');
    expect(auditEvent.memoryId).toBe('mem_456');
  });
});
