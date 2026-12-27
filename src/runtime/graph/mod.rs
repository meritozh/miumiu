mod binding;

pub const MAX_NODE_INPUT_BYTES: usize = 256 * 1024;

pub use miumiu_contracts::graph::{executor, model};

pub mod frontier;
pub mod journal;
pub mod validator;

pub use executor::{GraphNodeExecutor, NodeExecutionFailure, NodeExecutionOutput};
pub use journal::GraphStore;
pub use model::{GraphDefinition, GraphRun, GraphRunStatus};
