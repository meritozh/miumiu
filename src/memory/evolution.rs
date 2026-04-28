use crate::memory::types::{EvolutionActionType, EvolutionSignals};

#[derive(Debug, Clone)]
pub struct EvolutionSignalInput {
    pub mention_count: f64,
    pub reuse_count: f64,
    pub corrected_count: f64,
    pub contradiction_count: f64,
    pub last_used_at_ts: Option<i64>,
    pub now_ts: i64,
}

pub fn compute_evolution_signals(input: &EvolutionSignalInput) -> EvolutionSignals {
    EvolutionSignals {
        mention_strength: input.mention_count,
        reuse_strength: input.reuse_count,
        correction_pressure: input.corrected_count,
        contradiction_pressure: input.contradiction_count,
        staleness: match input.last_used_at_ts {
            None => input.now_ts as f64,
            Some(ts) => 0f64.max(input.now_ts as f64 - ts as f64),
        },
        instability: input.corrected_count + input.contradiction_count,
    }
}

#[derive(Debug, Clone)]
pub struct ForegroundInput {
    pub is_identity_critical: bool,
    pub mention_strength: f64,
    pub correction_pressure: f64,
    pub contradiction_pressure: f64,
}

#[derive(Debug, Clone)]
pub struct EvolutionDecision {
    pub action_type: EvolutionActionType,
    pub reason: String,
}

pub fn decide_foreground_action(input: &ForegroundInput) -> EvolutionDecision {
    if input.is_identity_critical
        || input.correction_pressure > 0.0
        || input.contradiction_pressure > 0.0
    {
        return EvolutionDecision {
            action_type: EvolutionActionType::CandidateCreated,
            reason: "defer risky evolution to dream".to_string(),
        };
    }

    if input.mention_strength >= 3.0 {
        return EvolutionDecision {
            action_type: EvolutionActionType::MemoryPromoted,
            reason: "foreground reinforcement threshold reached".to_string(),
        };
    }

    EvolutionDecision {
        action_type: EvolutionActionType::CandidateCreated,
        reason: "collect more evidence before mutation".to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct DreamInput {
    pub is_identity_critical: bool,
    pub mention_strength: f64,
    pub reuse_strength: f64,
    pub staleness: f64,
    pub contradiction_pressure: f64,
}

pub fn decide_dream_action(input: &DreamInput) -> EvolutionDecision {
    if input.is_identity_critical && input.contradiction_pressure > 0.0 {
        return EvolutionDecision {
            action_type: EvolutionActionType::MemoryConflicted,
            reason: "identity-critical memory requires review".to_string(),
        };
    }

    if input.staleness >= 10_000.0 && input.mention_strength == 0.0 && input.reuse_strength == 0.0
    {
        return EvolutionDecision {
            action_type: EvolutionActionType::MemoryPruned,
            reason: "stale low-signal memory".to_string(),
        };
    }

    if input.reuse_strength >= 3.0 {
        return EvolutionDecision {
            action_type: EvolutionActionType::MemoryPromoted,
            reason: "dream confirmed durable usefulness".to_string(),
        };
    }

    EvolutionDecision {
        action_type: EvolutionActionType::MemoryDowngraded,
        reason: "dream reduced retention priority".to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierAction {
    MarkConflicted,
    PromoteToLong,
    PromoteToMiddle,
    KeepShort,
}

#[derive(Debug, Clone)]
pub struct TierInput {
    pub importance_score: f64,
    pub core_identity_score: f64,
    pub mention_count: i64,
    pub reuse_count: i64,
    pub contradiction_risk: f64,
}

pub fn decide_tier_action(input: &TierInput) -> TierAction {
    if input.contradiction_risk >= 0.8 {
        return TierAction::MarkConflicted;
    }

    if input.importance_score >= 0.9
        && input.core_identity_score >= 0.9
        && input.mention_count >= 3
    {
        return TierAction::PromoteToLong;
    }

    if input.importance_score >= 0.6 || input.mention_count >= 2 || input.reuse_count >= 2 {
        return TierAction::PromoteToMiddle;
    }

    TierAction::KeepShort
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_evolution_signals_basic() {
        let input = EvolutionSignalInput {
            mention_count: 5.0,
            reuse_count: 3.0,
            corrected_count: 1.0,
            contradiction_count: 2.0,
            last_used_at_ts: Some(1000),
            now_ts: 5000,
        };
        let signals = compute_evolution_signals(&input);
        assert_eq!(signals.mention_strength, 5.0);
        assert_eq!(signals.reuse_strength, 3.0);
        assert_eq!(signals.correction_pressure, 1.0);
        assert_eq!(signals.contradiction_pressure, 2.0);
        assert_eq!(signals.staleness, 4000.0);
        assert_eq!(signals.instability, 3.0);
    }

    #[test]
    fn test_compute_evolution_signals_no_last_used() {
        let input = EvolutionSignalInput {
            mention_count: 0.0,
            reuse_count: 0.0,
            corrected_count: 0.0,
            contradiction_count: 0.0,
            last_used_at_ts: None,
            now_ts: 5000,
        };
        let signals = compute_evolution_signals(&input);
        assert_eq!(signals.staleness, 5000.0);
    }

    #[test]
    fn test_compute_evolution_signals_staleness_floor() {
        let input = EvolutionSignalInput {
            mention_count: 0.0,
            reuse_count: 0.0,
            corrected_count: 0.0,
            contradiction_count: 0.0,
            last_used_at_ts: Some(8000),
            now_ts: 5000,
        };
        let signals = compute_evolution_signals(&input);
        assert_eq!(signals.staleness, 0.0);
    }

    #[test]
    fn test_foreground_defers_on_correction() {
        let input = ForegroundInput {
            is_identity_critical: false,
            mention_strength: 10.0,
            correction_pressure: 1.0,
            contradiction_pressure: 0.0,
        };
        let result = decide_foreground_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::CandidateCreated);
        assert_eq!(result.reason, "defer risky evolution to dream");
    }

    #[test]
    fn test_foreground_defers_on_identity_critical() {
        let input = ForegroundInput {
            is_identity_critical: true,
            mention_strength: 10.0,
            correction_pressure: 0.0,
            contradiction_pressure: 0.0,
        };
        let result = decide_foreground_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::CandidateCreated);
    }

    #[test]
    fn test_foreground_promotes_on_mentions() {
        let input = ForegroundInput {
            is_identity_critical: false,
            mention_strength: 3.0,
            correction_pressure: 0.0,
            contradiction_pressure: 0.0,
        };
        let result = decide_foreground_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::MemoryPromoted);
    }

    #[test]
    fn test_foreground_collects_evidence() {
        let input = ForegroundInput {
            is_identity_critical: false,
            mention_strength: 2.0,
            correction_pressure: 0.0,
            contradiction_pressure: 0.0,
        };
        let result = decide_foreground_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::CandidateCreated);
        assert_eq!(result.reason, "collect more evidence before mutation");
    }

    #[test]
    fn test_dream_conflicted_identity() {
        let input = DreamInput {
            is_identity_critical: true,
            mention_strength: 5.0,
            reuse_strength: 5.0,
            staleness: 0.0,
            contradiction_pressure: 1.0,
        };
        let result = decide_dream_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::MemoryConflicted);
    }

    #[test]
    fn test_dream_prune_stale() {
        let input = DreamInput {
            is_identity_critical: false,
            mention_strength: 0.0,
            reuse_strength: 0.0,
            staleness: 15000.0,
            contradiction_pressure: 0.0,
        };
        let result = decide_dream_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::MemoryPruned);
    }

    #[test]
    fn test_dream_promote_on_reuse() {
        let input = DreamInput {
            is_identity_critical: false,
            mention_strength: 1.0,
            reuse_strength: 3.0,
            staleness: 0.0,
            contradiction_pressure: 0.0,
        };
        let result = decide_dream_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::MemoryPromoted);
    }

    #[test]
    fn test_dream_downgrade_default() {
        let input = DreamInput {
            is_identity_critical: false,
            mention_strength: 1.0,
            reuse_strength: 1.0,
            staleness: 5000.0,
            contradiction_pressure: 0.0,
        };
        let result = decide_dream_action(&input);
        assert_eq!(result.action_type, EvolutionActionType::MemoryDowngraded);
    }

    #[test]
    fn test_tier_mark_conflicted() {
        let input = TierInput {
            importance_score: 0.5,
            core_identity_score: 0.5,
            mention_count: 0,
            reuse_count: 0,
            contradiction_risk: 0.8,
        };
        assert_eq!(decide_tier_action(&input), TierAction::MarkConflicted);
    }

    #[test]
    fn test_tier_promote_to_long() {
        let input = TierInput {
            importance_score: 0.9,
            core_identity_score: 0.9,
            mention_count: 3,
            reuse_count: 0,
            contradiction_risk: 0.0,
        };
        assert_eq!(decide_tier_action(&input), TierAction::PromoteToLong);
    }

    #[test]
    fn test_tier_promote_to_middle_on_importance() {
        let input = TierInput {
            importance_score: 0.6,
            core_identity_score: 0.1,
            mention_count: 0,
            reuse_count: 0,
            contradiction_risk: 0.0,
        };
        assert_eq!(decide_tier_action(&input), TierAction::PromoteToMiddle);
    }

    #[test]
    fn test_tier_promote_to_middle_on_mentions() {
        let input = TierInput {
            importance_score: 0.3,
            core_identity_score: 0.1,
            mention_count: 2,
            reuse_count: 0,
            contradiction_risk: 0.0,
        };
        assert_eq!(decide_tier_action(&input), TierAction::PromoteToMiddle);
    }

    #[test]
    fn test_tier_keep_short() {
        let input = TierInput {
            importance_score: 0.1,
            core_identity_score: 0.1,
            mention_count: 0,
            reuse_count: 0,
            contradiction_risk: 0.0,
        };
        assert_eq!(decide_tier_action(&input), TierAction::KeepShort);
    }
}
