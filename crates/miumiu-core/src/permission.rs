//! How far an attempt may act before it asks: its runtime mode, and whether it
//! only reads (its interaction mode).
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
