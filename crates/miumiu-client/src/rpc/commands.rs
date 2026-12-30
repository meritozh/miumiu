//! Typed command projections. Each invocation issues one RPC attempt.
use super::{convert, projection as view, Reply, Request, Response, RpcClient, RpcError};
use crate::*;
use uuid::Uuid;

fn unexpected() -> RpcError {
    RpcError::Internal("unexpected RPC response".into())
}

impl RpcClient {
    pub async fn bootstrap(&self) -> Reply<Bootstrap> {
        let Response::Bootstrap(v) = self.request(Request::Bootstrap).await? else {
            return Err(unexpected());
        };
        Ok(view::bootstrap(*v))
    }

    pub async fn setup_status(&self) -> Reply<ControlStatus> {
        let Response::SetupStatus(v) = self.request(Request::SetupStatus).await? else {
            return Err(unexpected());
        };
        Ok(view::status(v))
    }

    pub async fn setup(&self, request: &SetupRequest) -> Reply<SetupResponse> {
        let Response::Setup(v) = self.request(Request::ApplySetup(request.clone())).await? else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn skip_setup(&self) -> Reply<SetupResponse> {
        let Response::Setup(v) = self.request(Request::SkipSetup).await? else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn settings(&self) -> Reply<SettingsSnapshot> {
        let Response::Settings(v) = self.request(Request::GetSettings).await? else {
            return Err(unexpected());
        };
        view::settings(v)
    }

    pub async fn update_settings(
        &self,
        request: &UpdateSettingsRequest,
    ) -> Reply<UpdateSettingsResponse> {
        let Response::SettingsUpdated {
            saved,
            restart_required,
            settings,
        } = self
            .request(Request::UpdateSettings(view::patch(request)?))
            .await?
        else {
            return Err(unexpected());
        };
        Ok(UpdateSettingsResponse {
            saved,
            restart_required,
            settings: view::settings(settings)?,
        })
    }

    pub async fn probe_magpie(&self, request: &MagpieOverride) -> Reply<Gateway> {
        let Response::Gateway(report) = self.request(Request::ProbeMagpie(request.clone())).await?
        else {
            return Err(unexpected());
        };
        Ok(report)
    }

    pub async fn refresh_models(&self) -> Reply<Gateway> {
        let Response::Gateway(report) = self.request(Request::RefreshModels).await? else {
            return Err(unexpected());
        };
        Ok(report)
    }

    pub async fn projects(&self) -> Reply<Vec<Project>> {
        let Response::Projects(v) = self.request(Request::ListProjects).await? else {
            return Err(unexpected());
        };
        Ok(v.into_iter().map(view::project).collect())
    }

    pub async fn create_project(&self, request: &CreateProjectRequest) -> Reply<Project> {
        let Response::Project(v) = self
            .request(Request::CreateProject(request.clone()))
            .await?
        else {
            return Err(unexpected());
        };
        Ok(view::project(v))
    }

    pub async fn update_project(&self, id: &str, request: &PatchProject) -> Reply<Project> {
        let p = &request.patch;
        let patch = rpc::ProjectPatch {
            name: p.name.clone(),
            workspace_root: p.workspace_root.clone(),
            instructions: p.instructions.clone(),
        };
        let Response::Project(v) = self
            .request(Request::UpdateProject {
                id: id.into(),
                expected_revision: request.expected_revision,
                patch,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(view::project(v))
    }

    pub async fn delete_project(&self, id: &str, expected_revision: u64) -> Reply<Revision> {
        let Response::Revision(v) = self
            .request(Request::DeleteProject {
                id: id.into(),
                expected_revision,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(Revision { revision: v })
    }

    pub async fn layout(&self) -> Reply<DesktopLayout> {
        let Response::Layout {
            format,
            revision,
            value,
        } = self.request(Request::ReadLayout).await?
        else {
            return Err(unexpected());
        };
        Ok(DesktopLayout {
            format,
            revision,
            value: view::decode(value)?,
        })
    }

    pub async fn put_layout(&self, request: &PutDesktopLayout) -> Reply<Revision> {
        let Response::Revision(v) = self
            .request(Request::PutLayout {
                format: request.format.clone(),
                expected_revision: request.expected_revision,
                value: convert::json(&request.value)?,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(Revision { revision: v })
    }

    pub async fn delete_layout(&self, expected_revision: u64) -> Reply<Revision> {
        let Response::Revision(v) = self
            .request(Request::DeleteLayout { expected_revision })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(Revision { revision: v })
    }

    pub async fn search_sessions(&self, query: &SessionSearchQuery) -> Reply<SessionSearch> {
        let Response::SessionSearch(v) =
            self.request(Request::SearchSessions(query.clone())).await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn sessions(&self) -> Reply<Vec<Session>> {
        let Response::Sessions(v) = self.request(Request::ListSessions).await? else {
            return Err(unexpected());
        };
        Ok(v.into_iter().map(view::session).collect())
    }

    pub async fn open(&self, request: &Open) -> Reply<Uuid> {
        let Response::SessionOpened(v) = self
            .request(Request::OpenSession(view::open(request.clone())))
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn session(&self, id: Uuid) -> Reply<Session> {
        let Response::Session(v) = self.request(Request::GetSession { session_id: id }).await?
        else {
            return Err(unexpected());
        };
        Ok(view::session(v))
    }

    pub async fn session_capabilities(
        &self,
        session_id: super::SessionId,
    ) -> Reply<miumiu_core::capabilities::SessionCapabilities> {
        let Response::SessionCapabilities(view) = self
            .request(Request::SessionCapabilities { session_id })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(*view)
    }

    pub async fn set_title(&self, id: Uuid, title: Option<String>) -> Reply<()> {
        let Response::Unit = self
            .request(Request::SetSessionTitle {
                session_id: id,
                title,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(())
    }

    pub async fn history(&self, id: Uuid, query: &HistoryQuery) -> Reply<History> {
        let Response::History { entries, before } = self
            .request(Request::SessionHistory {
                session_id: id,
                query: query.clone(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(History {
            entries: entries.into_iter().map(view::entry).collect::<Reply<_>>()?,
            before,
        })
    }

    pub async fn input(&self, id: Uuid, input: rpc::Input) -> Reply<Receipt> {
        let Response::Receipt(v) = self
            .request(Request::SendInput {
                session_id: id,
                input,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(match v {
            rpc::Receipt::Pending => Receipt::Pending,
            rpc::Receipt::Accepted { seq } => Receipt::Accepted { seq },
            rpc::Receipt::Withdrawn => Receipt::Withdrawn,
            rpc::Receipt::Tombstone => Receipt::Tombstone,
        })
    }

    pub async fn withdraw(&self, id: Uuid, receipt_id: Uuid) -> Reply<()> {
        let Response::Unit = self
            .request(Request::WithdrawInput {
                session_id: id,
                receipt_id,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(())
    }

    pub async fn stop(&self, id: Uuid) -> Reply<()> {
        let Response::Unit = self.request(Request::StopTurn { session_id: id }).await? else {
            return Err(unexpected());
        };
        Ok(())
    }

    pub async fn change_mode(&self, id: Uuid, mode: &Mode) -> Reply<ModeChange> {
        let Response::ModeChange(v) = self
            .request(Request::ChangeMode {
                session_id: id,
                mode: mode.clone(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(match v {
            rpc::ModeChange::Applied => ModeChange::Applied,
            rpc::ModeChange::NeedsBranch { mode } => ModeChange::NeedsBranch { mode },
        })
    }

    pub async fn set_agent_option(&self, id: Uuid, body: &AgentOptionChange) -> Reply<()> {
        let Response::Unit = self
            .request(Request::SetAgentOption {
                session_id: id,
                option: body.option.clone(),
                value: body.value.clone(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(())
    }

    pub async fn preview_purge(&self, id: Uuid) -> Reply<Purge> {
        let Response::Purge(v) = self
            .request(Request::PreviewPurge { session_id: id })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn purge(&self, id: Uuid, digest: String) -> Reply<Purge> {
        let Response::Purge(v) = self
            .request(Request::PurgeSession {
                session_id: id,
                digest,
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn blob(&self, id: Uuid, key: &str) -> Reply<Vec<u8>> {
        let Response::Blob(v) = self
            .request(Request::ReadSessionBlob {
                session_id: id,
                key: key.into(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn gate(&self, id: Uuid, command_body: &GateCommand) -> Reply<()> {
        let command = match command_body.clone() {
            GateCommand::Answer { revision, answer } => {
                rpc::GateCommand::Answer { revision, answer }
            }
            GateCommand::Resolve {
                evidence,
                resolution,
            } => rpc::GateCommand::Resolve {
                evidence,
                resolution,
            },
        };
        let Response::Unit = self.request(Request::SubmitGate { id, command }).await? else {
            return Err(unexpected());
        };
        Ok(())
    }

    pub async fn memories(&self, query: &MemoryQuery) -> Reply<MemoryPage> {
        let Response::Memories(v) = self.request(Request::ListMemories(query.clone())).await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn memory(&self, id: Uuid) -> Reply<MemoryDetail> {
        let Response::MemoryDetail {
            memory,
            evidence,
            merged,
        } = self.request(Request::GetMemory { id }).await?
        else {
            return Err(unexpected());
        };
        Ok(MemoryDetail {
            merged,
            memory,
            evidence: evidence
                .into_iter()
                .map(|e| match e {
                    rpc::Evidence::Available(e) => view::entry(e).map(Evidence::Available),
                    rpc::Evidence::Expired(at) => Ok(Evidence::Expired(at)),
                })
                .collect::<Reply<_>>()?,
        })
    }

    pub async fn remember(&self, request: &Remember) -> Reply<Memory> {
        let Response::Memory(v) = self.request(Request::Remember(request.clone())).await? else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn confirm_memory(&self, id: Uuid, request: &ConfirmMemory) -> Reply<Memory> {
        let Response::Memory(v) = self
            .request(Request::ConfirmMemory {
                id,
                operation: request.operation,
                expected_revision: request.expected_revision,
                text: request.text.clone(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn undo_merge(&self, id: Uuid, request: &UndoMerge) -> Reply<Memory> {
        let Response::Memory(v) = self
            .request(Request::UndoMerge {
                id,
                body: request.clone(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn revise(&self, id: Uuid, request: &Revise) -> Reply<Memory> {
        let Response::Memory(v) = self
            .request(Request::ReviseMemory {
                id,
                body: request.clone(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn forget(&self, id: Uuid, request: &Forget) -> Reply<Memory> {
        let Response::Memory(v) = self
            .request(Request::ForgetMemory {
                id,
                body: request.clone(),
            })
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn clear_memory(&self) -> Reply<usize> {
        let Response::Cleared(v) = self.request(Request::ClearMemory).await? else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn profiles(&self) -> Reply<Vec<Profile>> {
        let Response::Profiles(v) = self.request(Request::ListProfiles).await? else {
            return Err(unexpected());
        };
        Ok(v.into_iter().map(convert::profile_request).collect())
    }

    pub async fn save_profile(&self, profile: &Profile) -> Reply<SetupResponse> {
        let Response::Setup(v) = self
            .request(Request::SaveProfile(convert::profile(profile.clone())))
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }

    pub async fn candidates(&self) -> Reply<Vec<Candidate>> {
        let Response::Candidates(v) = self.request(Request::ListCandidates).await? else {
            return Err(unexpected());
        };
        Ok(v.into_iter().map(view::candidate).collect())
    }

    pub async fn workspace_files(&self, request: &WorkspaceFilesQuery) -> Reply<WorkspaceFiles> {
        let Response::WorkspaceFiles(v) = self
            .request(Request::WorkspaceFiles(request.clone()))
            .await?
        else {
            return Err(unexpected());
        };
        Ok(v)
    }
}
