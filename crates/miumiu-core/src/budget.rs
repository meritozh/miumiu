//! Remaining capacity, never measured usage. None means no ceiling on this
//! dimension. An absent usage measurement cannot replenish a hard budget.
use serde::{Deserialize, Serialize};

/// Conservative payload for one message, after window and message framing.
/// This is a byte ceiling, not a tokenizer or a usage measurement.
pub const fn message_bytes(tokens: usize) -> usize {
    tokens.saturating_sub(128 + 32).saturating_mul(2)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    pub calls: Option<u64>,
    pub tokens: Option<u64>,
    pub deadline_ms: Option<u64>,
}

pub fn attenuate(parent: &Budget, ask: &Budget) -> Budget {
    fn lesser(a: Option<u64>, b: Option<u64>) -> Option<u64> {
        a.into_iter().chain(b).min()
    }
    Budget {
        calls: lesser(parent.calls, ask.calls),
        tokens: lesser(parent.tokens, ask.tokens),
        deadline_ms: lesser(parent.deadline_ms, ask.deadline_ms),
    }
}

impl Budget {
    /// Reserve a call before dispatch. Unmetered experts cannot promise a
    /// hard token bound. A deadline is exclusive.
    pub fn reserve(&self, now_ms: u64, metered: bool) -> Option<Self> {
        if self.deadline_ms.is_some_and(|end| now_ms >= end)
            || self.calls == Some(0)
            || self.tokens == Some(0)
            || (!metered && self.tokens.is_some())
        {
            return None;
        }
        Some(Self {
            calls: self.calls.map(|n| n - 1),
            ..*self
        })
    }

    /// Record the original (possibly unknown) Usage on the entry. If the
    /// provider stopped metering, no more hard-bounded calls can be issued.
    pub fn charge(&mut self, tokens: Option<u64>) {
        self.tokens = self
            .tokens
            .map(|left| tokens.map_or(0, |n| left.saturating_sub(n)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn children_cannot_extend_any_dimension_or_refill_spent_calls() {
        let parent = Budget {
            calls: Some(3),
            tokens: Some(500),
            deadline_ms: Some(50),
        };
        let left = parent.reserve(49, true).unwrap();
        let ask = Budget {
            calls: Some(10),
            tokens: Some(40),
            deadline_ms: None,
        };
        assert_eq!(
            attenuate(&left, &ask),
            Budget {
                calls: Some(2),
                tokens: Some(40),
                deadline_ms: Some(50)
            }
        );
        assert_eq!(attenuate(&left, &Budget::default()), left);
        assert_eq!(attenuate(&Budget::default(), &ask), ask);
        assert_eq!(attenuate(&parent, &left), left);
        assert_eq!(attenuate(&left, &left), left);
        assert_eq!(left.reserve(50, true), None);
        assert_eq!(left.reserve(49, false), None);
    }

    #[test]
    fn unknown_or_excessive_usage_stops_a_hard_budget() {
        for used in [Some(u64::MAX), Some(10), None] {
            let mut budget = Budget {
                tokens: Some(10),
                ..Budget::default()
            };
            budget.charge(used);
            assert_eq!(budget.reserve(0, true), None);
        }
        let mut unlimited = Budget::default();
        unlimited.charge(None);
        assert_eq!(unlimited.reserve(0, false), Some(unlimited));
    }
}
