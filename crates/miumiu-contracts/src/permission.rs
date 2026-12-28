pub use miumiu_core::permission::{EffectiveMode, InteractionMode, RuntimeMode, RuntimeModes};
use serde::{Deserialize, Serialize};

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

    #[test]
    fn a_mode_set_lists_its_members_in_order() {
        let set = RuntimeModes::of(&[RuntimeMode::FullAccess, RuntimeMode::ApprovalRequired]);
        assert!(set.contains(RuntimeMode::FullAccess) && !set.contains(RuntimeMode::Auto));
        let value = serde_json::to_value(set).unwrap();
        assert_eq!(value, json!(["approval-required", "full-access"]));
        assert_eq!(serde_json::from_value::<RuntimeModes>(value).unwrap(), set);
    }
}
