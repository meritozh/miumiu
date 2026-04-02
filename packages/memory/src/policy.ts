export interface PolicyInput {
  mentionCount: number;
  reuseCount: number;
  importanceScore: number;
  coreIdentityScore: number;
  contradictionRisk: number;
}

export type PolicyAction =
  | { type: 'promote_to_long'; reason: 'high importance and reinforced identity memory' }
  | { type: 'promote_to_middle'; reason: 'memory met retention threshold for middle-term storage' }
  | { type: 'keep_short'; reason: 'memory should remain in short-term storage for now' }
  | { type: 'mark_conflicted'; reason: 'contradiction risk exceeds overwrite threshold' };

export function decideMemoryAction(input: PolicyInput): PolicyAction {
  if (input.contradictionRisk >= 0.8) {
    return {
      type: 'mark_conflicted',
      reason: 'contradiction risk exceeds overwrite threshold'
    };
  }

  if (input.importanceScore >= 0.9 && input.coreIdentityScore >= 0.9 && input.mentionCount >= 3) {
    return {
      type: 'promote_to_long',
      reason: 'high importance and reinforced identity memory'
    };
  }

  if (input.importanceScore >= 0.6 || input.mentionCount >= 2 || input.reuseCount >= 2) {
    return {
      type: 'promote_to_middle',
      reason: 'memory met retention threshold for middle-term storage'
    };
  }

  return {
    type: 'keep_short',
    reason: 'memory should remain in short-term storage for now'
  };
}
