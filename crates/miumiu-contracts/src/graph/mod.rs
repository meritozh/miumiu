pub mod executor;
pub mod model;
pub mod planner;
use serde_json::Value;
use std::fmt;
pub const MAX_GRAPH_NODES: usize = 128;
pub fn stable_hash(value: &Value) -> anyhow::Result<String> {
    let encoded = serde_json::to_vec(value)?;
    Ok(blake3::hash(&encoded).to_hex().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphValidationCode {
    Empty,
    Duplicate,
    MissingReference,
    InvalidPointer,
    InvalidLimit,
    LimitExceeded,
    InvalidTopology,
    Cycle,
    InvalidBinding,
    InvalidNodeKind,
    UnsafeRetry,
    InvalidRevision,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphValidationError {
    pub code: GraphValidationCode,
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphValidationErrors {
    pub errors: Vec<GraphValidationError>,
}

impl GraphValidationErrors {
    pub fn contains_code(&self, code: GraphValidationCode) -> bool {
        self.errors.iter().any(|error| error.code == code)
    }
}

impl fmt::Display for GraphValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, error) in self.errors.iter().enumerate() {
            if index > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{}: {}", error.path, error.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for GraphValidationErrors {}
