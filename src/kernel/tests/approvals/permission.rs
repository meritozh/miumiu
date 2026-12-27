//! Pure routing decisions at the host boundary, before Kernel::open.
use miumiu_core::{
    permission::{
        acts_unasked, resolve, Asked, Bound, DriverModes, EffectiveMode, InteractionMode, Reach,
        Runner,
        RuntimeMode::{self, *},
        RuntimeModes,
    },
    profiles::{standard_profile, standard_snapshot, WORKSPACE_READ, WORKSPACE_WRITE},
};

const BUILTIN: Runner = Runner {
    in_process: true,
    modes: DriverModes::Runtime(RuntimeModes::of(&[
        ApprovalRequired,
        AutoAcceptEdits,
        FullAccess,
    ])),
    profile_ceiling: None,
};
const EXTERNAL: Runner = Runner {
    in_process: false,
    modes: DriverModes::Runtime(RuntimeModes::of(&RuntimeMode::ALL)),
    profile_ceiling: None,
};

pub(super) fn builtin(asked: Asked) -> EffectiveMode {
    resolve(
        asked,
        Bound::ceiling(FullAccess),
        BUILTIN,
        Reach::of(&standard_snapshot()),
    )
    .unwrap()
}

#[test]
fn the_ceiling_lowers_a_default_and_refuses_a_wider_request() {
    let capped = |runtime| {
        resolve(
            Asked {
                runtime,
                interaction: None,
            },
            Bound::ceiling(AutoAcceptEdits),
            BUILTIN,
            Reach::of(&standard_snapshot()),
        )
    };
    assert_eq!(
        capped(None).unwrap(),
        EffectiveMode {
            runtime: AutoAcceptEdits,
            ..Default::default()
        }
    );
    let refused = capped(Some(FullAccess)).unwrap_err();
    assert_eq!(refused.asked.runtime, FullAccess);
    assert_eq!(
        refused.reason,
        "runtime mode full-access is above the bound auto-accept-edits"
    );
    assert_eq!(
        capped(Some(ApprovalRequired)).unwrap().runtime,
        ApprovalRequired
    );
}

#[test]
fn the_builtin_runs_auto_as_approval_required() {
    let mode = builtin(Asked {
        runtime: Some(Auto),
        interaction: None,
    });
    assert_eq!(
        mode,
        EffectiveMode {
            runtime: ApprovalRequired,
            requested: Some(Auto),
            fallback: true,
            interaction: InteractionMode::Default
        }
    );
    assert!(!acts_unasked(BUILTIN.in_process, &mode));
}

#[test]
fn routing_holds_an_agent_outside_the_daemon_to_what_the_call_reaches() {
    let mut minimal = standard_profile();
    minimal
        .features
        .retain(|feature| matches!(feature.feature.as_str(), WORKSPACE_READ | WORKSPACE_WRITE));
    let ask = Asked {
        runtime: Some(Auto),
        interaction: None,
    };
    for (features, runtime, fallback) in [
        (standard_snapshot(), Auto, false),
        (minimal.snapshot().unwrap(), AutoAcceptEdits, true),
    ] {
        let mode = resolve(
            ask,
            Bound::ceiling(FullAccess),
            EXTERNAL,
            Reach::of(&features),
        )
        .unwrap();
        assert_eq!(
            mode,
            EffectiveMode {
                runtime,
                requested: Some(Auto),
                fallback,
                interaction: InteractionMode::Default
            }
        );
    }
}

#[test]
fn an_agent_outside_the_daemon_runs_a_narrower_checkout_only_below_auto() {
    // The host uses this predicate to exclude unconfined commands on a subcheckout.
    for (runtime, unasked) in [
        (ApprovalRequired, false),
        (AutoAcceptEdits, false),
        (Auto, true),
        (FullAccess, true),
    ] {
        for interaction in [InteractionMode::Default, InteractionMode::Plan] {
            let asked = Asked {
                runtime: Some(runtime),
                interaction: Some(interaction),
            };
            let mode = resolve(
                asked,
                Bound::ceiling(FullAccess),
                EXTERNAL,
                Reach::of(&standard_snapshot()),
            )
            .unwrap();
            assert_eq!(mode.runtime, runtime);
            assert_eq!(
                acts_unasked(EXTERNAL.in_process, &mode),
                unasked && interaction != InteractionMode::Plan
            );
        }
    }
}
