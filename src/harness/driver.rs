//! Host-side adapters share a lifecycle. External process protocols receive only
//! the bounded dispatch package, native locator and private checkout broker.
use super::{
    coordinator::TurnRequest,
    disclosure::Package,
    drivers::*,
    ledger::{AttemptKey, AttemptRecord},
    routing::HarnessRouter,
    AttemptCoordinator, Candidate, RoutingDecision,
};
use anyhow::Result;
use std::{collections::BTreeMap, path::Path, sync::Arc};

pub(super) struct Dispatch<'a, 'r> {
    pub request: &'a TurnRequest<'r>,
    pub decision: &'a RoutingDecision,
    pub key: &'a AttemptKey,
    pub package: Package,
    pub resume: Option<NativeBinding>,
}

#[async_trait::async_trait]
pub(super) trait HarnessDriver: Send + Sync {
    fn external(&self) -> Option<ExternalDriver> {
        None
    }
    async fn probe(
        &self,
        router: &HarnessRouter,
        workspace: Option<&Path>,
        work: bool,
        candidate: &mut Candidate,
    ) -> Result<()>;
    async fn start(
        &self,
        host: &AttemptCoordinator,
        dispatch: Dispatch<'_, '_>,
    ) -> Result<AttemptRecord>;
    async fn observe(
        &self,
        _state: &Path,
        _workspace: &Path,
        _locator: &NativeBinding,
        _stop: bool,
    ) -> ExternalObservation {
        ExternalObservation::Unknown
    }
}

pub(super) struct Builtin;
#[async_trait::async_trait]
impl HarnessDriver for Builtin {
    async fn probe(
        &self,
        router: &HarnessRouter,
        _: Option<&Path>,
        work: bool,
        candidate: &mut Candidate,
    ) -> Result<()> {
        if let Some(components) = router.components.get() {
            candidate.model = Some(components.model(
                candidate.profile.as_ref().and_then(|p| p.model.as_ref()),
                work,
            )?);
        }
        Ok(())
    }
    async fn start(
        &self,
        host: &AttemptCoordinator,
        dispatch: Dispatch<'_, '_>,
    ) -> Result<AttemptRecord> {
        host.native(dispatch.request, dispatch.decision, dispatch.key)
            .await
    }
}

#[async_trait::async_trait]
impl HarnessDriver for ExternalDriver {
    fn external(&self) -> Option<ExternalDriver> {
        Some(*self)
    }
    async fn probe(
        &self,
        router: &HarnessRouter,
        workspace: Option<&Path>,
        _: bool,
        candidate: &mut Candidate,
    ) -> Result<()> {
        let workspace = workspace.ok_or_else(|| anyhow::anyhow!("missing workspace grant"))?;
        let probe = (*self).probe(&router.state_root, workspace).await;
        candidate.version = probe.version;
        candidate.profile_rev = probe.profile_rev;
        candidate.checkout_revision = probe.checkout_rev;
        if !probe.available {
            anyhow::bail!(
                "{}",
                probe.reason.unwrap_or_else(|| "adapter unavailable".into())
            );
        }
        Ok(())
    }
    async fn start(
        &self,
        host: &AttemptCoordinator,
        dispatch: Dispatch<'_, '_>,
    ) -> Result<AttemptRecord> {
        host.external(
            dispatch.request,
            *self,
            dispatch.decision,
            dispatch.key,
            dispatch.package,
            dispatch.resume,
        )
        .await
    }
    async fn observe(
        &self,
        state: &Path,
        workspace: &Path,
        locator: &NativeBinding,
        stop: bool,
    ) -> ExternalObservation {
        (*self).observe(state, workspace, locator, stop).await
    }
}

/// The bundle owns the registry and the adapters for its entire daemon lifetime.
pub(super) struct DriverRegistry {
    pub builtin: Arc<dyn HarnessDriver>,
    pub external: BTreeMap<&'static str, Arc<dyn HarnessDriver>>,
}

impl DriverRegistry {
    pub fn local(disabled: &[String]) -> Self {
        let external = [
            ("codex", ExternalDriver::Codex),
            ("claude-code", ExternalDriver::ClaudeCode),
        ]
        .into_iter()
        .filter(|(id, _)| !disabled.iter().any(|d| d == id))
        .map(|(id, driver)| (id, Arc::new(driver) as Arc<dyn HarnessDriver>))
        .collect();
        Self {
            builtin: Arc::new(Builtin),
            external,
        }
    }
    pub fn get(&self, profile: &str) -> &dyn HarnessDriver {
        self.external.get(profile).unwrap_or(&self.builtin).as_ref()
    }
}
