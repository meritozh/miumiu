//! A loop drives one live turn by advancing its host-authorized model and tool boundaries.
//! Calls are sequential. An error terminates this turn. A successful driver must reach Finished.
use async_trait::async_trait;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum TurnPhase {
    Model { steps_in_window: usize },
    Tools { pending: usize },
    Finished,
    Failed,
}

#[async_trait]
pub trait LoopTurn: Send {
    fn phase(&self) -> TurnPhase;
    /// Starts one admitted model step, optionally checkpointing the window first.
    async fn request_model(&mut self, checkpoint: bool) -> anyhow::Result<()>;
    /// Executes only the batch frozen for this response, under its original authority.
    async fn execute_tools(&mut self) -> anyhow::Result<()>;
}

#[async_trait]
pub trait AgentLoop: Send + Sync {
    async fn run(&self, turn: &mut dyn LoopTurn) -> anyhow::Result<()>;
}

pub const AGENT_LOOP: nucleus_core::ServiceKey<dyn AgentLoop> =
    nucleus_core::ServiceKey::new("miumiu/agent-loop");
