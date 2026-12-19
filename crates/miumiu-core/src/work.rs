//! Stable work identities shared by execution runtimes. Business state belongs
//! to the work module, not to the execution binding.

use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use uuid::Uuid;

macro_rules! identity {
    ($name:ident) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl FromStr for $name {
            type Err = uuid::Error;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                value.parse().map(Self)
            }
        }
    };
}

identity!(WorkId);
identity!(AssignmentId);

/// Durable ownership, never an execution permit. After restart the owning
/// runtime must validate this binding and issue new process-local authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkBinding {
    pub work_id: WorkId,
    pub cycle_no: u64,
    pub assignment_id: AssignmentId,
    pub assignment_generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkOrchestration {
    Graph,
    Delegate,
}
impl WorkOrchestration {
    pub fn feature(self) -> &'static str {
        match self {
            Self::Graph => crate::profiles::ORCHESTRATION_WORK_GRAPH,
            Self::Delegate => crate::profiles::ORCHESTRATION_DELEGATE,
        }
    }
}
