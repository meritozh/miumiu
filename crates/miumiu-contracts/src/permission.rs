//! How far an attempt may act before it asks: its runtime mode, and whether it
//! only reads (its interaction mode).
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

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

/// What one call asks for: chat input, Work specs, delegate and graph agent
/// nodes. Each field left out takes the caller's default.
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
