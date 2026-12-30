//! Session decisions and shared domain types. Hosts supply I/O.
pub mod agents;
pub mod alignment;
pub mod brief;
pub mod budget;
pub mod capabilities;
pub mod decide;
pub mod effect;
pub mod entry;
pub mod extensions;
pub mod feature;
pub mod llm;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod permission;
pub mod profiles;
pub mod prompt;
pub mod render;
pub mod restart;
pub mod session;
pub mod tool;
pub mod workspace;

pub use agents::{
    is_option_choice, AgentOption, AgentOptionCategory, AgentOptionChoice, AgentOptionValue,
    MAX_CHOICES, MAX_OPTIONS, MAX_OPTION_ID, MAX_OPTION_TEXT,
};
pub use effect::EffectClass;
pub use feature::{
    FeatureId, FeatureProfile, FeatureProfileError, FeatureScopeId, FeatureSnapshot,
    ProfileFeature,
};
