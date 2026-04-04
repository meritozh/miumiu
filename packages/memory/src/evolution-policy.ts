export interface ForegroundEvolutionInput {
  isIdentityCritical: boolean;
  correctionPressure: number;
  contradictionPressure: number;
  mentionStrength: number;
}

export interface DreamEvolutionInput {
  isIdentityCritical: boolean;
  staleness: number;
  mentionStrength: number;
  reuseStrength: number;
  contradictionPressure: number;
}

export type EvolutionDecisionType =
  | 'candidate_created'
  | 'memory_promoted'
  | 'memory_downgraded'
  | 'memory_pruned'
  | 'memory_conflicted';

export interface EvolutionDecision {
  type: EvolutionDecisionType;
  reason: string;
}

export function decideForegroundEvolutionAction(input: ForegroundEvolutionInput): EvolutionDecision {
  if (input.isIdentityCritical || input.correctionPressure > 0 || input.contradictionPressure > 0) {
    return {
      type: 'candidate_created',
      reason: 'defer risky evolution to dream'
    };
  }

  if (input.mentionStrength >= 3) {
    return {
      type: 'memory_promoted',
      reason: 'foreground reinforcement threshold reached'
    };
  }

  return {
    type: 'candidate_created',
    reason: 'collect more evidence before mutation'
  };
}

export function decideDreamEvolutionAction(input: DreamEvolutionInput): EvolutionDecision {
  if (input.isIdentityCritical && input.contradictionPressure > 0) {
    return {
      type: 'memory_conflicted',
      reason: 'identity-critical memory requires review'
    };
  }

  if (input.staleness >= 10_000 && input.mentionStrength === 0 && input.reuseStrength === 0) {
    return {
      type: 'memory_pruned',
      reason: 'stale low-signal memory'
    };
  }

  if (input.reuseStrength >= 3) {
    return {
      type: 'memory_promoted',
      reason: 'dream confirmed durable usefulness'
    };
  }

  return {
    type: 'memory_downgraded',
    reason: 'dream reduced retention priority'
  };
}
