//! Prepare the host-controlled fields for both open and cold fork. A
//! transport supplies the selected project and agent, never prompt bytes.
use super::Composition;
use crate::{kernel::OpenSession, llm::types::ProviderId, memory::owner_card};
use anyhow::{ensure, Context, Result};
use miumiu_contracts::{harness::BUILTIN, session::ProjectRecord};
use miumiu_core::{
    permission::{
        resolve, Asked, Bound, DriverModes, EffectiveMode, Reach, Runner, RuntimeMode, RuntimeModes,
    },
    profiles::KNOWLEDGE_MEMORY,
    session::{AgentRef, Model},
};
use std::path::Path;

#[derive(Clone, Copy, Default)]
pub enum SessionAgent<'a> {
    #[default]
    Builtin,
    Pinned {
        provider: ProviderId,
        model: &'a str,
    },
    External(&'a str),
}

#[derive(Default)]
pub struct SessionOptions<'a> {
    pub agent: SessionAgent<'a>,
    pub mode: Asked,
    pub project: Option<&'a ProjectRecord>,
    pub workspace: Option<&'a Path>,
}

impl Composition {
    pub async fn prepare_session(&self, options: SessionOptions<'_>) -> Result<OpenSession> {
        ensure!(!self.stop.is_cancelled(), "composition is stopping");
        let cwd = self.session_workspace(
            options
                .workspace
                .or_else(|| options.project?.workspace_root.as_deref().map(Path::new)),
        )?;
        let features = self.features.clone();
        let mode = self.requested_mode(options.agent, options.mode)?;
        let project = options.project.map(|p| p.id.clone());
        let pinned = match options.agent {
            SessionAgent::External(profile) => {
                // ACP owns model selection. No builtin route, system, tool
                // definitions or personal memory enters its disclosure.
                return Ok(OpenSession {
                    agent: AgentRef::External {
                        profile: profile.into(),
                    },
                    project,
                    cwd,
                    mode,
                    features,
                    model: Model {
                        id: format!("acp/{profile}"),
                        reasoning_effort: None,
                    },
                    system: String::new(),
                    owner_card: None,
                });
            }
            SessionAgent::Builtin => None,
            SessionAgent::Pinned { provider, model } => Some((provider, model)),
        };
        let (model, trusted) = self.router.session_binding(pinned)?;
        let card = if trusted && features.contains_feature_id(KNOWLEDGE_MEMORY) {
            owner_card(&self.kernel.owner_statements().await?)
        } else {
            None
        };
        let system = self.prompts.system(&features, &cwd, options.project);
        Ok(OpenSession {
            agent: AgentRef::Builtin {
                route: BUILTIN.into(),
            },
            project,
            cwd,
            mode,
            features,
            model,
            system,
            owner_card: card,
        })
    }

    pub fn session_workspace(&self, path: Option<&Path>) -> Result<std::path::PathBuf> {
        let cwd = path.unwrap_or_else(|| self.workspace()).canonicalize()?;
        ensure!(
            cwd.is_dir() && cwd.parent().is_some() && !self.sandbox.protects(&cwd),
            "workspace is unavailable or protected"
        );
        Ok(cwd)
    }

    pub fn requested_mode(&self, agent: SessionAgent<'_>, asked: Asked) -> Result<EffectiveMode> {
        resolve(
            asked,
            Bound::ceiling(self.config.max_runtime_mode),
            self.runner(agent)?,
            Reach::of(&self.features),
        )
        .map_err(|refused| anyhow::anyhow!(refused.reason))
    }

    pub fn candidates(&self) -> impl Iterator<Item = (&str, DriverModes)> {
        let builtin = self
            .runner(SessionAgent::Builtin)
            .expect("builtin mode table");
        std::iter::once((BUILTIN, builtin.modes)).chain(
            self.external_modes
                .iter()
                .map(|(id, modes)| (id.as_str(), *modes)),
        )
    }

    fn runner(&self, agent: SessionAgent<'_>) -> Result<Runner> {
        let (in_process, modes) = match agent {
            SessionAgent::External(id) => (
                false,
                *self
                    .external_modes
                    .get(id)
                    .context("unknown or unauthorized external agent")?,
            ),
            // The builtin has no autonomous reviewer.
            _ => (
                true,
                DriverModes::Runtime(RuntimeModes::of(&[
                    RuntimeMode::ApprovalRequired,
                    RuntimeMode::AutoAcceptEdits,
                    RuntimeMode::FullAccess,
                ])),
            ),
        };
        Ok(Runner {
            in_process,
            modes,
            profile_ceiling: None,
        })
    }
}
