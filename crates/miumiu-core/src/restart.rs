//! Classification only. Even Rerun requires an explicit Owner continuation.
pub use crate::entry::{Execution, ToolPolicy};
use crate::{entry::Intent, EffectClass};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    Rerun,
    Interrupted,
    Uncertain,
}

pub fn on_restart(intent: &Intent, policy_now: &ToolPolicy) -> RestartDecision {
    use RestartDecision::*;
    let pinned = &intent.policy;
    match pinned.execution {
        Execution::Shell | Execution::Mcp | Execution::AcpWritable => return Uncertain,
        Execution::AcpReadOnly => return Interrupted,
        Execution::Builtin | Execution::Memory => {}
    }
    let current = pinned.permitted
        && pinned == policy_now
        && !pinned.revision.trim().is_empty()
        && !pinned.tool.trim().is_empty();
    match intent.effect {
        EffectClass::Pure | EffectClass::ReadOnly if current => Rerun,
        EffectClass::Pure | EffectClass::ReadOnly => Interrupted,
        EffectClass::IdempotentWrite
            if current
                && intent.key.is_some()
                && !pinned.target.trim().is_empty()
                && pinned
                    .receiver_guarantee
                    .as_ref()
                    .is_some_and(|g| !g.trim().is_empty()) =>
        {
            Rerun
        }
        EffectClass::IdempotentWrite | EffectClass::NonIdempotentWrite => Uncertain,
    }
}

#[cfg(test)]
mod tests {
    use super::{RestartDecision::*, *};
    use crate::session::{CallId, EffectKey};
    use uuid::Uuid;

    fn write() -> Intent {
        Intent {
            call: CallId(Uuid::from_u128(1)),
            attempt: 1,
            effect: EffectClass::IdempotentWrite,
            key: Some(EffectKey(Uuid::from_u128(2))),
            claim: None,
            policy: ToolPolicy {
                execution: Execution::Builtin,
                tool: "put".into(),
                args_digest: [1; 32],
                target: "a".into(),
                revision: "1".into(),
                boundary: [2; 32],
                permitted: true,
                receiver_guarantee: Some("lease".into()),
            },
        }
    }

    #[test]
    fn idempotency_needs_the_same_request_authority_and_active_receiver() {
        let mut intent = write();
        assert_eq!(on_restart(&intent, &intent.policy), Rerun);
        for change in [
            (|p: &mut ToolPolicy| p.args_digest[0] += 1) as fn(&mut ToolPolicy),
            |p| p.tool.push('x'),
            |p| p.target.push('x'),
            |p| p.revision.push('x'),
            |p| p.boundary[0] += 1,
            |p| p.permitted = false,
            |p| p.receiver_guarantee = None,
            |p| p.receiver_guarantee = Some("other".into()),
        ] {
            let mut changed = intent.policy.clone();
            change(&mut changed);
            assert_eq!(on_restart(&intent, &changed), Uncertain);
            assert_eq!(
                on_restart(
                    &Intent {
                        policy: changed,
                        ..intent.clone()
                    },
                    &intent.policy
                ),
                Uncertain
            );
        }
        intent.key = None;
        assert_eq!(on_restart(&intent, &intent.policy), Uncertain);
        intent = write();
        intent.policy.receiver_guarantee = None;
        assert_eq!(on_restart(&intent, &intent.policy), Uncertain);
        intent = write();
        intent.effect = EffectClass::NonIdempotentWrite;
        assert_eq!(on_restart(&intent, &intent.policy), Uncertain);
    }

    #[test]
    fn only_current_builtin_reads_can_be_repeated() {
        let mut intent = write();
        intent.key = None;
        for effect in [EffectClass::ReadOnly, EffectClass::Pure] {
            intent.effect = effect;
            assert_eq!(on_restart(&intent, &intent.policy), Rerun);
            let mut revoked = intent.policy.clone();
            revoked.permitted = false;
            assert_eq!(on_restart(&intent, &revoked), Interrupted);
            assert_eq!(
                on_restart(
                    &Intent {
                        policy: revoked.clone(),
                        ..intent.clone()
                    },
                    &revoked
                ),
                Interrupted
            );
        }
        for execution in [Execution::Shell, Execution::Mcp, Execution::AcpWritable] {
            intent.policy.execution = execution;
            assert_eq!(on_restart(&intent, &intent.policy), Uncertain);
        }
        intent.policy.execution = Execution::AcpReadOnly;
        assert_eq!(on_restart(&intent, &intent.policy), Interrupted);
    }
}
