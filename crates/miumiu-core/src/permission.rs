//! What an attempt may do without asking the owner. `resolve` decides the
//! mode a call runs at; the builtin driver then puts `builtin_gate` before
//! every effect of its tools, and a plan attempt does not even see a tool it
//! may not run (`exposes`). An agent outside the daemon asks for each
//! operation it means to make, and `agent_disposition` answers it.
use crate::{
    entry::Execution, profiles,
    tool::{ApprovalClass, ToolEffectContract},
    EffectClass, FeatureSnapshot,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::{Path, PathBuf};

/// What an approval request is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestKind {
    Command,
    FileChange,
    Permission,
}

impl RequestKind {
    pub fn of_builtin(execution: Execution, class: ApprovalClass) -> Self {
        match (execution, class) {
            (_, ApprovalClass::WorkspaceEdit) => Self::FileChange,
            (Execution::Shell, _) => Self::Command,
            _ => Self::Permission,
        }
    }
}

/// How far an attempt may act without asking, from asking before every
/// change to never asking. Ordered by that reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}

impl RuntimeMode {
    pub const ALL: [Self; 4] = [Self::ApprovalRequired, Self::AutoAcceptEdits, Self::Auto, Self::FullAccess];
}

/// Whether an attempt may change anything: `Plan` only reads, and orders
/// below `Default`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InteractionMode {
    Plan,
    #[default]
    Default,
}

/// The modes an attempt runs at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveMode {
    pub runtime: RuntimeMode,
    pub interaction: InteractionMode,
    /// The runtime mode the call asked for, when it named one.
    pub requested: Option<RuntimeMode>,
    /// Whether the driver could not run the asked mode and runs a stricter
    /// one instead.
    pub fallback: bool,
}

/// What a turn that asks for no mode runs at: full access, and it may
/// change things.
impl Default for EffectiveMode {
    fn default() -> Self {
        Self {
            runtime: RuntimeMode::FullAccess,
            interaction: InteractionMode::Default,
            requested: None,
            fallback: false,
        }
    }
}

/// A set of runtime modes; it lists them in their order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RuntimeModes(u8);

impl RuntimeModes {
    pub const fn of(modes: &[RuntimeMode]) -> Self {
        let (mut bits, mut i) = (0u8, 0);
        while i < modes.len() {
            bits |= 1 << modes[i] as u8;
            i += 1;
        }
        Self(bits)
    }

    pub const fn contains(self, mode: RuntimeMode) -> bool {
        self.0 & (1 << mode as u8) != 0
    }

    pub fn iter(self) -> impl Iterator<Item = RuntimeMode> {
        RuntimeMode::ALL.into_iter().filter(move |mode| self.contains(*mode))
    }
}

impl Serialize for RuntimeModes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for RuntimeModes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::of(&Vec::<RuntimeMode>::deserialize(deserializer)?))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverModes {
    /// Only reads: every attempt it runs is in plan.
    PlanOnly,
    /// Runs attempts in either interaction mode, at these runtime modes.
    Runtime(RuntimeModes),
}

/// The widest mode a call may run at: the daemon's `maxRuntimeMode`, and
/// for a child call its parent's mode too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bound {
    pub runtime: RuntimeMode,
    pub interaction: InteractionMode,
}

impl Bound {
    /// The daemon's own bound: at most `runtime`, in either interaction mode.
    pub fn ceiling(runtime: RuntimeMode) -> Self {
        Self { runtime, interaction: InteractionMode::Default }
    }

    /// This bound for a child call of an attempt at `parent`: no wider than
    /// the parent's mode in either.
    pub fn under(self, parent: &EffectiveMode) -> Self {
        Self { runtime: self.runtime.min(parent.runtime), interaction: self.interaction.min(parent.interaction) }
    }
}

/// The call's requested modes, including defaults from session settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Asked {
    pub runtime: Option<RuntimeMode>,
    pub interaction: Option<InteractionMode>,
}

/// A call that asked for more than its bound allows does not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The mode the call asked for.
    pub asked: EffectiveMode,
    pub reason: String,
}

fn name(value: impl serde::Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// The facts about a runner that can limit a call's modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Runner {
    pub in_process: bool,
    pub modes: DriverModes,
    /// An optional cap on both dimensions, applied after the caller's bound.
    pub profile_ceiling: Option<(RuntimeMode, InteractionMode)>,
}

/// Resolve the requested mode within the parent and daemon bounds,
/// the driver profile, and the available features. An explicit request
/// above the bound fails. A default is lowered to the bound. The profile's ceilings then lower the
/// mode. A driver that only plans runs it in plan, and so does any driver
/// outside the daemon when the call grants it nothing to change. Such a
/// driver that would act unasked (`acts_unasked`) though the call grants it
/// no shell or no web runs at auto-accept-edits instead, where it asks
/// first and the feature the call lacks refuses what it asks. A driver that
/// does not run the runtime mode runs approval-required instead. Each
/// records `fallback`.
pub fn resolve(
    asked: Asked,
    bound: Bound,
    runner: Runner,
    outside: Reach,
) -> Result<EffectiveMode, Refused> {
    let default_runtime = if runner.in_process { RuntimeMode::FullAccess } else { RuntimeMode::AutoAcceptEdits };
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
    if let Some((runtime, interaction)) = runner.profile_ceiling {
        mode.runtime = mode.runtime.min(runtime);
        mode.interaction = mode.interaction.min(interaction);
    }
    let plans_only = runner.modes == DriverModes::PlanOnly || !runner.in_process && !outside.write;
    if plans_only && mode.interaction != InteractionMode::Plan {
        mode.interaction = InteractionMode::Plan;
        mode.fallback = true;
    }
    if !runner.in_process && !(outside.shell && outside.web) && acts_unasked(runner.in_process, &mode) {
        mode.runtime = RuntimeMode::AutoAcceptEdits;
        mode.fallback = true;
    }
    match runner.modes {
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
pub enum ModeRow {
    Plan,
    Runtime(RuntimeMode),
}

impl ModeRow {
    /// The row an attempt at `mode` runs in.
    pub fn of(mode: &EffectiveMode) -> Self {
        match mode.interaction {
            InteractionMode::Plan => Self::Plan,
            InteractionMode::Default => Self::Runtime(mode.runtime),
        }
    }
}

/// What a driver outside the daemon may do beyond reading, by the call's
/// features: change the workspace, run commands, reach the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    pub write: bool,
    pub shell: bool,
    pub web: bool,
}

impl Reach {
    pub fn of(features: &FeatureSnapshot) -> Self {
        Self {
            write: features.contains_feature_id(profiles::WORKSPACE_WRITE),
            shell: features.contains_feature_id(profiles::PROCESS_SHELL),
            web: features.contains_feature_id(profiles::NETWORK_WEB),
        }
    }
}

/// The kind of operation an agent outside the daemon asks permission for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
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
pub struct Operation<'a> {
    pub kind: OperationKind,
    /// One canonical path per reported location, in order. Keep failed
    /// resolutions as `None` so an incomplete list cannot grant permission.
    pub locations: &'a [Option<PathBuf>],
    /// For a mode switch, the narrowest row the agent's target mode maps
    /// from; none when that is not known.
    pub target: Option<ModeRow>,
}

/// How an agent's request for permission is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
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
pub struct Jail<'a> {
    /// The canonical directories the attempt works in.
    pub roots: &'a [PathBuf],
    /// Pure membership check against the sandbox's protected directories.
    pub protects: &'a (dyn Fn(&Path) -> bool + Send + Sync),
}

impl Jail<'_> {
    /// Whether a canonical path is in a workspace root and unprotected.
    pub fn contains(&self, path: &Path) -> bool {
        self.roots.iter().any(|root| path.starts_with(root)) && !(self.protects)(path)
    }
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
pub fn agent_disposition(operation: &Operation<'_>, mode: &EffectiveMode, reach: Reach, jail: &Jail<'_>) -> Disposition {
    use OperationKind::*;
    if operation.locations.iter().flatten().any(|path| (jail.protects)(path)) {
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
        Disposition::Allow if operation.locations.iter().any(Option::is_none) => Disposition::Ask,
        disposition => disposition,
    }
}

/// Whether every one of `paths` lies inside `jail`; never for no paths at
/// all, since the protocol drops a location it cannot read.
fn inside(jail: &Jail<'_>, paths: &[Option<PathBuf>]) -> bool {
    !paths.is_empty() && paths.iter().all(|path| path.as_deref().is_some_and(|p| jail.contains(p)))
}

/// What the gate says about one effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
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
/// Approvals expire after 15 minutes or at the attempt deadline, whichever comes first.
pub fn approval_expiry(now_ms: i64, deadline_ms: Option<i64>) -> i64 {
    let expiry = now_ms.saturating_add(CHAT_APPROVAL_MS);
    deadline_ms.map_or(expiry, |deadline| expiry.min(deadline))
}

/// Whether a tool of `effect` runs at any mode without asking: it only
/// reads, starts a child call that gates its own effects, or writes
/// only what MiuMiu itself records.
fn never_asks(effect: &ToolEffectContract) -> bool {
    matches!(effect.effect_class, EffectClass::Pure | EffectClass::ReadOnly)
        || matches!(effect.approval, ApprovalClass::Child | ApprovalClass::Internal)
}

/// Whether an attempt at `mode` sees a tool of `effect` at all. A plan
/// attempt sees only the tools that never ask: a child it starts runs in
/// plan too.
pub fn exposes(effect: &ToolEffectContract, mode: &EffectiveMode) -> bool {
    mode.interaction != InteractionMode::Plan || (!effect.plan_hidden && never_asks(effect))
}

/// Whether the builtin runs an effect of `effect` at `mode`, asks first, or
/// refuses it, given what the owner already consented to; the first rule
/// that holds decides.
pub fn builtin_gate(effect: &ToolEffectContract, mode: &EffectiveMode, session_consent: bool) -> Gate {
    if !exposes(effect, mode) {
        return Gate::Refuse;
    }
    if never_asks(effect) || (mode.runtime == RuntimeMode::FullAccess && effect.approval != ApprovalClass::Explicit) {
        return Gate::Allow;
    }
    if session_consent {
        return Gate::Allow;
    }
    // The jail already keeps an edit's canonical path inside the workspace.
    if mode.runtime >= RuntimeMode::AutoAcceptEdits && effect.approval == ApprovalClass::WorkspaceEdit {
        return Gate::Allow;
    }
    Gate::Ask
}

/// Whether an attempt at this mode runs a command without asking.
pub fn runs_commands_unasked(mode: &EffectiveMode) -> bool {
    builtin_gate(&ToolEffectContract::non_idempotent_write(), mode, false) == Gate::Allow
}

/// Whether a runner at `mode` may run a command,
/// or reach the network, without asking anyone: the builtin only at full
/// access (`runs_commands_unasked`); an agent outside the daemon at auto
/// too, where it asks only before what it takes to be irreversible (D1).
/// Never in plan.
pub fn acts_unasked(in_process: bool, mode: &EffectiveMode) -> bool {
    match in_process {
        true => runs_commands_unasked(mode),
        false => mode.interaction != InteractionMode::Plan && mode.runtime >= RuntimeMode::Auto,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The wire values and order the modes keep: kebab-case, plan below the
    /// default interaction, approval-required below full access.
    #[test]
    fn modes_keep_their_wire_values_and_order() {
        assert_eq!(
            serde_json::to_value(RuntimeMode::ALL).unwrap(),
            json!(["approval-required", "auto-accept-edits", "auto", "full-access"])
        );
        assert!(RuntimeMode::ApprovalRequired < RuntimeMode::AutoAcceptEdits && RuntimeMode::Auto < RuntimeMode::FullAccess);
        assert_eq!(serde_json::to_value([InteractionMode::Plan, InteractionMode::Default]).unwrap(), json!(["plan", "default"]));
        assert!(InteractionMode::Plan < InteractionMode::Default);
        assert!(serde_json::from_value::<RuntimeMode>(json!("full_access")).is_err());
    }

    #[test]
    fn a_mode_set_lists_its_members_in_order() {
        let set = RuntimeModes::of(&[RuntimeMode::FullAccess, RuntimeMode::ApprovalRequired]);
        assert!(set.contains(RuntimeMode::FullAccess) && !set.contains(RuntimeMode::Auto));
        let value = serde_json::to_value(set).unwrap();
        assert_eq!(value, json!(["approval-required", "full-access"]));
        assert_eq!(serde_json::from_value::<RuntimeModes>(value).unwrap(), set);
    }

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
            let decided = [Required, Edits, Auto, Full].map(|runtime| builtin_gate(&effect, &mode(runtime, InteractionMode::Default), false));
            assert_eq!(decided, expected, "{name}");
            let planned = [Required, Edits, Auto, Full].map(|runtime| builtin_gate(&effect, &mode(runtime, InteractionMode::Plan), false));
            let in_plan = if matches!(name, "edit" | "command") { Refuse } else { Allow };
            assert_eq!(planned, [in_plan; 4], "{name} in plan");
            assert_eq!(exposes(&effect, &mode(Full, InteractionMode::Plan)), in_plan == Allow, "{name} exposed in plan");
            assert!(exposes(&effect, &mode(Required, InteractionMode::Default)), "{name} exposed outside plan");
        }
    }

    #[test]
    fn explicit_writes_need_consent_even_in_full_access() {
        let write = ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::Explicit);
        let full = EffectiveMode::default();
        assert_eq!(builtin_gate(&write, &full, false), Gate::Ask);
        assert_eq!(builtin_gate(&write, &full, true), Gate::Allow);
    }

    #[test]
    fn plan_hidden_overrides_even_reads_and_internal_writes() {
        for effect in [
            ToolEffectContract::read_only(),
            ToolEffectContract::non_idempotent_write().with_approval(ApprovalClass::Internal),
        ] {
            let hidden = effect.with_plan_hidden();
            let plan = mode(RuntimeMode::FullAccess, InteractionMode::Plan);
            assert!(exposes(&effect, &plan));
            assert!(!exposes(&hidden, &plan));
            assert_eq!(builtin_gate(&hidden, &plan, true), Gate::Refuse);
            assert!(exposes(&hidden, &mode(RuntimeMode::ApprovalRequired, InteractionMode::Default)));
        }
    }

    /// Only a full-access attempt that may change things runs a command
    /// without asking.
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
        let accepted = true;
        for approval in [ApprovalClass::Command, ApprovalClass::WorkspaceEdit] {
            let effect = effect(EffectClass::NonIdempotentWrite, approval);
            let asking = mode(RuntimeMode::ApprovalRequired, InteractionMode::Default);
            assert_eq!(builtin_gate(&effect, &asking, false), Gate::Ask, "{approval:?}");
            assert_eq!(builtin_gate(&effect, &asking, accepted), Gate::Allow, "{approval:?}");
            assert_eq!(builtin_gate(&effect, &mode(RuntimeMode::FullAccess, InteractionMode::Plan), accepted), Gate::Refuse, "{approval:?}");
        }
    }

    #[test]
    fn an_approval_expires_at_the_earlier_of_fifteen_minutes_and_the_deadline() {
        let (now, minute) = (1_000_000, 60_000);
        assert_eq!(approval_expiry(now, None), now + 15 * minute);
        assert_eq!(approval_expiry(now, Some(now + minute)), now + minute);
        assert_eq!(approval_expiry(now, Some(now + 20 * minute)), now + 15 * minute);
    }

    /// A call whose features let a driver outside the daemon do everything.
    const OPEN: Reach = Reach { write: true, shell: true, web: true };
    /// A call that grants such a driver nothing to change.
    const NO_WRITES: Reach = Reach { write: false, ..OPEN };

    const BUILTIN: Runner = Runner {
        in_process: true,
        modes: DriverModes::Runtime(RuntimeModes::of(&[
            RuntimeMode::ApprovalRequired,
            RuntimeMode::AutoAcceptEdits,
            RuntimeMode::FullAccess,
        ])),
        profile_ceiling: None,
    };
    const OUTSIDE: Runner = Runner {
        in_process: false,
        modes: DriverModes::Runtime(RuntimeModes::of(&RuntimeMode::ALL)),
        profile_ceiling: None,
    };

    fn ran(runtime: RuntimeMode, interaction: InteractionMode, requested: Option<RuntimeMode>, fallback: bool) -> EffectiveMode {
        EffectiveMode { runtime, interaction, requested, fallback }
    }

    /// The builtin and external defaults apply only when the call omits a mode.
    #[test]
    fn a_call_runs_its_request_or_its_drivers_default() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let open = Bound::ceiling(FullAccess);
        let none = Asked::default();
        let resolved = |asked, runner| resolve(asked, open, runner, OPEN).unwrap();
        assert_eq!(resolved(none, BUILTIN), ran(FullAccess, Free, None, false));
        assert_eq!(resolved(none, OUTSIDE), ran(AutoAcceptEdits, Free, None, false));
        let asked = Asked { runtime: Some(ApprovalRequired), interaction: Some(Plan) };
        assert_eq!(resolved(asked, BUILTIN), ran(ApprovalRequired, Plan, Some(ApprovalRequired), false));
        let wider = Asked { runtime: Some(FullAccess), interaction: None };
        assert_eq!(resolved(wider, BUILTIN), ran(FullAccess, Free, Some(FullAccess), false));
    }

    /// A child call and the daemon's ceiling bound a call the same way: a
    /// mode asked above the bound refuses the call, with the reason; a
    /// default above it is lowered to it. A child of a plan parent plans.
    #[test]
    fn a_bound_refuses_a_request_above_it_and_lowers_a_default() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let ceiling = Bound::ceiling(AutoAcceptEdits);
        assert_eq!(resolve(Asked::default(), ceiling, BUILTIN, OPEN).unwrap(), ran(AutoAcceptEdits, Free, None, false));
        let asked = Asked { runtime: Some(FullAccess), interaction: None };
        let refused = resolve(asked, ceiling, BUILTIN, OPEN).unwrap_err();
        assert_eq!(refused.reason, "runtime mode full-access is above the bound auto-accept-edits");
        assert_eq!(refused.asked, ran(FullAccess, Free, Some(FullAccess), false));
        let within = Asked { runtime: Some(ApprovalRequired), interaction: None };
        assert_eq!(resolve(within, ceiling, BUILTIN, OPEN).unwrap().runtime, ApprovalRequired);

        // A child of a chat attempt at approval-required in plan.
        let parent = Bound { runtime: ApprovalRequired, interaction: Plan };
        assert_eq!(resolve(Asked::default(), parent, BUILTIN, OPEN).unwrap(), ran(ApprovalRequired, Plan, None, false));
        assert_eq!(resolve(Asked::default(), parent, OUTSIDE, OPEN).unwrap(), ran(ApprovalRequired, Plan, None, false));
        let free = Asked { runtime: None, interaction: Some(Free) };
        let refused = resolve(free, parent, BUILTIN, OPEN).unwrap_err();
        assert_eq!(refused.reason, "interaction mode default is above the bound plan");
        // The external default remains narrower than a full-access parent.
        let parent = Bound { runtime: FullAccess, interaction: Free };
        assert_eq!(resolve(Asked::default(), parent, BUILTIN, OPEN).unwrap().runtime, FullAccess);
        assert_eq!(resolve(Asked::default(), parent, OUTSIDE, OPEN).unwrap().runtime, AutoAcceptEdits);
        // Both drivers stay within a parent's auto-accept-edits bound.
        let parent = Bound { runtime: AutoAcceptEdits, interaction: Free };
        assert_eq!(resolve(Asked::default(), parent, BUILTIN, OPEN).unwrap().runtime, AutoAcceptEdits);
        assert_eq!(resolve(Asked::default(), parent, OUTSIDE, OPEN).unwrap().runtime, AutoAcceptEdits);
    }

    /// A profile's ceilings lower whatever the call runs at; they refuse
    /// nothing.
    #[test]
    fn a_profiles_ceilings_lower_the_mode() {
        use RuntimeMode::*;
        let careful = Runner { profile_ceiling: Some((ApprovalRequired, InteractionMode::Plan)), ..BUILTIN };
        let asked = Asked { runtime: Some(FullAccess), interaction: None };
        let mode = resolve(asked, Bound::ceiling(FullAccess), careful, OPEN).unwrap();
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
        let auto = Asked { runtime: Some(Auto), interaction: None };
        assert_eq!(resolve(auto, open, BUILTIN, OPEN).unwrap(), ran(ApprovalRequired, Free, Some(Auto), true));
        let reviewer = Runner { modes: DriverModes::PlanOnly, ..OUTSIDE };
        assert_eq!(resolve(Asked::default(), open, reviewer, OPEN).unwrap(), ran(AutoAcceptEdits, Plan, None, true));
        let planned = Asked { runtime: None, interaction: Some(Plan) };
        assert_eq!(resolve(planned, open, reviewer, OPEN).unwrap(), ran(AutoAcceptEdits, Plan, None, false));
        let full_only = Runner { modes: DriverModes::Runtime(RuntimeModes::of(&[FullAccess])), ..BUILTIN };
        let asked = Asked { runtime: Some(ApprovalRequired), interaction: None };
        let refused = resolve(asked, open, full_only, OPEN).unwrap_err();
        assert_eq!(refused.reason, "this driver does not run approval-required");
        let auto = Asked { runtime: Some(Auto), interaction: None };
        assert_eq!(resolve(auto, open, full_only, OPEN).unwrap_err().reason, "this driver runs neither auto nor approval-required");
    }

    /// A driver outside the daemon that the call grants nothing to change
    /// runs in plan and records the
    /// fallback unless the call asked for plan; the builtin runs as asked,
    /// its tools being its ceiling.
    #[test]
    fn a_call_that_grants_no_writes_holds_a_driver_outside_the_daemon_to_plan() {
        use InteractionMode::{Default as Free, Plan};
        use RuntimeMode::*;
        let open = Bound::ceiling(FullAccess);
        assert_eq!(resolve(Asked::default(), open, OUTSIDE, NO_WRITES).unwrap(), ran(AutoAcceptEdits, Plan, None, true));
        let planned = Asked { runtime: None, interaction: Some(Plan) };
        assert_eq!(resolve(planned, open, OUTSIDE, NO_WRITES).unwrap(), ran(AutoAcceptEdits, Plan, None, false));
        assert_eq!(resolve(Asked::default(), open, OUTSIDE, OPEN).unwrap(), ran(AutoAcceptEdits, Free, None, false));
        assert_eq!(resolve(Asked::default(), open, BUILTIN, NO_WRITES).unwrap(), ran(FullAccess, Free, None, false));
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
        let (no_shell, no_web) = (Reach { shell: false, ..OPEN }, Reach { web: false, ..OPEN });
        for runtime in [Auto, FullAccess] {
            let asked = Asked { runtime: Some(runtime), interaction: None };
            for reach in [no_shell, no_web] {
                assert_eq!(resolve(asked, open, OUTSIDE, reach).unwrap(), ran(AutoAcceptEdits, Free, Some(runtime), true), "{runtime:?} {reach:?}");
            }
            assert_eq!(resolve(asked, open, OUTSIDE, OPEN).unwrap(), ran(runtime, Free, Some(runtime), false), "{runtime:?}");
            let planned = Asked { runtime: Some(runtime), interaction: Some(Plan) };
            assert_eq!(resolve(planned, open, OUTSIDE, no_shell).unwrap(), ran(runtime, Plan, Some(runtime), false), "{runtime:?} in plan");
        }
        let edits = Asked { runtime: Some(AutoAcceptEdits), interaction: None };
        assert_eq!(resolve(edits, open, OUTSIDE, no_shell).unwrap(), ran(AutoAcceptEdits, Free, Some(AutoAcceptEdits), false));
        let asking = Runner { modes: DriverModes::Runtime(RuntimeModes::of(&[ApprovalRequired, Auto])), ..OUTSIDE };
        let auto = Asked { runtime: Some(Auto), interaction: None };
        assert_eq!(resolve(auto, open, asking, no_web).unwrap(), ran(ApprovalRequired, Free, Some(Auto), true));
        let full = Asked { runtime: Some(FullAccess), interaction: None };
        assert_eq!(resolve(full, open, BUILTIN, no_shell).unwrap(), ran(FullAccess, Free, Some(FullAccess), false));
    }

    /// The builtin acts unasked only at full access; an agent outside the
    /// daemon at auto too; neither in plan.
    #[test]
    fn an_agent_outside_the_daemon_acts_unasked_from_auto() {
        for runtime in RuntimeMode::ALL {
            let free = mode(runtime, InteractionMode::Default);
            assert_eq!(acts_unasked(BUILTIN.in_process, &free), runtime == RuntimeMode::FullAccess, "builtin at {runtime:?}");
            assert_eq!(acts_unasked(OUTSIDE.in_process, &free), runtime >= RuntimeMode::Auto, "outside at {runtime:?}");
            let planned = mode(runtime, InteractionMode::Plan);
            assert!(!acts_unasked(BUILTIN.in_process, &planned) && !acts_unasked(OUTSIDE.in_process, &planned), "{runtime:?} in plan");
        }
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
        let workspace = PathBuf::from("/ws");
        let guarded = workspace.join(".secrets");
        let roots = [workspace.clone()];
        let jail = Jail { roots: &roots, protects: &|path| path.starts_with(&guarded) };
        let inner = [Some(workspace.join("notes.md"))];
        let outer = [Some(PathBuf::from("/elsewhere.md"))];
        let secret = [Some(guarded.join("key"))];
        let unresolved = [None];
        assert!(!inside(&jail, &[]), "no paths at all");
        let all = Reach { write: true, shell: true, web: true };
        let modes = |interaction| [Required, Edits, Auto, Full].map(|runtime| mode(runtime, interaction));
        let decide = |kind, locations: &[Option<PathBuf>], reach| {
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
            assert_eq!(decide(kind, &[inner[0].clone(), None], all), ([Ask; 4], [Deny; 4]), "{kind:?} with an unresolved target");
            assert_eq!(decide(kind, &[None, secret[0].clone()], all), ([Deny; 4], [Deny; 4]), "{kind:?} with a protected target");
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
}
