use super::{invalid, projects, sessions, settings, setup, wire, Composition, Reply, RpcError};
use crate::llm::{
    magpie::{Connection, GatewayError, GatewayReport},
    types::{RouteConfig, TaskType},
};

pub(super) fn gateway(report: GatewayReport) -> wire::Gateway {
    let (connection, detail) = match report.connection {
        Connection::Detecting => (wire::Connection::Detecting, None),
        Connection::Online => (wire::Connection::Online, None),
        Connection::Error(GatewayError::Unreachable(e)) => (wire::Connection::Unreachable, Some(e)),
        Connection::Error(GatewayError::Rejected(e)) => (wire::Connection::Rejected, Some(e)),
        Connection::Error(GatewayError::Failed(e)) => (wire::Connection::Failed, Some(e)),
    };
    wire::Gateway {
        base_url: report.url.map(|u| u.to_string()),
        source: report.source,
        connection,
        detail,
        models: report.models,
    }
}

pub(crate) async fn bootstrap(app: &Composition) -> Reply<wire::Bootstrap> {
    Ok(wire::Bootstrap {
        runtime_modes: miumiu_core::permission::RuntimeMode::ALL.to_vec(),
        process_id: std::process::id(),
        data_root: app.paths().root.clone(),
        workspace_root: app.workspace().to_string_lossy().into_owned(),
        features: app
            .features()
            .grants
            .keys()
            .map(ToString::to_string)
            .collect(),
        sessions: sessions::all(app).await?,
        projects: projects::all(app).await?,
        magpie: gateway(app.registry().status()),
        mcp: app.mcp_status().await,
        skills: app.skills().to_vec(),
        chat_route: app.registry().route_for(TaskType::Chat),
    })
}

pub(crate) async fn status(app: &Composition) -> wire::ControlStatus {
    setup::build_control_status(
        app.paths(),
        setup::validate_runtime_configuration(app.paths()).is_err(),
    )
}

fn reload_requires_restart(app: &Composition, preserve: bool) -> bool {
    match app.reload_llm(preserve) {
        Ok(()) => false,
        Err(error) => {
            tracing::warn!(%error,"settings saved but Magpie reload requires restart");
            true
        }
    }
}

pub(crate) async fn save_setup(
    app: &Composition,
    body: wire::SetupRequest,
) -> Reply<wire::SetupResponse> {
    let result = app.update_settings(|| {
        setup::persist_valid_choices(app.paths(), &body).map_err(invalid)?;
        let restart_required =
            reload_requires_restart(app, false) || (body.add_cua_mcp && body.cua_path.is_some());
        Ok::<_, RpcError>(wire::SetupResponse {
            saved: true,
            restart_required,
        })
    })?;
    app.refresh_models().await;
    Ok(result)
}

pub(crate) async fn skip(app: &Composition) -> Reply<wire::SetupResponse> {
    if setup::validate_runtime_configuration(app.paths()).is_ok() {
        return Ok(wire::SetupResponse {
            saved: true,
            restart_required: false,
        });
    }
    app.update_settings(|| {
        setup::persist_skip_setup(app.paths()).map_err(invalid)?;
        Ok(wire::SetupResponse {
            saved: true,
            restart_required: reload_requires_restart(app, false),
        })
    })
}

fn snapshot(app: &Composition) -> wire::SettingsSnapshot {
    settings::build_settings_snapshot(app.paths(), app.workspace(), app.registry())
}

pub(crate) async fn read(app: &Composition) -> wire::SettingsSnapshot {
    snapshot(app)
}

pub(crate) async fn update(
    app: &Composition,
    body: wire::UpdateSettingsRequest,
) -> Reply<wire::UpdateSettingsResponse> {
    let current = app.registry().configured();
    let candidate = body
        .magpie
        .as_ref()
        .map(|patch| settings::override_config(current.clone(), patch))
        .transpose()
        .map_err(invalid)?;
    let changed = candidate.as_ref().filter(|cfg| **cfg != current);
    // A default picked from a preview belongs to that gateway, even before publication.
    let preview = match (changed, body.chat_route.as_ref()) {
        (Some(config), Some(_)) => Some(app.probe_magpie(config).await),
        _ => None,
    };
    let result = app.update_settings(|| {
        if body.magpie.is_some() && app.registry().configured() != current {
            return Err(RpcError::Conflict {
                message: "Magpie settings changed, refresh and retry".into(),
                revision: None,
            });
        }
        let route = body
            .chat_route
            .as_ref()
            .map(|route| {
                if let Some(preview) = &preview {
                    return preview.chat_route(&route.model, route.reasoning_effort);
                }
                app.registry()
                    .chat_route(&route.model, route.reasoning_effort)
            })
            .transpose()
            .map_err(invalid)?;
        let workspace_changed = settings::persist_settings(
            app.paths(),
            app.workspace(),
            &body,
            changed,
            route.as_ref(),
        )?;
        let reload =
            (changed.is_some() || route.is_some()) && reload_requires_restart(app, route.is_none());
        Ok(wire::UpdateSettingsResponse {
            saved: true,
            restart_required: workspace_changed || reload,
            settings: snapshot(app),
        })
    })?;
    if changed.is_some() {
        app.refresh_models().await;
    }
    Ok(result)
}

pub(crate) async fn route(app: &Composition, body: wire::ModelRouteRequest) -> Reply<RouteConfig> {
    app.update_settings(|| {
        app.registry()
            .set_chat_route(&body.model, body.reasoning_effort)
            .map_err(invalid)
    })
}

pub(crate) async fn profiles(app: &Composition) -> Reply<Vec<wire::Profile>> {
    let plugin_config::LoadConfigResult::Ok(config) =
        plugin_config::load_config(app.paths()).map_err(invalid)?
    else {
        return Err(RpcError::InvalidInput("configuration required".into()));
    };
    Ok(config
        .harnesses
        .into_iter()
        .map(|(id, driver)| wire::Profile { id, driver })
        .collect())
}

pub(crate) async fn save_profile(
    app: &Composition,
    profile: wire::Profile,
) -> Reply<wire::SetupResponse> {
    app.update_settings(|| {
        setup::update_config_json(app.paths(), |root| {
            setup::ensure_obj(root, "harnesses", "harnesses")?
                .insert(profile.id, serde_json::to_value(profile.driver)?);
            Ok(())
        })
        .map_err(invalid)?;
        Ok(wire::SetupResponse {
            saved: true,
            restart_required: true,
        })
    })
}

pub(crate) async fn candidates(app: &Composition) -> Vec<wire::Candidate> {
    app.candidates()
        .map(|(id, modes)| wire::Candidate {
            id: id.into(),
            modes,
        })
        .collect()
}
