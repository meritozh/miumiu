//! A leased, non-serializable authority for one admitted root human message.
use super::{ContextCoordinator, ContextTurn};
use crate::features::FeatureScopeId;
use crate::runtime::chat_requests::HumanInputReceipt;
use crate::runtime::run::RunContext;
use mmdb::context::RecordPin;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Weak,
};

pub(crate) struct HumanTurnLease;

#[derive(Clone)]
pub(crate) struct UserTurnHandle {
    lifetime: Weak<HumanTurnLease>,
    aborted: Arc<AtomicBool>,
    coordinator: Weak<ContextCoordinator>,
    scope: FeatureScopeId,
    features: crate::features::FeatureSnapshot,
    run: RunContext,
    message_id: String,
    original: RecordPin,
    text: Arc<str>,
    epoch: u64,
    dialogue_revision: u64,
    presentation_boundary: u64,
}

impl std::fmt::Debug for UserTurnHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserTurnHandle")
            .field("message_id", &self.message_id)
            .field("run_id", &self.run.run_id)
            .finish_non_exhaustive()
    }
}

impl ContextTurn {
    pub(crate) fn authorize_user(
        &self,
        receipt: &HumanInputReceipt,
        scope: FeatureScopeId,
        aborted: Arc<AtomicBool>,
        features: crate::features::FeatureSnapshot,
    ) -> anyhow::Result<Arc<HumanTurnLease>> {
        receipt.validate(&self.coordinator.state, &self.run)?;
        anyhow::ensure!(
            self.run.feature_digest == features.digest,
            "chat feature grant changed after admission"
        );
        let lifetime = Arc::new(HumanTurnLease);
        let handle = UserTurnHandle {
            lifetime: Arc::downgrade(&lifetime),
            aborted,
            coordinator: Arc::downgrade(&self.coordinator),
            scope,
            features,
            run: self.run.clone(),
            message_id: receipt.message_id().into(),
            original: self.user.pin.clone(),
            text: crate::llm::types::content_parts_text(&self.user_parts).into(),
            epoch: self.window_epoch.load(Ordering::SeqCst),
            dialogue_revision: self.coordinator.dialogue_revision(&self.run.thread_id)?,
            presentation_boundary: self.user.history_sequence.unwrap_or(0).saturating_sub(1),
        };
        self.user_turn
            .set(handle)
            .map_err(|_| anyhow::anyhow!("human input is already bound"))?;
        Ok(lifetime)
    }

    pub(crate) fn user_turn(&self) -> Option<&UserTurnHandle> {
        self.user_turn.get()
    }
}

impl UserTurnHandle {
    pub(crate) fn is_live(&self) -> bool {
        self.lifetime.strong_count() > 0 && !self.aborted.load(Ordering::SeqCst)
    }

    pub(crate) async fn validate(
        &self,
        scope: FeatureScopeId,
        run: Option<&RunContext>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(self.is_live(), "human turn ended or was cancelled");
        let run = run.ok_or_else(|| anyhow::anyhow!("human turn needs its root Run"))?;
        anyhow::ensure!(
            scope == self.scope
                && run.run_id == self.run.run_id
                && run.thread_id == self.run.thread_id
                && run.feature_digest == self.run.feature_digest
                && run.kind == crate::runtime::run::RunKind::Chat
                && run.parent_run_id.is_none()
                && run.work.is_none(),
            "human turn scope mismatch"
        );
        let coordinator = self
            .coordinator
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("context closed"))?;
        anyhow::ensure!(
            coordinator.availability_epoch().await? == self.epoch,
            "human context changed"
        );
        anyhow::ensure!(
            coordinator.dialogue_revision(&self.run.thread_id)? == self.dialogue_revision,
            "conversation was cleared or undone"
        );
        coordinator
            .read_payload(self.original.clone(), 0, 4)
            .await?;
        anyhow::ensure!(self.is_live(), "human turn ended or was cancelled");
        Ok(())
    }

    pub(crate) fn scope(&self) -> FeatureScopeId {
        self.scope
    }
    pub(crate) fn features(&self) -> &crate::features::FeatureSnapshot {
        &self.features
    }
    pub(crate) fn session_id(&self) -> &str {
        &self.run.thread_id
    }
    pub(crate) fn message_id(&self) -> &str {
        &self.message_id
    }
    pub(crate) fn run(&self) -> &RunContext {
        &self.run
    }
    pub(crate) fn original(&self) -> &RecordPin {
        &self.original
    }
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
    pub(crate) fn dialogue_revision(&self) -> u64 {
        self.dialogue_revision
    }
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
    pub(crate) fn presentation_boundary(&self) -> u64 {
        self.presentation_boundary
    }
}
