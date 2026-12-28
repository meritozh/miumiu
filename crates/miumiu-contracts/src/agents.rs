//! Agent profile names, execution capabilities and native session bindings.
pub use miumiu_core::permission::DriverModes;
use serde::{Deserialize, Serialize};

pub const BUILTIN: &str = "builtin";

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
    fn driver_modes_keep_their_wire_shape() {
        assert_eq!(serde_json::to_value(DriverModes::PlanOnly).unwrap(), json!("plan_only"));
        let runtime = DriverModes::Runtime(RuntimeModes::of(&[RuntimeMode::FullAccess, RuntimeMode::ApprovalRequired]));
        assert_eq!(serde_json::to_value(runtime).unwrap(), json!({"runtime": ["approval-required", "full-access"]}));
        assert_eq!(serde_json::from_value::<DriverModes>(json!({"runtime": ["full-access", "approval-required"]})).unwrap(), runtime);
    }
}
