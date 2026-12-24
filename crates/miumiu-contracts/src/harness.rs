//! Harness selection, driver traits and versioned profile descriptions.
use crate::{
    llm::RouteConfig,
    permission::{EffectiveMode, InteractionMode, RuntimeMode, RuntimeModes},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelBinding {
    pub provider: String,
    pub model: String,
}

impl ModelBinding {
    pub fn route(&self) -> RouteConfig {
        RouteConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            fallback: None,
            reasoning_effort: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessProfile {
    pub id: String,
    pub revision: u64,
    /// The most this profile runs at; none caps nothing.
    #[serde(default)]
    pub runtime_mode: Option<RuntimeMode>,
    /// `Plan` keeps every attempt of this profile to reads.
    #[serde(default)]
    pub interaction_mode: InteractionMode,
    #[serde(default)]
    pub model: Option<ModelBinding>,
    /// None inherits the current authorized tools. An explicit empty set grants none.
    #[serde(default)]
    pub tools: Option<BTreeSet<String>>,
    #[serde(default)]
    pub model_call_limit: Option<std::num::NonZeroUsize>,
    #[serde(default)]
    pub token_limit: Option<std::num::NonZeroU64>,
}

pub const BUILTIN: &str = "builtin";

/// The reason a routing decision gives when the harness a call fixed is
/// neither a saved profile nor an enabled driver.
pub const UNKNOWN_PROFILE: &str = "unknown_profile";

/// The reason a candidate gives when it cannot run the mode the call asked
/// for: one above the call's bound (its parent's mode or
/// `maxRuntimeMode`), or one its driver runs neither as asked nor as
/// approval-required. A decision that ran nothing gives it when every
/// candidate did.
pub const MODE_REFUSED: &str = "mode_refused";

/// Whether `id` takes the form every harness id takes, a saved profile's,
/// an `acpAgents` entry's and a built-in driver's alike: 1 to 64 lowercase
/// ASCII letters, digits or '-'.
pub fn is_profile_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HarnessSelection {
    pub fixed: Option<String>,
    pub preference: Option<String>,
    /// The runtime mode the turn asks for; none takes the default.
    pub runtime_mode: Option<RuntimeMode>,
    /// The interaction mode the turn asks for; none takes the default.
    pub interaction_mode: Option<InteractionMode>,
    pub disclose_history: bool,
    /// Let an external agent see the owner's standing orders. Personal
    /// memories are never disclosed to one.
    pub disclose_standing_orders: bool,
    pub workspace: Option<PathBuf>,
}

impl HarnessSelection {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// Whether the turn asks to only read.
    pub fn asks_plan(&self) -> bool {
        self.interaction_mode == Some(InteractionMode::Plan)
    }

    /// What `call` asks for, as routing reads it: its harness is the
    /// profile the call is fixed on; it discloses nothing beyond its task.
    pub fn from_call(call: &crate::permission::CallSelection) -> Self {
        Self {
            fixed: call.harness.clone(),
            runtime_mode: call.runtime_mode,
            interaction_mode: call.interaction_mode,
            workspace: call.workspace.clone(),
            ..Self::default()
        }
    }
}

/// A session's own harness settings; a topic follows its session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionHarness {
    /// The profile automatic routing prefers for the session.
    pub preference: Option<String>,
    pub runtime_mode: Option<RuntimeMode>,
    pub interaction_mode: Option<InteractionMode>,
}

/// A change to a session's harness settings (`POST /v1/sessions/{id}/harness`):
/// each setting it names takes the given value, `null` clears it, and one it
/// leaves out stays.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionHarnessUpdate {
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "crate::daemon::deserialize_double_option")]
    pub preference: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "crate::daemon::deserialize_double_option")]
    pub runtime_mode: Option<Option<RuntimeMode>>,
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "crate::daemon::deserialize_double_option")]
    pub interaction_mode: Option<Option<InteractionMode>>,
}

impl SessionHarnessUpdate {
    /// `settings` with this change made.
    pub fn apply(self, mut settings: SessionHarness) -> SessionHarness {
        if let Some(preference) = self.preference {
            settings.preference = preference;
        }
        if let Some(runtime_mode) = self.runtime_mode {
            settings.runtime_mode = runtime_mode;
        }
        if let Some(interaction_mode) = self.interaction_mode {
            settings.interaction_mode = interaction_mode;
        }
        settings
    }
}

/// What a driver is, as far as routing, dispatch and recovery depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverTraits {
    /// Runs inside the daemon and writes the turn's history as it goes. An
    /// attempt it failed while still dispatching had no effect; a restart
    /// leaves nothing of it running.
    pub in_process: bool,
    /// Can tell after a restart what became of an attempt it accepted.
    pub observable: bool,
    /// Every model call it makes passes the daemon's meter, so it can keep a
    /// hard token or call budget.
    pub meters_model_calls: bool,
    /// What it is given of the turn.
    pub input: DriverInputKind,
    /// What it needs of the turn's workspace.
    pub workspace: WorkspaceNeed,
    /// Can continue the native thread the session's last attempt left.
    pub resumes_native_thread: bool,
    /// The modes it runs attempts at.
    pub modes: DriverModes,
    /// Runs commands it trusts without asking at every mode but plan, so it
    /// runs only for a call whose features grant `process/shell` (Codex).
    #[serde(default)]
    pub needs_shell: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverInputKind {
    /// The session itself: its history, the host's tools and the caller's
    /// prefixes.
    SessionWindow,
    /// Only a package of text the host disclosed, under the sources that
    /// authorize it.
    DisclosedText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceNeed {
    /// Runs with or without one.
    Optional,
    /// Only reads a fixed Git commit of an explicit workspace, so it never
    /// writes.
    PinnedCheckout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverModes {
    /// Only reads: every attempt it runs is in plan.
    PlanOnly,
    /// Runs attempts in either interaction mode, at these runtime modes.
    Runtime(RuntimeModes),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    /// The driver that runs this profile: the driver of that id, or the
    /// builtin for a custom profile.
    pub driver: String,
    pub traits: DriverTraits,
    /// The mode an attempt on this candidate runs at: what the turn asked,
    /// within the profile's ceilings.
    pub mode: EffectiveMode,
    #[serde(default)]
    pub checkout_revision: Option<String>,
    #[serde(default)]
    pub model: Option<ModelBinding>,
    #[serde(default)]
    pub profile: Option<HarnessProfile>,
    pub profile_id: String,
    pub version: String,
    pub profile_rev: String,
    pub available: bool,
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub probed_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub policy_version: u32,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub advice: Option<serde_json::Value>,
    pub selected: Option<String>,
    pub reason: String,
    pub candidates: Vec<Candidate>,
    pub workspace: Option<PathBuf>,
    pub profile_rev: Option<String>,
}

/// One attempt of a run, at the fence it was dispatched at.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttemptKey {
    pub run_id: String,
    pub attempt_id: String,
    pub fence: u64,
}

/// The child session and run of an agent call: the call `call_key` (a tool
/// call's id, say) of the run `parent_run`. Both ids follow from that pair
/// alone, so the parent records them before the call starts, and the same
/// call made again finds the same child.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChildCall {
    pub session: String,
    pub run: String,
}

impl ChildCall {
    pub fn of(parent_run: &str, call_key: &str) -> Self {
        let id = |prefix: &str| {
            let digest = blake3::hash(&serde_json::to_vec(&(prefix, parent_run, call_key)).expect("strings serialize"));
            format!("{prefix}-{}", &digest.to_hex()[..32])
        };
        Self { session: id("child"), run: id("child-run") }
    }
}

/// What the owner attests became of an attempt that waits for reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileOutcome {
    /// It finished: its answer stands.
    Settled,
    Failed,
    Cancelled,
}

/// The owner's account of an attempt that waits for reconciliation
/// (`POST /v1/harness/attempts/reconcile`): what became of it, and how they
/// know. The daemon records it with the owner as its actor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileRequest {
    pub key: AttemptKey,
    pub outcome: ReconcileOutcome,
    pub evidence: String,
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
    use serde_json::json;

    /// A turn and a profile name their modes; the flags the modes replaced
    /// are refused.
    #[test]
    fn selections_and_profiles_name_modes_and_refuse_the_old_flags() {
        let selection: HarnessSelection =
            serde_json::from_value(json!({"runtime_mode": "approval-required", "interaction_mode": "plan"})).unwrap();
        assert_eq!(
            (selection.runtime_mode, selection.interaction_mode, selection.asks_plan()),
            (Some(RuntimeMode::ApprovalRequired), Some(InteractionMode::Plan), true)
        );
        for old in ["read_only", "approve_writes"] {
            assert!(serde_json::from_value::<HarnessSelection>(json!({old: true})).is_err(), "{old}");
            assert!(serde_json::from_value::<HarnessProfile>(json!({"id": "p", "revision": 0, old: true})).is_err(), "{old}");
        }
        let profile: HarnessProfile = serde_json::from_value(json!({"id": "p", "revision": 0})).unwrap();
        assert_eq!((profile.runtime_mode, profile.interaction_mode), (None, InteractionMode::Default));
    }

    /// An update replaces what it names, clears what it names as null and
    /// keeps the rest; it refuses a setting it does not know.
    #[test]
    fn a_session_update_changes_only_what_it_names() {
        let settings = SessionHarness {
            preference: Some("codex".into()),
            runtime_mode: Some(RuntimeMode::FullAccess),
            interaction_mode: Some(InteractionMode::Plan),
        };
        let update: SessionHarnessUpdate =
            serde_json::from_value(json!({"runtime_mode": "approval-required", "interaction_mode": null})).unwrap();
        assert_eq!(serde_json::to_value(&update).unwrap(), json!({"runtime_mode": "approval-required", "interaction_mode": null}));
        assert_eq!(
            update.apply(settings.clone()),
            SessionHarness { runtime_mode: Some(RuntimeMode::ApprovalRequired), interaction_mode: None, ..settings.clone() }
        );
        let nothing: SessionHarnessUpdate = serde_json::from_value(json!({})).unwrap();
        assert_eq!(nothing.apply(settings.clone()), settings);
        assert!(serde_json::from_value::<SessionHarnessUpdate>(json!({"profile": "codex"})).is_err());
    }

    /// A harness id is 1 to 64 lowercase letters, digits or '-'; the
    /// built-in drivers' ids take that form too.
    #[test]
    fn a_harness_id_is_lowercase_letters_digits_and_dashes() {
        for id in [BUILTIN, "codex", "claude-code", "agy", "my-2nd-agent", &"a".repeat(64)] {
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

    /// A child call's ids follow from its parent run and key alone: the same
    /// pair names the same child, another key or another parent another one,
    /// and the session and run of one call never share an id.
    #[test]
    fn a_child_call_is_named_by_its_parent_run_and_key() {
        let child = ChildCall::of("run-1", "call-1");
        assert_eq!(child, ChildCall::of("run-1", "call-1"));
        assert_ne!(child, ChildCall::of("run-1", "call-2"));
        assert_ne!(child, ChildCall::of("run-2", "call-1"));
        // The pair is encoded whole, so its parts cannot trade characters.
        assert_ne!(ChildCall::of("run-1c", "all-1"), ChildCall::of("run-1", "call-1"));
        assert!(child.session.starts_with("child-") && child.run.starts_with("child-run-"));
        assert_ne!(child.session.trim_start_matches("child-"), child.run.trim_start_matches("child-run-"));
    }

    /// A reconciliation names the attempt, one of three terminal outcomes and
    /// the owner's evidence; it takes no actor, which the daemon sets.
    #[test]
    fn a_reconciliation_names_its_attempt_outcome_and_evidence() {
        let wire = json!({
            "key": {"run_id": "run-1", "attempt_id": "a-1", "fence": 2},
            "outcome": "cancelled", "evidence": "I stopped it in the terminal"
        });
        let request: ReconcileRequest = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(request.outcome, ReconcileOutcome::Cancelled);
        assert_eq!(serde_json::to_value(&request).unwrap(), wire);
        let mut with_actor = wire.clone();
        with_actor["actor"] = json!("someone");
        assert!(serde_json::from_value::<ReconcileRequest>(with_actor).is_err());
        let mut running = wire;
        running["outcome"] = json!("running");
        assert!(serde_json::from_value::<ReconcileRequest>(running).is_err());
    }
}
