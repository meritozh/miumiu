//! What an attempt may do without asking the owner. `resolve` decides the
//! mode a call runs at; the builtin driver then puts `builtin_gate` before
//! every effect of its tools, and a plan attempt does not even see a tool it
//! may not run (`exposes`).
use crate::{
    runtime::execution::is_project_shell,
    tools::types::{ApprovalClass, ToolEffectContract},
};
use miumiu_contracts::{
    harness::{DriverModes, DriverTraits, HarnessProfile},
    permission::{EffectiveMode, InteractionMode, RuntimeMode},
};
use miumiu_core::EffectClass;

/// Who a call runs for, which decides the mode it runs at when it asks for
/// none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Caller {
    /// A chat turn: the owner is there. The builtin runs at full access, a
    /// driver outside the daemon at auto-accept-edits. A child call, of a
    /// chat turn or of a Work round alike, takes these defaults under its
    /// parent's mode as its bound: the builtin then runs at its parent's
    /// mode, any other driver at no more than auto-accept-edits.
    Chat,
    /// A Work round: nobody is there, so every driver runs at
    /// auto-accept-edits. (An agent node of a graph no Work owns is a child
    /// call bounded by auto-accept-edits, which comes to the same.)
    Unattended,
}

/// The widest mode a call may run at: the daemon's `maxRuntimeMode`, and
/// for a child call its parent's mode too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bound {
    pub runtime: RuntimeMode,
    pub interaction: InteractionMode,
}

impl Bound {
    /// The daemon's own bound: at most `runtime`, in either interaction mode.
    pub(crate) fn ceiling(runtime: RuntimeMode) -> Self {
        Self { runtime, interaction: InteractionMode::Default }
    }

    /// This bound for a child call of an attempt at `parent`: no wider than
    /// the parent's mode in either.
    pub(crate) fn under(self, parent: &EffectiveMode) -> Self {
        Self { runtime: self.runtime.min(parent.runtime), interaction: self.interaction.min(parent.interaction) }
    }
}

/// What a call asked for, from the first source that names each mode: the
/// call's own selection, then its session's settings (chat) or its Work's
/// spec.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Asked {
    pub runtime: Option<RuntimeMode>,
    pub interaction: Option<InteractionMode>,
}

/// What every driver runs an unattended call at when it asks for nothing.
pub(crate) const UNATTENDED: RuntimeMode = RuntimeMode::AutoAcceptEdits;

/// A call that asked for more than its bound allows does not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    /// The mode the call asked for.
    pub asked: EffectiveMode,
    pub reason: String,
}

fn name(value: impl serde::Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// The mode a call of `caller` that `asked` runs at on a driver of `traits`,
/// configured by `profile`, within `bound`. A mode the call asked for above
/// its bound refuses the call; a default above it is lowered to it, since a
/// default is no request. The profile's ceilings then lower the mode. A
/// driver that only plans runs it in plan; one that does not run the
/// runtime mode runs approval-required instead. Either records `fallback`.
pub(crate) fn resolve(
    caller: Caller,
    asked: Asked,
    bound: Bound,
    profile: Option<&HarnessProfile>,
    traits: &DriverTraits,
) -> Result<EffectiveMode, Refused> {
    let default_runtime = match caller {
        Caller::Chat if traits.in_process => RuntimeMode::FullAccess,
        Caller::Chat | Caller::Unattended => UNATTENDED,
    };
    let mut mode = EffectiveMode {
        runtime: asked.runtime.unwrap_or(default_runtime),
        interaction: asked.interaction.unwrap_or_default(),
        requested: asked.runtime,
        fallback: false,
    };
    if asked.runtime.is_some_and(|runtime| runtime > bound.runtime) {
        let reason = format!("runtime mode {} is above the bound {}", name(mode.runtime), name(bound.runtime));
        return Err(Refused { asked: mode, reason });
    }
    if asked.interaction.is_some_and(|interaction| interaction > bound.interaction) {
        let reason = format!("interaction mode {} is above the bound {}", name(mode.interaction), name(bound.interaction));
        return Err(Refused { asked: mode, reason });
    }
    mode.runtime = mode.runtime.min(bound.runtime);
    mode.interaction = mode.interaction.min(bound.interaction);
    if let Some(profile) = profile {
        mode.runtime = mode.runtime.min(profile.runtime_mode.unwrap_or(RuntimeMode::FullAccess));
        mode.interaction = mode.interaction.min(profile.interaction_mode);
    }
    match traits.modes {
        DriverModes::PlanOnly if mode.interaction != InteractionMode::Plan => {
            mode.interaction = InteractionMode::Plan;
            mode.fallback = true;
        }
        DriverModes::PlanOnly => {}
        DriverModes::Runtime(modes) if modes.contains(mode.runtime) => {}
        DriverModes::Runtime(modes) if modes.contains(RuntimeMode::ApprovalRequired) => {
            mode.runtime = RuntimeMode::ApprovalRequired;
            mode.fallback = true;
        }
        DriverModes::Runtime(_) => {
            let reason = match mode.runtime {
                RuntimeMode::ApprovalRequired => "this driver does not run approval-required".to_owned(),
                runtime => format!("this driver runs neither {} nor approval-required", name(runtime)),
            };
            return Err(Refused { asked: mode, reason });
        }
    }
    Ok(mode)
}

/// What the gate says about one effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Runs without asking.
    Allow,
    /// Runs once the owner accepts.
    Ask,
    /// Never runs at this mode: a plan attempt changes nothing of its own.
    Refuse,
}

/// How long a chat attempt's approval waits: the owner is there, and the
/// attempt holds its workspace lease while it waits.
const CHAT_APPROVAL_MS: i64 = 15 * 60 * 1000;
/// The longest a round's approval waits.
const ROUND_APPROVAL_MS: i64 = 24 * 60 * 60 * 1000;

/// Who answers an attempt's approvals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Asker {
    /// The owner, in the chat the attempt runs for.
    Chat,
    /// The owner of an unattended round, which may stay active only
    /// `active_left_ms` more, waiting included.
    Round { active_left_ms: Option<i64> },
}

/// When an approval asked at `now_ms` expires, and is taken as declined:
/// for a chat, 15 minutes on; for a round, when its active time runs out or
/// 24 hours on, whichever is first; never after the attempt's deadline.
pub(crate) fn approval_expiry(now_ms: i64, deadline_ms: Option<i64>, asker: Asker) -> i64 {
    let waited = match asker {
        Asker::Chat => CHAT_APPROVAL_MS,
        Asker::Round { active_left_ms } => active_left_ms.map_or(ROUND_APPROVAL_MS, |left| left.min(ROUND_APPROVAL_MS)),
    };
    let expiry = now_ms.saturating_add(waited);
    deadline_ms.map_or(expiry, |deadline| expiry.min(deadline))
}

/// What the owner consented to beyond what the attempt's mode allows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Consent {
    /// The attempt's round grants its own project shell, which then runs
    /// without asking.
    pub round_shell: bool,
    /// The owner accepted this very request for the rest of the session.
    pub session: bool,
}

/// Whether a tool of `effect` runs at any mode without asking: it only
/// reads, starts a child call or graph that gates its own effects, or writes
/// only what MiuMiu itself records.
fn never_asks(effect: &ToolEffectContract) -> bool {
    matches!(effect.effect_class, EffectClass::Pure | EffectClass::ReadOnly)
        || matches!(effect.approval, ApprovalClass::Child | ApprovalClass::Internal)
}

/// Whether an attempt at `mode` sees a tool of `effect` at all. A plan
/// attempt sees only the tools that never ask: a child it starts runs in
/// plan too, and a read-only Work round still reports.
pub(crate) fn exposes(effect: &ToolEffectContract, mode: &EffectiveMode) -> bool {
    mode.interaction != InteractionMode::Plan || never_asks(effect)
}

/// Whether the builtin runs an effect of `effect` at `mode`, asks first, or
/// refuses it, given what the owner already consented to; the first rule
/// that holds decides.
pub(crate) fn builtin_gate(effect: &ToolEffectContract, mode: &EffectiveMode, consent: Consent) -> Gate {
    if !exposes(effect, mode) {
        return Gate::Refuse;
    }
    if never_asks(effect) || mode.runtime == RuntimeMode::FullAccess {
        return Gate::Allow;
    }
    if consent.round_shell && is_project_shell(effect) || consent.session {
        return Gate::Allow;
    }
    // The jail already keeps an edit's canonical path inside the workspace.
    if mode.runtime >= RuntimeMode::AutoAcceptEdits && effect.approval == ApprovalClass::WorkspaceEdit {
        return Gate::Allow;
    }
    Gate::Ask
}

/// Whether an attempt at `mode` runs a command without asking. Only such an
/// attempt may create a Work that holds its own shell: the grant is standing
/// consent for that shell (O1), wider than an attempt that asks.
pub(crate) fn runs_commands_unasked(mode: &EffectiveMode) -> bool {
    builtin_gate(&ToolEffectContract::non_idempotent_write(), mode, Consent::default()) == Gate::Allow
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(runtime: RuntimeMode, interaction: InteractionMode) -> EffectiveMode {
        EffectiveMode { runtime, interaction, requested: Some(runtime), fallback: false }
    }

    fn effect(class: EffectClass, approval: ApprovalClass) -> ToolEffectContract {
        ToolEffectContract::new(class).with_approval(approval)
    }

    /// Each rule of the gate, in order: a plan attempt refuses whatever may
    /// ask; reads, children and MiuMiu's own records never ask; full access
    /// asks nothing; auto-accept-edits (and above) runs workspace edits; the
    /// rest asks.
    #[test]
    fn the_builtin_gate_decides_by_effect_class_and_mode() {
        use ApprovalClass::*;
        use EffectClass::{IdempotentWrite, NonIdempotentWrite, Pure, ReadOnly};
        use Gate::{Allow, Ask, Refuse};
        use RuntimeMode::{ApprovalRequired as Required, Auto, AutoAcceptEdits as Edits, FullAccess as Full};
        let read = effect(ReadOnly, Command);
        let pure = effect(Pure, Command);
        let edit = effect(NonIdempotentWrite, WorkspaceEdit);
        let child = effect(NonIdempotentWrite, Child);
        let record = effect(IdempotentWrite, Internal);
        let command = effect(NonIdempotentWrite, Command);
        let rows: [(&str, ToolEffectContract, [Gate; 4]); 6] = [
            ("read", read, [Allow, Allow, Allow, Allow]),
            ("pure", pure, [Allow, Allow, Allow, Allow]),
            ("child", child, [Allow, Allow, Allow, Allow]),
            ("record", record, [Allow, Allow, Allow, Allow]),
            ("edit", edit, [Ask, Allow, Allow, Allow]),
            ("command", command, [Ask, Ask, Ask, Allow]),
        ];
        for (name, effect, expected) in rows {
            let decided = [Required, Edits, Auto, Full].map(|runtime| builtin_gate(&effect, &mode(runtime, InteractionMode::Default), Consent::default()));
            assert_eq!(decided, expected, "{name}");
            let planned = [Required, Edits, Auto, Full].map(|runtime| builtin_gate(&effect, &mode(runtime, InteractionMode::Plan), Consent::default()));
            let in_plan = if matches!(name, "edit" | "command") { Refuse } else { Allow };
            assert_eq!(planned, [in_plan; 4], "{name} in plan");
            assert_eq!(exposes(&effect, &mode(Full, InteractionMode::Plan)), in_plan == Allow, "{name} exposed in plan");
            assert!(exposes(&effect, &mode(Required, InteractionMode::Default)), "{name} exposed outside plan");
        }
    }

    /// A Work round whose grant includes its shell runs that shell without
    /// asking in any mode but plan (O1); without the grant it asks, and the
    /// consent covers no other command.
    #[test]
    fn a_rounds_own_shell_runs_on_its_standing_consent() {
        use crate::tools::types::WorkToolRole;
        use RuntimeMode::{ApprovalRequired as Required, Auto, AutoAcceptEdits as Edits};
        let shell = ToolEffectContract { work_role: Some(WorkToolRole::ExternalWrite), ..effect(EffectClass::NonIdempotentWrite, ApprovalClass::Command) };
        let command = effect(EffectClass::NonIdempotentWrite, ApprovalClass::Command);
        let edit = ToolEffectContract { work_role: Some(WorkToolRole::ExternalWrite), ..effect(EffectClass::IdempotentWrite, ApprovalClass::WorkspaceEdit) };
        let granted = Consent { round_shell: true, session: false };
        for runtime in [Required, Edits, Auto] {
            let at = mode(runtime, InteractionMode::Default);
            assert_eq!(builtin_gate(&shell, &at, granted), Gate::Allow, "{runtime:?}");
            assert_eq!(builtin_gate(&shell, &at, Consent::default()), Gate::Ask, "{runtime:?}");
            assert_eq!(builtin_gate(&command, &at, granted), Gate::Ask, "{runtime:?}");
        }
        assert_eq!(builtin_gate(&edit, &mode(Required, InteractionMode::Default), granted), Gate::Ask);
        assert_eq!(builtin_gate(&shell, &mode(Edits, InteractionMode::Plan), granted), Gate::Refuse);
    }

    /// Only a full-access attempt that may change things runs a command
    /// without asking, and so only it may create a Work holding its shell.
    #[test]
    fn only_a_full_access_attempt_runs_commands_unasked() {
        for runtime in RuntimeMode::ALL {
            let free = runtime == RuntimeMode::FullAccess;
            assert_eq!(runs_commands_unasked(&mode(runtime, InteractionMode::Default)), free, "{runtime:?}");
            assert!(!runs_commands_unasked(&mode(runtime, InteractionMode::Plan)), "{runtime:?} in plan");
        }
    }

    /// A request the owner accepted for the rest of the session runs without
    /// asking at any mode but plan, which still refuses it.
    #[test]
    fn a_request_accepted_for_the_session_no_longer_asks() {
        let accepted = Consent { session: true, ..Consent::default() };
        for approval in [ApprovalClass::Command, ApprovalClass::WorkspaceEdit] {
            let effect = effect(EffectClass::NonIdempotentWrite, approval);
            let asking = mode(RuntimeMode::ApprovalRequired, InteractionMode::Default);
            assert_eq!(builtin_gate(&effect, &asking, Consent::default()), Gate::Ask, "{approval:?}");
            assert_eq!(builtin_gate(&effect, &asking, accepted), Gate::Allow, "{approval:?}");
            assert_eq!(builtin_gate(&effect, &mode(RuntimeMode::FullAccess, InteractionMode::Plan), accepted), Gate::Refuse, "{approval:?}");
        }
    }

    /// A chat's approval waits 15 minutes; a round's until its active time
    /// runs out, at most 24 hours; neither outlives the attempt's deadline.
    #[test]
    fn an_approval_expires_by_who_answers_it() {
        let (now, minute, hour) = (1_000_000, 60_000, 3_600_000);
        assert_eq!(approval_expiry(now, None, Asker::Chat), now + 15 * minute);
        assert_eq!(approval_expiry(now, Some(now + minute), Asker::Chat), now + minute);
        assert_eq!(approval_expiry(now, None, Asker::Round { active_left_ms: None }), now + 24 * hour);
        assert_eq!(approval_expiry(now, None, Asker::Round { active_left_ms: Some(2 * hour) }), now + 2 * hour);
        assert_eq!(approval_expiry(now, None, Asker::Round { active_left_ms: Some(48 * hour) }), now + 24 * hour);
        assert_eq!(approval_expiry(now, Some(now + hour), Asker::Round { active_left_ms: Some(2 * hour) }), now + hour);
    }

    /// A driver of `modes` that runs in the daemon when `in_process`.
    fn driver(in_process: bool, modes: DriverModes) -> DriverTraits {
        DriverTraits { in_process, modes, ..crate::harness::builtin::TRAITS }
    }

    fn ran(runtime: RuntimeMode, interaction: InteractionMode, requested: Option<RuntimeMode>, fallback: bool) -> EffectiveMode {
        EffectiveMode { runtime, interaction, requested, fallback }
    }

    /// What a call that asks for nothing runs at: in a chat the builtin runs
    /// at full access and any other driver at auto-accept-edits; unattended,
    /// every driver at auto-accept-edits. A mode the call asks for wins.
    #[test]
    fn a_call_runs_its_request_or_its_callers_default() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let builtin = crate::harness::builtin::TRAITS;
        let outside = driver(false, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&RuntimeMode::ALL)));
        let open = Bound::ceiling(FullAccess);
        let none = Asked::default();
        let resolved = |caller, asked, traits: &DriverTraits| resolve(caller, asked, open, None, traits).unwrap();
        assert_eq!(resolved(Caller::Chat, none, &builtin), ran(FullAccess, Free, None, false));
        assert_eq!(resolved(Caller::Chat, none, &outside), ran(AutoAcceptEdits, Free, None, false));
        assert_eq!(resolved(Caller::Unattended, none, &builtin), ran(AutoAcceptEdits, Free, None, false));
        assert_eq!(resolved(Caller::Unattended, none, &outside), ran(AutoAcceptEdits, Free, None, false));
        let asked = Asked { runtime: Some(ApprovalRequired), interaction: Some(Plan) };
        assert_eq!(resolved(Caller::Chat, asked, &builtin), ran(ApprovalRequired, Plan, Some(ApprovalRequired), false));
        let wider = Asked { runtime: Some(FullAccess), interaction: None };
        assert_eq!(resolved(Caller::Unattended, wider, &builtin), ran(FullAccess, Free, Some(FullAccess), false));
    }

    /// A child call and the daemon's ceiling bound a call the same way: a
    /// mode asked above the bound refuses the call, with the reason; a
    /// default above it is lowered to it. A child of a plan parent plans.
    #[test]
    fn a_bound_refuses_a_request_above_it_and_lowers_a_default() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let builtin = crate::harness::builtin::TRAITS;
        let outside = driver(false, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&RuntimeMode::ALL)));
        let ceiling = Bound::ceiling(AutoAcceptEdits);
        assert_eq!(resolve(Caller::Chat, Asked::default(), ceiling, None, &builtin).unwrap(), ran(AutoAcceptEdits, Free, None, false));
        let asked = Asked { runtime: Some(FullAccess), interaction: None };
        let refused = resolve(Caller::Chat, asked, ceiling, None, &builtin).unwrap_err();
        assert_eq!(refused.reason, "runtime mode full-access is above the bound auto-accept-edits");
        assert_eq!(refused.asked, ran(FullAccess, Free, Some(FullAccess), false));
        let within = Asked { runtime: Some(ApprovalRequired), interaction: None };
        assert_eq!(resolve(Caller::Chat, within, ceiling, None, &builtin).unwrap().runtime, ApprovalRequired);

        // A child of a chat attempt at approval-required in plan.
        let parent = Bound { runtime: ApprovalRequired, interaction: Plan };
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &builtin).unwrap(), ran(ApprovalRequired, Plan, None, false));
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &outside).unwrap(), ran(ApprovalRequired, Plan, None, false));
        let free = Asked { runtime: None, interaction: Some(Free) };
        let refused = resolve(Caller::Chat, free, parent, None, &builtin).unwrap_err();
        assert_eq!(refused.reason, "interaction mode default is above the bound plan");
        // A child of a full-access attempt, a chat turn or a Work round that
        // asked for full access: the builtin takes its parent's mode, any
        // other driver no more than auto-accept-edits.
        let parent = Bound { runtime: FullAccess, interaction: Free };
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &builtin).unwrap().runtime, FullAccess);
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &outside).unwrap().runtime, AutoAcceptEdits);
        // A child of a Work round at its default: auto-accept-edits on both.
        let parent = Bound { runtime: AutoAcceptEdits, interaction: Free };
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &builtin).unwrap().runtime, AutoAcceptEdits);
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &outside).unwrap().runtime, AutoAcceptEdits);
    }

    /// A profile's ceilings lower whatever the call runs at; they refuse
    /// nothing.
    #[test]
    fn a_profiles_ceilings_lower_the_mode() {
        use RuntimeMode::*;
        let builtin = crate::harness::builtin::TRAITS;
        let careful: HarnessProfile = serde_json::from_value(serde_json::json!({"id": "careful", "revision": 1, "runtime_mode": "approval-required", "interaction_mode": "plan"})).unwrap();
        let asked = Asked { runtime: Some(FullAccess), interaction: None };
        let mode = resolve(Caller::Chat, asked, Bound::ceiling(FullAccess), Some(&careful), &builtin).unwrap();
        assert_eq!(mode, ran(ApprovalRequired, InteractionMode::Plan, Some(FullAccess), false));
    }

    /// A driver that cannot run the mode runs a stricter one and records the
    /// fallback: one that only plans runs in plan, whatever was asked; the
    /// builtin, with no reviewer of its own, runs `auto` as
    /// approval-required. A driver that runs neither is refused.
    #[test]
    fn a_driver_that_cannot_run_the_mode_falls_back() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let open = Bound::ceiling(FullAccess);
        let builtin = crate::harness::builtin::TRAITS;
        let auto = Asked { runtime: Some(Auto), interaction: None };
        assert_eq!(resolve(Caller::Chat, auto, open, None, &builtin).unwrap(), ran(ApprovalRequired, Free, Some(Auto), true));
        let reviewer = crate::harness::fake::TRAITS;
        assert_eq!(resolve(Caller::Chat, Asked::default(), open, None, &reviewer).unwrap(), ran(AutoAcceptEdits, Plan, None, true));
        let planned = Asked { runtime: None, interaction: Some(Plan) };
        assert_eq!(resolve(Caller::Chat, planned, open, None, &reviewer).unwrap(), ran(AutoAcceptEdits, Plan, None, false));
        let full_only = driver(true, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&[FullAccess])));
        let asked = Asked { runtime: Some(ApprovalRequired), interaction: None };
        let refused = resolve(Caller::Chat, asked, open, None, &full_only).unwrap_err();
        assert_eq!(refused.reason, "this driver does not run approval-required");
        let auto = Asked { runtime: Some(Auto), interaction: None };
        assert_eq!(resolve(Caller::Chat, auto, open, None, &full_only).unwrap_err().reason, "this driver runs neither auto nor approval-required");
    }
}
