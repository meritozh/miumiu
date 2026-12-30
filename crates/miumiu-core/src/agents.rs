//! Agent profile names, execution capabilities and native session bindings.
use crate::permission::DriverModes;
use serde::{Deserialize, Serialize};

pub const BUILTIN: &str = "builtin";

/// Byte limits for opaque option ids and text supplied by an external agent.
pub const MAX_OPTION_ID: usize = 128;
pub const MAX_OPTION_TEXT: usize = 256;
pub const MAX_OPTIONS: usize = 32;
pub const MAX_CHOICES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentOptionValue {
    Choice(String),
    Toggle(bool),
}

/// Session mode is governed separately by MiuMiu's permission policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentOptionCategory {
    Model,
    ThoughtLevel,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentOptionChoice {
    pub value: String,
    pub name: String,
}

/// What the agent confirmed for one accepted prompt, including its alternatives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentOption {
    pub id: String,
    pub name: String,
    pub category: AgentOptionCategory,
    pub value: AgentOptionValue,
    pub choices: Vec<AgentOptionChoice>,
}

/// Only the agent can say whether it still offers a particular choice.
pub fn is_option_choice(id: &str, value: Option<&AgentOptionValue>) -> bool {
    let valid =
        |s: &str, limit| s.len() <= limit && !s.trim().is_empty() && !s.contains(char::is_control);
    valid(id, MAX_OPTION_ID)
        && match value {
            Some(AgentOptionValue::Choice(choice)) => valid(choice, MAX_OPTION_TEXT),
            Some(AgentOptionValue::Toggle(_)) | None => true,
        }
}

/// All harness and profile ids contain 1 to 64 lowercase ASCII letters,
/// digits or '-'.
pub fn is_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Capabilities used to authorize an external agent and resume its thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverTraits {
    /// Can continue the native thread the session's last attempt left.
    pub resumes_native_thread: bool,
    /// The modes it runs attempts at.
    pub modes: DriverModes,
    /// Runs commands it trusts without asking at every mode but plan, so it
    /// runs only for a call whose features grant `process/shell` (Codex).
    #[serde(default)]
    pub needs_shell: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct NativeBinding {
    pub native_thread_id: String,
    pub turn_id: String,
    pub profile_rev: String,
    pub storage_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::{RuntimeMode, RuntimeModes};
    use serde_json::json;

    /// A harness id is 1 to 64 lowercase letters, digits or '-'; the
    /// built-in drivers' ids take that form too.
    #[test]
    fn a_harness_id_is_lowercase_letters_digits_and_dashes() {
        for id in [BUILTIN, "codex", "claude", "agy", "my-2nd-agent", &"a".repeat(64)] {
            assert!(is_profile_id(id), "{id}");
        }
        for id in ["", "Codex", "my_agent", "my agent", "agent/1", "ägent", &"a".repeat(65)] {
            assert!(!is_profile_id(id), "{id}");
        }
    }

    #[test]
    fn agent_option_values_are_externally_tagged() {
        for (value, json) in [
            (
                AgentOptionValue::Choice("high".into()),
                json!({"choice": "high"}),
            ),
            (AgentOptionValue::Toggle(false), json!({"toggle": false})),
        ] {
            assert_eq!(serde_json::to_value(&value).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<AgentOptionValue>(json).unwrap(),
                value
            );
        }
        assert_eq!(
            serde_json::to_value(AgentOptionCategory::ThoughtLevel).unwrap(),
            json!("thoughtLevel")
        );
    }

    #[test]
    fn driver_modes_keep_their_wire_shape() {
        assert_eq!(serde_json::to_value(DriverModes::PlanOnly).unwrap(), json!("plan_only"));
        let runtime = DriverModes::Runtime(RuntimeModes::of(&[RuntimeMode::FullAccess, RuntimeMode::ApprovalRequired]));
        assert_eq!(serde_json::to_value(runtime).unwrap(), json!({"runtime": ["approval-required", "full-access"]}));
        assert_eq!(serde_json::from_value::<DriverModes>(json!({"runtime": ["full-access", "approval-required"]})).unwrap(), runtime);
    }
}
