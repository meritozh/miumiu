//! Adapt legacy profiles and driver traits to the shared permission rules.
use miumiu_contracts::harness::{DriverTraits, HarnessProfile};
use miumiu_core::permission::{self, EffectiveMode, Runner, RuntimeMode};

pub(crate) use miumiu_core::permission::{
    approval_expiry, builtin_gate, exposes, Asked, Bound, Gate, Jail, ModeRow, Reach, Refused,
};

pub(crate) fn resolve(
    asked: Asked,
    bound: Bound,
    profile: Option<&HarnessProfile>,
    traits: &DriverTraits,
    outside: Reach,
) -> Result<EffectiveMode, Refused> {
    let runner = Runner {
        in_process: traits.in_process,
        modes: traits.modes,
        profile_ceiling: profile.map(|p| (p.runtime_mode.unwrap_or(RuntimeMode::FullAccess), p.interaction_mode)),
    };
    permission::resolve(asked, bound, runner, outside)
}

pub(crate) fn acts_unasked(traits: &DriverTraits, mode: &EffectiveMode) -> bool {
    permission::acts_unasked(traits.in_process, mode)
}
