//! The lease spans all three phases. Only Ready owns a live composition.
use super::{convert, internal, invalid, setup, wire, Composition, Reply};
use crate::composition::reset::{self, StateLease};
use crate::llm::magpie::Upstream;
use miumiu_client::rpc::{CorePhase, Request, Response, RpcError};
use mmdb::store_format::StoreFormatError;
use plugin_config::{ConfigError, RuntimePaths};
use std::sync::Arc;

pub(super) enum Core {
    Recovery(String, Upstream),
    Setup(String, Upstream),
    Ready(Arc<Composition>),
}

impl Core {
    pub(super) async fn start(paths: &RuntimePaths, upstream: Upstream) -> anyhow::Result<Self> {
        paths.bootstrap_directories()?;
        if let Err(error) = reset::check_store_formats(paths) {
            return match error.downcast_ref::<StoreFormatError>() {
                Some(StoreFormatError::Invalid(_) | StoreFormatError::FormatMismatch { .. }) => {
                    Ok(Self::Recovery(
                        format!(
                            "State is incompatible with {}. Confirm reset to set it aside.",
                            reset::STORE_FORMAT_ID
                        ),
                        upstream,
                    ))
                }
                _ => Err(error),
            };
        }
        match setup::validate_runtime_configuration(paths) {
            Ok(()) => Ok(Self::Ready(Arc::new(
                Composition::start(paths, upstream).await?,
            ))),
            Err(error)
                if matches!(
                    error.downcast_ref(),
                    Some(ConfigError::UnknownFeature { .. })
                ) =>
            {
                Err(error)
            }
            Err(error) => Ok(Self::Setup(super::error::sanitize_error(&error), upstream)),
        }
    }

    pub(super) fn phase(&self) -> CorePhase {
        match self {
            Self::Recovery(reason, _) => CorePhase::Recovery {
                reason: reason.clone(),
            },
            Self::Setup(reason, _) => CorePhase::Setup {
                reason: reason.clone(),
            },
            Self::Ready(_) => CorePhase::Ready,
        }
    }

    /// Only the connection owner can transition the core. Never publish
    /// success before the new phase is usable on the same connection.
    pub(super) async fn configure(
        &mut self,
        paths: &RuntimePaths,
        lease: &StateLease<'_>,
        request: Request,
    ) -> Reply<Response> {
        match (&*self, request) {
            (Self::Recovery(_, upstream), Request::ResetState { confirm: true }) => {
                lease
                    .retire_state()
                    .map_err(|e| internal("retire state", &e))?;
                *self = Self::Setup("State reset".into(), upstream.clone());
                paths
                    .bootstrap_directories()
                    .map_err(|e| internal("bootstrap", &e))?;
                return Ok(Response::Phase(self.phase()));
            }
            (Self::Recovery(..), Request::ResetState { confirm: false }) => {
                return Err(RpcError::InvalidInput("reset requires confirmation".into()))
            }
            (Self::Setup(_, upstream), Request::ProbeMagpie(patch)) => {
                let config = setup::probe_config(paths, &patch).map_err(invalid)?;
                let report = tokio::time::timeout(
                    std::time::Duration::from_secs(7),
                    upstream.probe(&config),
                )
                .await
                .map_err(|_| RpcError::Unavailable("Magpie discovery timed out".into()))?;
                return Ok(Response::Gateway(super::control::gateway(report)));
            }
            (Self::Setup(..), Request::SetupStatus) => {
                let status = setup::build_control_status(paths, true);
                return Ok(Response::SetupStatus(convert::status(status)));
            }
            (Self::Setup(..), Request::ApplySetup(body)) => {
                setup::persist_valid_choices(paths, &body).map_err(invalid)?
            }
            (Self::Setup(..), Request::SkipSetup) => {
                // A reset preserves valid configuration, including existing routes.
                if setup::validate_runtime_configuration(paths).is_err() {
                    setup::persist_skip_setup(paths).map_err(invalid)?;
                }
            }
            _ => {
                return Err(RpcError::Unavailable(
                    "request unavailable in current core phase".into(),
                ))
            }
        }
        let Self::Setup(_, upstream) = self else {
            unreachable!()
        };
        let app = Composition::start(paths, upstream.clone())
            .await
            .map_err(|e| internal("start", &e))?;
        *self = Self::Ready(Arc::new(app));
        Ok(Response::Setup(wire::SetupResponse {
            saved: true,
            restart_required: false,
        }))
    }

    pub(super) async fn stopped(&self) {
        match self {
            Self::Ready(app) => app.cancellation().cancelled().await,
            _ => std::future::pending().await,
        }
    }

    pub(super) async fn shutdown(self) -> anyhow::Result<()> {
        if let Self::Ready(app) = self {
            let stopped = app.kernel().is_stopped();
            app.shutdown_shared().await?;
            anyhow::ensure!(!stopped, crate::kernel::Error::Stopped);
        }
        Ok(())
    }
}
