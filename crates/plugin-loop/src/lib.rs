use miumiu_contracts::agent_loop::{AgentLoop, LoopTurn, TurnPhase, AGENT_LOOP};
use nucleus_core::{Context, Plugin};
use std::sync::Arc;

pub struct BuiltinLoop;
#[async_trait::async_trait]
impl AgentLoop for BuiltinLoop {
    async fn run(&self, turn: &mut dyn LoopTurn) -> anyhow::Result<()> {
        loop {
            match turn.phase() {
                TurnPhase::Model { steps_in_window } => {
                    turn.request_model(steps_in_window >= 32).await?
                }
                TurnPhase::Tools { .. } => turn.execute_tools().await?,
                TurnPhase::Finished => return Ok(()),
                TurnPhase::Failed => anyhow::bail!("cannot resume a failed turn"),
            }
        }
    }
}

pub struct LoopPlugin(pub Arc<dyn AgentLoop>);
#[async_trait::async_trait]
impl Plugin for LoopPlugin {
    fn name(&self) -> &str {
        "miumiu.agent-loop"
    }
    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(AGENT_LOOP, self.0.clone()).await
    }
}
