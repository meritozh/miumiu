//! Each command is attempted once. Cancellation discards a pending result,
//! never rolls back an operation already accepted by the kernel.
use super::{control, convert, invalid, memory, projects, sessions, wire, Composition, Reply};
use miumiu_client::rpc::{Evidence, GateCommand, ModeChange, Receipt, Request, Response, RpcError};

pub(super) async fn ready(app: &Composition, request: Request) -> Reply<Response> {
    use Request::*;
    Ok(match request {
        Shutdown | ResetState { .. } => {
            return Err(RpcError::InvalidInput(
                "invalid lifecycle request in Ready".into(),
            ))
        }
        ReloadProviders => {
            app.update_settings(|| app.reload_providers(false))
                .map_err(invalid)?;
            Response::Unit
        }
        SetupStatus => Response::SetupStatus(convert::status(control::status(app).await)),
        ApplySetup(body) => Response::Setup(control::save_setup(app, body).await?),
        SkipSetup => Response::Setup(control::skip(app).await?),
        Bootstrap => {
            Response::Bootstrap(Box::new(convert::bootstrap(control::bootstrap(app).await?)))
        }
        GetSettings => Response::Settings(convert::settings(control::read(app).await)?),
        UpdateSettings(patch) => {
            let result = control::update(app, convert::patch(patch)?).await?;
            Response::SettingsUpdated {
                saved: result.saved,
                restart_required: result.restart_required,
                settings: convert::settings(result.settings)?,
            }
        }
        SetChatRoute(route) => Response::ChatRoute(convert::route(
            control::route(app, convert::route_request(route)).await?,
        )),
        ListCatalog { provider } => Response::Catalog(
            control::catalog(app, provider)
                .await?
                .into_iter()
                .map(convert::model)
                .collect(),
        ),
        RefreshCatalog => Response::CatalogDiff(control::refresh_catalog(app).await?),
        DiffCatalog => Response::CatalogDiff(control::diff(app).await?),
        ResetCatalog => {
            control::reset(app).await?;
            Response::Unit
        }
        ListProfiles => Response::Profiles(
            control::profiles(app)
                .await?
                .into_iter()
                .map(convert::profile)
                .collect(),
        ),
        SaveProfile(profile) => {
            Response::Setup(control::save_profile(app, convert::profile_request(profile)).await?)
        }
        ListCandidates => Response::Candidates(
            control::candidates(app)
                .await
                .into_iter()
                .map(convert::candidate)
                .collect(),
        ),
        ListProjects => Response::Projects(
            projects::all(app)
                .await?
                .into_iter()
                .map(convert::project)
                .collect(),
        ),
        CreateProject(body) => {
            Response::Project(convert::project(projects::create(app, body).await?))
        }
        UpdateProject {
            id,
            expected_revision,
            patch,
        } => {
            let patch = wire::UpdateProjectRequest {
                name: patch.name,
                workspace_root: patch.workspace_root,
                instructions: patch.instructions,
            };
            let body = wire::PatchProject {
                expected_revision,
                patch,
            };
            Response::Project(convert::project(projects::update(app, id, body).await?))
        }
        DeleteProject {
            id,
            expected_revision,
        } => Response::Revision(
            projects::delete(app, id, wire::Expected { expected_revision })
                .await?
                .revision,
        ),
        ReadLayout => {
            let layout = projects::layout(app).await?;
            Response::Layout {
                format: layout.format,
                revision: layout.revision,
                value: convert::json(&layout.value)?,
            }
        }
        PutLayout {
            format,
            expected_revision,
            value,
        } => {
            if value.0.len() > projects::MAX_LAYOUT_BYTES {
                return Err(RpcError::InvalidInput(projects::LAYOUT_TOO_LARGE.into()));
            }
            let body = wire::PutDesktopLayout {
                format,
                expected_revision,
                value: serde_json::from_slice(&value.0).map_err(invalid)?,
            };
            Response::Revision(projects::put_layout(app, body).await?.revision)
        }
        DeleteLayout { expected_revision } => Response::Revision(
            projects::delete_layout(app, wire::Expected { expected_revision })
                .await?
                .revision,
        ),
        WorkspaceFiles(query) => Response::WorkspaceFiles(projects::files(app, query).await?),
        ListSessions => Response::Sessions(
            sessions::all(app)
                .await?
                .into_iter()
                .map(convert::session)
                .collect(),
        ),
        OpenSession(body) => {
            Response::SessionOpened(sessions::open(app, convert::open(body)).await?)
        }
        GetSession { session_id } => {
            Response::Session(convert::session(sessions::read(app, session_id).await?))
        }
        SetSessionTitle { session_id, title } => {
            sessions::title(app, session_id, wire::Title { title }).await?;
            Response::Unit
        }
        SessionHistory { session_id, query } => {
            let page = sessions::history(app, session_id, query).await?;
            Response::History {
                entries: page
                    .entries
                    .into_iter()
                    .map(convert::entry)
                    .collect::<Reply<_>>()?,
                before: page.before,
            }
        }
        SendInput { session_id, input } => {
            let media_bytes: usize = input
                .parts
                .iter()
                .filter_map(|part| match part {
                    wire::rpc::InputPart::Image(bytes) => Some(bytes.len()),
                    _ => None,
                })
                .sum();
            if media_bytes > wire::rpc::MAX_MEDIA_BYTES {
                return Err(RpcError::InvalidInput(
                    "images exceed RPC media limit".into(),
                ));
            }
            Response::Receipt(match sessions::submit(app, session_id, input).await? {
                wire::Receipt::Accepted { seq } => Receipt::Accepted { seq },
                wire::Receipt::Pending => Receipt::Pending,
                wire::Receipt::Withdrawn => Receipt::Withdrawn,
                wire::Receipt::Tombstone => Receipt::Tombstone,
            })
        }
        WithdrawInput {
            session_id,
            receipt_id,
        } => {
            sessions::withdraw(app, session_id, wire::Withdraw { receipt_id }).await?;
            Response::Unit
        }
        StopTurn { session_id } => {
            sessions::stop(app, session_id).await?;
            Response::Unit
        }
        ChangeMode { session_id, mode } => {
            Response::ModeChange(match sessions::change_mode(app, session_id, mode).await? {
                wire::ModeChange::Applied => ModeChange::Applied,
                wire::ModeChange::NeedsBranch { mode } => ModeChange::NeedsBranch { mode },
            })
        }
        PreviewPurge { session_id } => Response::Purge(sessions::preview(app, session_id).await?),
        PurgeSession { session_id, digest } => {
            Response::Purge(sessions::purge(app, session_id, wire::Confirm { digest }).await?)
        }
        ReadSessionBlob { session_id, key } => {
            Response::Blob(sessions::blob(app, session_id, key).await?)
        }
        SubmitGate { id, command } => {
            let command = match command {
                GateCommand::Answer { revision, answer } => {
                    wire::GateCommand::Answer { revision, answer }
                }
                GateCommand::Resolve {
                    evidence,
                    resolution,
                } => wire::GateCommand::Resolve {
                    evidence,
                    resolution,
                },
            };
            sessions::gate(app, id, command).await?;
            Response::Unit
        }
        ListMemories(query) => Response::Memories(memory::list(app, query).await?),
        GetMemory { id } => {
            let detail = memory::detail(app, id).await?;
            let evidence = detail
                .evidence
                .into_iter()
                .map(|source| match source {
                    wire::Evidence::Available(entry) => {
                        convert::entry(entry).map(Evidence::Available)
                    }
                    wire::Evidence::Expired(at) => Ok(Evidence::Expired(at)),
                })
                .collect::<Reply<_>>()?;
            Response::MemoryDetail {
                memory: detail.memory,
                evidence,
            }
        }
        Remember(body) => Response::Memory(memory::remember(app, body).await?),
        ConfirmMemory {
            id,
            operation,
            expected_revision,
            text,
        } => Response::Memory(
            memory::confirm(
                app,
                id,
                wire::ConfirmMemory {
                    operation,
                    expected_revision,
                    text,
                },
            )
            .await?,
        ),
        ReviseMemory { id, body } => Response::Memory(memory::revise(app, id, body).await?),
        ForgetMemory { id, body } => Response::Memory(memory::forget(app, id, body).await?),
        ClearMemory => Response::Cleared(memory::clear(app).await?),
    })
}
