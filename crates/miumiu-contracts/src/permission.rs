//! How far an attempt may act before it asks: its runtime mode, and whether it
//! only reads (its interaction mode).
use std::path::PathBuf;

pub use miumiu_core::permission::{EffectiveMode, InteractionMode, RuntimeMode, RuntimeModes};
use serde::{Deserialize, Serialize};

/// Chat and delegate selections inherit the caller's defaults for omitted fields.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CallSelection {
    /// The harness profile to run it on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_mode: Option<RuntimeMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interaction_mode: Option<InteractionMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
}

impl CallSelection {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// The owner's answer to an approval request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Accept,
    /// Accept, and accept the same request again for the rest of the session.
    AcceptForSession,
    Decline,
    /// Decline, and stop the attempt that asked.
    Cancel,
}

/// What an approval request is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestKind {
    Command,
    FileChange,
    Permission,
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

    /// A selection names only what it asks for, in camelCase; a key it does
    /// not know is an error, not a default.
    #[test]
    fn a_call_selection_keeps_only_what_it_asks_for() {
        assert_eq!(serde_json::to_value(CallSelection::default()).unwrap(), json!({}));
        let asked = json!({"harness": "codex", "runtimeMode": "approval-required", "interactionMode": "plan", "workspace": "/w"});
        let selection: CallSelection = serde_json::from_value(asked.clone()).unwrap();
        assert_eq!(selection.interaction_mode, Some(InteractionMode::Plan));
        assert!(!selection.is_default());
        assert_eq!(serde_json::to_value(&selection).unwrap(), asked);
        assert!(serde_json::from_value::<CallSelection>(json!({"runtime_mode": "auto"})).is_err());
    }

    #[test]
    fn a_mode_set_lists_its_members_in_order() {
        let set = RuntimeModes::of(&[RuntimeMode::FullAccess, RuntimeMode::ApprovalRequired]);
        assert!(set.contains(RuntimeMode::FullAccess) && !set.contains(RuntimeMode::Auto));
        let value = serde_json::to_value(set).unwrap();
        assert_eq!(value, json!(["approval-required", "full-access"]));
        assert_eq!(serde_json::from_value::<RuntimeModes>(value).unwrap(), set);
    }
}
