use super::{Error, Result};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// The kernel holds the only root drop guard. Neither an actor nor a
/// subscription can keep the daemon alive after its owner leaves.
#[derive(Clone, Default)]
pub(super) struct Supervisor {
    pub root: CancellationToken,
    pub tasks: TaskTracker,
}

impl Supervisor {
    pub fn session(&self) -> SessionTasks {
        SessionTasks {
            session: self.root.child_token(),
            turn: None,
        }
    }

    pub fn running(&self) -> Result<()> {
        if self.root.is_cancelled() {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.root.cancel();
        self.tasks.close();
        self.tasks.wait().await;
    }
}

/// Each turn receives its own branch. Releasing a turn also stops any
/// descendants left on that branch without affecting a queued follow-up.
pub(super) struct SessionTasks {
    session: CancellationToken,
    turn: Option<CancellationToken>,
}

impl SessionTasks {
    pub fn child(&self) -> Self {
        Self {
            session: self.token().child_token(),
            turn: None,
        }
    }

    pub fn begin_turn(&mut self) -> CancellationToken {
        let token = self.session.child_token();
        self.turn = Some(token.clone());
        token
    }

    pub fn token(&self) -> CancellationToken {
        self.turn.clone().expect("running turn")
    }

    pub fn end_turn(&mut self) {
        if let Some(token) = self.turn.take() {
            token.cancel();
        }
    }
}
