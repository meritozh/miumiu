//! Prepare the host-controlled fields for both open and cold fork. A
//! transport supplies the selected project and agent, never prompt bytes.
use super::Composition;
use crate::kernel::OpenSession;
use anyhow::{ensure, Result};
use miumiu_core::llm::{ReasoningEffort, RouteConfig};
use miumiu_core::{
    agents::BUILTIN,
    permission::{Asked, DriverModes},
    profiles::{SessionMemory, KNOWLEDGE_MEMORY},
    session::{AgentRef, Model},
    workspace::ProjectRecord,
};
use std::path::Path;

#[derive(Clone, Copy, Default)]
pub enum SessionAgent<'a> {
    #[default]
    Builtin,
    Pinned {
        model: &'a str,
        reasoning_effort: Option<ReasoningEffort>,
    },
    External(&'a str),
}

#[derive(Default)]
pub struct SessionOptions<'a> {
    pub agent: SessionAgent<'a>,
    pub mode: Asked,
    pub memory: SessionMemory,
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
        let features = options.memory.features(&self.features)?;
        let profile = match options.agent {
            SessionAgent::External(id) => Some(id),
            _ => None,
        };
        let mode = self
            .kernel
            .modes()
            .resolve(profile, &features, options.mode)?;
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
                    agents_files: Vec::new(),
                    mode,
                    features,
                    model: Model {
                        id: format!("acp/{profile}"),
                        reasoning_effort: None,
                    },
                    system: String::new(),
                    disclose_memory: false,
                });
            }
            SessionAgent::Builtin => None,
            SessionAgent::Pinned {
                model,
                reasoning_effort,
            } => Some(RouteConfig {
                model: model.into(),
                reasoning_effort,
            }),
        };
        let (model, trusted) = self.router.session_binding(pinned.as_ref())?;
        let disclose_memory = trusted && features.contains_feature_id(KNOWLEDGE_MEMORY);
        let system = self.prompts.system(&features, &cwd, options.project);
        Ok(OpenSession {
            agent: AgentRef::Builtin {
                route: BUILTIN.into(),
            },
            project,
            cwd,
            agents_files: Vec::new(),
            mode,
            features,
            model,
            system,
            disclose_memory,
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

    pub fn candidates(&self) -> impl Iterator<Item = (&str, DriverModes)> {
        let policy = self.kernel.modes();
        std::iter::once((BUILTIN, policy.builtin)).chain(
            policy
                .external
                .iter()
                .map(|(id, modes)| (id.as_str(), *modes)),
        )
    }
}
