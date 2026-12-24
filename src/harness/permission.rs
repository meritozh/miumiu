//! What an attempt may do without asking the owner. `resolve` decides the
//! mode a call runs at; the builtin driver then puts `builtin_gate` before
//! every effect of its tools, and a plan attempt does not even see a tool it
//! may not run (`exposes`). An agent outside the daemon asks for each
//! operation it means to make, and `agent_disposition` answers it.
use crate::{
    features::FeatureSnapshot,
    runtime::execution::is_project_shell,
    tools::types::{ApprovalClass, ToolEffectContract},
};
use miumiu_contracts::{
    harness::{DriverModes, DriverTraits, HarnessProfile},
    permission::{EffectiveMode, InteractionMode, RuntimeMode},
};
use miumiu_core::EffectClass;
use std::{
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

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
/// configured by `profile`, within `bound`, where the call lets a driver
/// outside the daemon do what `outside` says. A mode the call asked for
/// above its bound refuses the call; a default above it is lowered to it,
/// since a default is no request. The profile's ceilings then lower the
/// mode. A driver that only plans runs it in plan, and so does any driver
/// outside the daemon when the call grants it nothing to change. Such a
/// driver that would act unasked (`acts_unasked`) though the call grants it
/// no shell or no web runs at auto-accept-edits instead, where it asks
/// first and the feature the call lacks refuses what it asks. A driver that
/// does not run the runtime mode runs approval-required instead. Each
/// records `fallback`.
pub(crate) fn resolve(
    caller: Caller,
    asked: Asked,
    bound: Bound,
    profile: Option<&HarnessProfile>,
    traits: &DriverTraits,
    outside: Reach,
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
    let plans_only = traits.modes == DriverModes::PlanOnly || !traits.in_process && !outside.write;
    if plans_only && mode.interaction != InteractionMode::Plan {
        mode.interaction = InteractionMode::Plan;
        mode.fallback = true;
    }
    if !traits.in_process && !(outside.shell && outside.web) && acts_unasked(traits, &mode) {
        mode.runtime = RuntimeMode::AutoAcceptEdits;
        mode.fallback = true;
    }
    match traits.modes {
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

/// Where a mode stands among MiuMiu's modes, narrowest first: plan, then
/// each runtime mode. An agent's mode table maps each row to a mode of its
/// own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ModeRow {
    Plan,
    Runtime(RuntimeMode),
}

impl ModeRow {
    /// The row an attempt at `mode` runs in.
    pub(crate) fn of(mode: &EffectiveMode) -> Self {
        match mode.interaction {
            InteractionMode::Plan => Self::Plan,
            InteractionMode::Default => Self::Runtime(mode.runtime),
        }
    }
}

/// What a driver outside the daemon may do beyond reading, by the call's
/// features: change the workspace, run commands, reach the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Reach {
    pub write: bool,
    pub shell: bool,
    pub web: bool,
}

impl Reach {
    pub(crate) fn of(features: &FeatureSnapshot) -> Self {
        Self {
            write: features.contains_feature_id(crate::features::WORKSPACE_WRITE),
            shell: features.contains_feature_id(crate::features::PROCESS_SHELL),
            web: features.contains_feature_id(crate::features::NETWORK_WEB),
        }
    }
}

/// The kind of operation an agent outside the daemon asks permission for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OperationKind {
    Read,
    Search,
    Think,
    Edit,
    Delete,
    Move,
    Execute,
    Fetch,
    SwitchMode,
    Other,
}

/// One operation an agent asks permission for.
pub(crate) struct Operation<'a> {
    pub kind: OperationKind,
    /// The paths it acts on, as the agent named them.
    pub locations: &'a [PathBuf],
    /// For a mode switch, the narrowest row the agent's target mode maps
    /// from; none when that is not known.
    pub target: Option<ModeRow>,
}

/// How an agent's request for permission is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disposition {
    /// Allowed once, without asking the owner.
    Allow,
    /// The owner decides.
    Ask,
    /// Refused once, without asking the owner.
    Deny,
}

/// Where an attempt works and what it may never touch: an operation is
/// inside it when each path lies in one of `roots` and in no protected
/// directory.
pub(crate) struct Jail<'a> {
    /// The canonical directories the attempt works in.
    pub roots: &'a [PathBuf],
    /// Whether a canonical path is in a protected directory.
    pub protects: &'a (dyn Fn(&Path) -> bool + Send + Sync),
}

/// How an agent outside the daemon (an ACP agent, Codex) running at `mode`,
/// with the call's `reach`, is answered when it asks for `operation` in
/// `jail` (T3's `acpOperationDisposition`, with MiuMiu's capability
/// ceiling). An
/// operation that names a protected path is refused, of any kind at any
/// mode, as the builtin's jail refuses it. Reads, searches and thoughts are
/// allowed; in plan nothing else is. Full access allows whatever the call's
/// features reach; below it, an edit, a deletion or a move is allowed at
/// auto-accept-edits and above only when every path it names lies inside
/// the jail, and the rest asks the owner. A mode switch is allowed only to a
/// mode no wider than the attempt's. A path that does not resolve may name
/// a protected one, so an operation naming one asks where it would be
/// allowed.
pub(crate) fn agent_disposition(operation: &Operation<'_>, mode: &EffectiveMode, reach: Reach, jail: &Jail<'_>) -> Disposition {
    use OperationKind::*;
    let resolved: Vec<Option<PathBuf>> = operation.locations.iter().map(|path| canonical(path)).collect();
    if resolved.iter().flatten().any(|path| (jail.protects)(path)) {
        return Disposition::Deny;
    }
    let row = ModeRow::of(mode);
    let full = row == ModeRow::Runtime(RuntimeMode::FullAccess);
    let unless_full = |reached: bool| match (reached, full) {
        (false, _) => Disposition::Deny,
        (true, true) => Disposition::Allow,
        (true, false) => Disposition::Ask,
    };
    let disposition = match operation.kind {
        Read | Search | Think => Disposition::Allow,
        _ if row == ModeRow::Plan => Disposition::Deny,
        Edit | Delete | Move => match unless_full(reach.write) {
            Disposition::Ask if row >= ModeRow::Runtime(RuntimeMode::AutoAcceptEdits) && inside(jail, operation.locations) => Disposition::Allow,
            disposition => disposition,
        },
        Execute => unless_full(reach.shell),
        Fetch => unless_full(reach.web),
        SwitchMode => match operation.target {
            Some(target) if target <= row => Disposition::Allow,
            _ => Disposition::Deny,
        },
        Other => unless_full(true),
    };
    match disposition {
        Disposition::Allow if resolved.iter().any(Option::is_none) => Disposition::Ask,
        disposition => disposition,
    }
}

/// Whether every one of `paths` lies inside `jail`; never for no paths at
/// all, since the protocol drops a location it cannot read.
fn inside(jail: &Jail<'_>, paths: &[PathBuf]) -> bool {
    !paths.is_empty() && paths.iter().all(|path| contained(jail, path))
}

/// Whether `path` lies inside `jail` (review R3): it must be absolute and
/// name no `.` or `..` component (a relative path would resolve against the
/// daemon's directory); resolved through its symbolic links, it must lie in
/// one of the jail's roots and in no protected directory.
pub(crate) fn contained(jail: &Jail<'_>, path: &Path) -> bool {
    canonical(path).is_some_and(|resolved| jail.roots.iter().any(|root| resolved.starts_with(root)) && !(jail.protects)(&resolved))
}

/// Where the absolute `path` resolves: the path itself through its symbolic
/// links if it exists, else its nearest existing ancestor so resolved with
/// the rest joined back on. None for a relative path, one naming `.` or
/// `..`, or one whose nearest existing entry does not resolve (a dangling
/// or looping link).
pub(crate) fn canonical(path: &Path) -> Option<PathBuf> {
    let dotted = path.as_os_str().as_bytes().split(|byte| *byte == b'/').any(|part| part == b"." || part == b"..");
    if !path.is_absolute() || dotted {
        return None;
    }
    let existing = path.ancestors().find(|entry| entry.symlink_metadata().is_ok())?;
    let rest = path.strip_prefix(existing).ok()?;
    let resolved = existing.canonicalize().ok()?;
    Some(if rest.as_os_str().is_empty() { resolved } else { resolved.join(rest) })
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

/// Whether an attempt on a driver of `traits` at `mode` may run a command,
/// or reach the network, without asking anyone: the builtin only at full
/// access (`runs_commands_unasked`); an agent outside the daemon at auto
/// too, where it asks only before what it takes to be irreversible (D1).
/// Never in plan.
pub(crate) fn acts_unasked(traits: &DriverTraits, mode: &EffectiveMode) -> bool {
    match traits.in_process {
        true => runs_commands_unasked(mode),
        false => mode.interaction != InteractionMode::Plan && mode.runtime >= RuntimeMode::Auto,
    }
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

    /// A call whose features let a driver outside the daemon do everything.
    const OPEN: Reach = Reach { write: true, shell: true, web: true };
    /// A call that grants such a driver nothing to change.
    const NO_WRITES: Reach = Reach { write: false, ..OPEN };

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
        let resolved = |caller, asked, traits: &DriverTraits| resolve(caller, asked, open, None, traits, OPEN).unwrap();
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
        assert_eq!(resolve(Caller::Chat, Asked::default(), ceiling, None, &builtin, OPEN).unwrap(), ran(AutoAcceptEdits, Free, None, false));
        let asked = Asked { runtime: Some(FullAccess), interaction: None };
        let refused = resolve(Caller::Chat, asked, ceiling, None, &builtin, OPEN).unwrap_err();
        assert_eq!(refused.reason, "runtime mode full-access is above the bound auto-accept-edits");
        assert_eq!(refused.asked, ran(FullAccess, Free, Some(FullAccess), false));
        let within = Asked { runtime: Some(ApprovalRequired), interaction: None };
        assert_eq!(resolve(Caller::Chat, within, ceiling, None, &builtin, OPEN).unwrap().runtime, ApprovalRequired);

        // A child of a chat attempt at approval-required in plan.
        let parent = Bound { runtime: ApprovalRequired, interaction: Plan };
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &builtin, OPEN).unwrap(), ran(ApprovalRequired, Plan, None, false));
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &outside, OPEN).unwrap(), ran(ApprovalRequired, Plan, None, false));
        let free = Asked { runtime: None, interaction: Some(Free) };
        let refused = resolve(Caller::Chat, free, parent, None, &builtin, OPEN).unwrap_err();
        assert_eq!(refused.reason, "interaction mode default is above the bound plan");
        // A child of a full-access attempt, a chat turn or a Work round that
        // asked for full access: the builtin takes its parent's mode, any
        // other driver no more than auto-accept-edits.
        let parent = Bound { runtime: FullAccess, interaction: Free };
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &builtin, OPEN).unwrap().runtime, FullAccess);
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &outside, OPEN).unwrap().runtime, AutoAcceptEdits);
        // A child of a Work round at its default: auto-accept-edits on both.
        let parent = Bound { runtime: AutoAcceptEdits, interaction: Free };
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &builtin, OPEN).unwrap().runtime, AutoAcceptEdits);
        assert_eq!(resolve(Caller::Chat, Asked::default(), parent, None, &outside, OPEN).unwrap().runtime, AutoAcceptEdits);
    }

    /// A profile's ceilings lower whatever the call runs at; they refuse
    /// nothing.
    #[test]
    fn a_profiles_ceilings_lower_the_mode() {
        use RuntimeMode::*;
        let builtin = crate::harness::builtin::TRAITS;
        let careful: HarnessProfile = serde_json::from_value(serde_json::json!({"id": "careful", "revision": 1, "runtime_mode": "approval-required", "interaction_mode": "plan"})).unwrap();
        let asked = Asked { runtime: Some(FullAccess), interaction: None };
        let mode = resolve(Caller::Chat, asked, Bound::ceiling(FullAccess), Some(&careful), &builtin, OPEN).unwrap();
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
        assert_eq!(resolve(Caller::Chat, auto, open, None, &builtin, OPEN).unwrap(), ran(ApprovalRequired, Free, Some(Auto), true));
        let reviewer = crate::harness::fake::TRAITS;
        assert_eq!(resolve(Caller::Chat, Asked::default(), open, None, &reviewer, OPEN).unwrap(), ran(AutoAcceptEdits, Plan, None, true));
        let planned = Asked { runtime: None, interaction: Some(Plan) };
        assert_eq!(resolve(Caller::Chat, planned, open, None, &reviewer, OPEN).unwrap(), ran(AutoAcceptEdits, Plan, None, false));
        let full_only = driver(true, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&[FullAccess])));
        let asked = Asked { runtime: Some(ApprovalRequired), interaction: None };
        let refused = resolve(Caller::Chat, asked, open, None, &full_only, OPEN).unwrap_err();
        assert_eq!(refused.reason, "this driver does not run approval-required");
        let auto = Asked { runtime: Some(Auto), interaction: None };
        assert_eq!(resolve(Caller::Chat, auto, open, None, &full_only, OPEN).unwrap_err().reason, "this driver runs neither auto nor approval-required");
    }

    /// A driver outside the daemon that the call grants nothing to change
    /// (no workspace writes, or a Work round) runs in plan and records the
    /// fallback unless the call asked for plan; the builtin runs as asked,
    /// its tools being its ceiling.
    #[test]
    fn a_call_that_grants_no_writes_holds_a_driver_outside_the_daemon_to_plan() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let open = Bound::ceiling(FullAccess);
        let outside = driver(false, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&RuntimeMode::ALL)));
        let builtin = crate::harness::builtin::TRAITS;
        assert_eq!(resolve(Caller::Chat, Asked::default(), open, None, &outside, NO_WRITES).unwrap(), ran(AutoAcceptEdits, Plan, None, true));
        assert_eq!(resolve(Caller::Unattended, Asked::default(), open, None, &outside, NO_WRITES).unwrap(), ran(AutoAcceptEdits, Plan, None, true));
        let planned = Asked { runtime: None, interaction: Some(Plan) };
        assert_eq!(resolve(Caller::Unattended, planned, open, None, &outside, NO_WRITES).unwrap(), ran(AutoAcceptEdits, Plan, None, false));
        assert_eq!(resolve(Caller::Chat, Asked::default(), open, None, &outside, OPEN).unwrap(), ran(AutoAcceptEdits, Free, None, false));
        assert_eq!(resolve(Caller::Chat, Asked::default(), open, None, &builtin, NO_WRITES).unwrap(), ran(FullAccess, Free, None, false));
    }

    /// A driver outside the daemon acts unasked at auto and full access, so
    /// a call whose features grant it no shell or no web (it would never ask
    /// for what the call lacks) holds it to auto-accept-edits, where it asks
    /// first, and records the fallback; one whose table lacks that row runs
    /// approval-required. A call that grants both, a call that plans and
    /// the builtin, whose tools are its ceiling, run as asked.
    #[test]
    fn a_call_without_shell_or_web_holds_a_driver_outside_the_daemon_below_auto() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let open = Bound::ceiling(FullAccess);
        let outside = driver(false, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&RuntimeMode::ALL)));
        let (no_shell, no_web) = (Reach { shell: false, ..OPEN }, Reach { web: false, ..OPEN });
        for runtime in [Auto, FullAccess] {
            let asked = Asked { runtime: Some(runtime), interaction: None };
            for reach in [no_shell, no_web] {
                assert_eq!(resolve(Caller::Chat, asked, open, None, &outside, reach).unwrap(), ran(AutoAcceptEdits, Free, Some(runtime), true), "{runtime:?} {reach:?}");
            }
            assert_eq!(resolve(Caller::Chat, asked, open, None, &outside, OPEN).unwrap(), ran(runtime, Free, Some(runtime), false), "{runtime:?}");
            let planned = Asked { runtime: Some(runtime), interaction: Some(Plan) };
            assert_eq!(resolve(Caller::Chat, planned, open, None, &outside, no_shell).unwrap(), ran(runtime, Plan, Some(runtime), false), "{runtime:?} in plan");
        }
        let edits = Asked { runtime: Some(AutoAcceptEdits), interaction: None };
        assert_eq!(resolve(Caller::Chat, edits, open, None, &outside, no_shell).unwrap(), ran(AutoAcceptEdits, Free, Some(AutoAcceptEdits), false));
        let asking = driver(false, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&[ApprovalRequired, Auto])));
        let auto = Asked { runtime: Some(Auto), interaction: None };
        assert_eq!(resolve(Caller::Chat, auto, open, None, &asking, no_web).unwrap(), ran(ApprovalRequired, Free, Some(Auto), true));
        let full = Asked { runtime: Some(FullAccess), interaction: None };
        assert_eq!(resolve(Caller::Chat, full, open, None, &crate::harness::builtin::TRAITS, no_shell).unwrap(), ran(FullAccess, Free, Some(FullAccess), false));
    }

    /// The builtin acts unasked only at full access; an agent outside the
    /// daemon at auto too; neither in plan.
    #[test]
    fn an_agent_outside_the_daemon_acts_unasked_from_auto() {
        let builtin = crate::harness::builtin::TRAITS;
        let outside = driver(false, DriverModes::Runtime(miumiu_contracts::permission::RuntimeModes::of(&RuntimeMode::ALL)));
        for runtime in RuntimeMode::ALL {
            let free = mode(runtime, InteractionMode::Default);
            assert_eq!(acts_unasked(&builtin, &free), runtime == RuntimeMode::FullAccess, "builtin at {runtime:?}");
            assert_eq!(acts_unasked(&outside, &free), runtime >= RuntimeMode::Auto, "outside at {runtime:?}");
            let planned = mode(runtime, InteractionMode::Plan);
            assert!(!acts_unasked(&builtin, &planned) && !acts_unasked(&outside, &planned), "{runtime:?} in plan");
        }
    }

    /// A jail of `root` that protects `protected`.
    fn jail_of<'a>(roots: &'a [PathBuf], protects: &'a (dyn Fn(&Path) -> bool + Send + Sync)) -> Jail<'a> {
        Jail { roots, protects }
    }

    /// Each row of the ACP disposition, at each mode: whatever names a
    /// protected path is refused; reads are allowed; in plan nothing else
    /// is; full access allows what the features reach; an edit inside the
    /// workspace runs at auto-accept-edits and auto; commands, fetches and
    /// the rest ask; a feature the call lacks refuses its kind at every
    /// mode; a mode switch goes only as wide as the attempt. A path that
    /// does not resolve turns an allowance into a question.
    #[test]
    fn an_agents_operation_is_answered_by_its_kind_and_the_mode() {
        use Disposition::{Allow, Ask, Deny};
        use OperationKind::*;
        use RuntimeMode::{ApprovalRequired as Required, Auto, AutoAcceptEdits as Edits, FullAccess as Full};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (workspace, guarded) = (root.join("ws"), root.join("ws/.secrets"));
        std::fs::create_dir_all(&guarded).unwrap();
        let roots = [workspace.clone()];
        let protects = |path: &Path| path.starts_with(root.join("ws/.secrets"));
        let jail = jail_of(&roots, &protects);
        let inner = [workspace.join("notes.md")];
        let outer = [root.join("elsewhere.md")];
        let secret = [guarded.join("key")];
        let unresolved = [PathBuf::from("ws/notes.md")];
        let all = Reach { write: true, shell: true, web: true };
        let modes = |interaction| [Required, Edits, Auto, Full].map(|runtime| mode(runtime, interaction));
        let decide = |kind, locations: &[PathBuf], reach| {
            let operation = Operation { kind, locations, target: None };
            let free = modes(InteractionMode::Default).map(|at| agent_disposition(&operation, &at, reach, &jail));
            let planned = modes(InteractionMode::Plan).map(|at| agent_disposition(&operation, &at, reach, &jail));
            (free, planned)
        };
        for kind in [Read, Search, Think] {
            assert_eq!(decide(kind, &inner, all), ([Allow; 4], [Allow; 4]), "{kind:?}");
            assert_eq!(decide(kind, &outer, all), ([Allow; 4], [Allow; 4]), "{kind:?} outside the workspace");
            assert_eq!(decide(kind, &secret, all), ([Deny; 4], [Deny; 4]), "{kind:?} of a protected path");
            assert_eq!(decide(kind, &unresolved, all), ([Ask; 4], [Ask; 4]), "{kind:?} of a path that does not resolve");
        }
        for kind in [Edit, Delete, Move] {
            assert_eq!(decide(kind, &inner, all), ([Ask, Allow, Allow, Allow], [Deny; 4]), "{kind:?}");
            assert_eq!(decide(kind, &outer, all), ([Ask, Ask, Ask, Allow], [Deny; 4]), "{kind:?} outside the workspace");
            assert_eq!(decide(kind, &secret, all), ([Deny; 4], [Deny; 4]), "{kind:?} of a protected path");
            assert_eq!(decide(kind, &[inner[0].clone(), secret[0].clone()], all), ([Deny; 4], [Deny; 4]), "{kind:?} of a protected path among others");
            assert_eq!(decide(kind, &unresolved, all), ([Ask; 4], [Deny; 4]), "{kind:?} of a path that does not resolve");
            assert_eq!(decide(kind, &[], all), ([Ask, Ask, Ask, Allow], [Deny; 4]), "{kind:?} naming no path");
            assert_eq!(decide(kind, &inner, Reach { write: false, ..all }), ([Deny; 4], [Deny; 4]), "{kind:?} without workspace writes");
        }
        assert_eq!(decide(Execute, &[], all), ([Ask, Ask, Ask, Allow], [Deny; 4]));
        assert_eq!(decide(Execute, &secret, all), ([Deny; 4], [Deny; 4]));
        assert_eq!(decide(Execute, &unresolved, all), ([Ask; 4], [Deny; 4]));
        assert_eq!(decide(Execute, &[], Reach { shell: false, ..all }), ([Deny; 4], [Deny; 4]));
        assert_eq!(decide(Fetch, &[], all), ([Ask, Ask, Ask, Allow], [Deny; 4]));
        assert_eq!(decide(Fetch, &[], Reach { web: false, ..all }), ([Deny; 4], [Deny; 4]));
        assert_eq!(decide(Other, &inner, all), ([Ask, Ask, Ask, Allow], [Deny; 4]));
        assert_eq!(decide(Other, &secret, all), ([Deny; 4], [Deny; 4]));

        let switch = |target| {
            let operation = Operation { kind: SwitchMode, locations: &[], target };
            modes(InteractionMode::Default).map(|at| agent_disposition(&operation, &at, all, &jail))
        };
        assert_eq!(switch(Some(ModeRow::Plan)), [Allow; 4]);
        assert_eq!(switch(Some(ModeRow::Runtime(Edits))), [Deny, Allow, Allow, Allow]);
        assert_eq!(switch(Some(ModeRow::Runtime(Full))), [Deny, Deny, Deny, Allow]);
        assert_eq!(switch(None), [Deny; 4]);
    }

    /// The workspace check of an edit (review R3): a path must be absolute,
    /// name no `.` or `..`, and resolve, through its links, into a root and
    /// out of every protected directory. A path that does not exist yet
    /// resolves through its nearest existing ancestor; a dangling link does
    /// not resolve at all.
    #[test]
    fn a_path_is_inside_the_jail_only_where_it_resolves_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let workspace = root.join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        std::os::unix::fs::symlink(root.join("outside"), workspace.join("escape")).unwrap();
        std::os::unix::fs::symlink(workspace.join("src"), root.join("outside/back")).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), workspace.join("dangling")).unwrap();
        let roots = [workspace.clone()];
        let protects = |path: &Path| path.ends_with("guarded") || path.starts_with(root.join("ws/guarded"));
        let jail = jail_of(&roots, &protects);
        let at = |path: PathBuf| contained(&jail, &path);

        assert!(at(workspace.join("src/main.rs")), "an existing directory's new file");
        assert!(at(workspace.join("src/new/deeper/file.rs")), "a path that does not exist yet");
        assert!(at(root.join("outside/back/main.rs")), "a link from outside into the workspace");
        assert!(!at(workspace.join("escape/file.rs")), "a link out of the workspace");
        assert!(!at(workspace.join("dangling")), "a dangling link");
        assert!(!at(workspace.join("dangling/file.rs")), "below a dangling link");
        assert!(!at(workspace.join("guarded/file.rs")), "a protected directory in the workspace");
        assert!(!at(workspace.join("src/../../outside/file.rs")), "a `..` component");
        assert!(!at(workspace.join("nope/../../../etc/passwd")), "R3's example");
        assert!(!at(workspace.join("./src/main.rs")), "a `.` component");
        assert!(!at(workspace.join("src/.")), "a trailing `.`");
        assert!(!at(PathBuf::from("src/main.rs")), "a relative path");
        assert!(!at(root.join("outside/file.rs")), "outside the workspace");
        // The temporary directory's own alias (/var for /private/var on
        // macOS) resolves to the same canonical workspace.
        let alias = Path::new("/var").join(workspace.strip_prefix("/private/var").unwrap_or(&workspace));
        if alias != workspace && alias.exists() {
            assert!(at(alias.join("src/main.rs")), "the workspace through an alias");
        }
        assert!(!inside(&jail, &[]), "no paths at all");
    }
}
