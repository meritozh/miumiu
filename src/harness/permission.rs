//! What an attempt may do without asking the owner. The builtin driver puts
//! `builtin_gate` before every effect of its tools; a plan attempt does not
//! even see a tool it may not run (`exposes`).
use crate::{
    runtime::execution::is_project_shell,
    tools::types::{ApprovalClass, ToolEffectContract},
};
use miumiu_contracts::permission::{EffectiveMode, InteractionMode, RuntimeMode};
use miumiu_core::EffectClass;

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
}
