use super::{internal, settings};
use super::{invalid, projects, sessions, setup, wire, Composition, Reply, RpcError};
use crate::llm::{
    catalog::refresh,
    types::{ProviderId, RouteConfig, TaskType},
};

pub(crate) async fn bootstrap(app: &Composition) -> Reply<wire::Bootstrap> {
    let providers = app
        .registry()
        .list_providers()
        .into_iter()
        .filter(|p| app.has_provider(p.id))
        .map(|p| wire::ProviderSummary {
            id: p.id,
            key_source: p.key_source.clone(),
            enabled: p.enabled,
            authenticated: p.is_authenticated(),
            model_count: p.model_count,
        })
        .collect();
    Ok(wire::Bootstrap {
        runtime_modes: miumiu_core::permission::RuntimeMode::ALL.to_vec(),
        api_version: wire::API_VERSION,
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
        providers,
        mcp: app.mcp_status().await,
        skills: app.skills().to_vec(),
        models: models(app, None),
        chat_route: app.registry().route_for(TaskType::Chat),
    })
}

fn models(app: &Composition, provider: Option<ProviderId>) -> Vec<wire::ModelSummary> {
    app.registry()
        .list_models(provider)
        .into_iter()
        .filter(|m| app.has_provider(m.info.provider))
        .map(|m| wire::ModelSummary {
            selectable: app
                .registry()
                .provider(m.info.provider)
                .is_some_and(|p| p.enabled && p.is_authenticated()),
            info: m.info,
            source: m.source,
        })
        .collect()
}

pub(crate) async fn status(app: &Composition) -> wire::ControlStatus {
    setup::build_control_status(
        app.paths(),
        setup::validate_runtime_configuration(app.paths()).is_err(),
    )
}

fn reload_requires_restart(app: &Composition, preserve: bool) -> bool {
    match app.reload_providers(preserve) {
        Ok(()) => false,
        Err(error) => {
            tracing::warn!(%error,"settings saved but provider reload requires restart");
            true
        }
    }
}

pub(crate) async fn save_setup(
    app: &Composition,
    body: wire::SetupRequest,
) -> Reply<wire::SetupResponse> {
    app.update_settings(|| {
        setup::persist_valid_choices(app.paths(), &body).map_err(invalid)?;
        let restart_required =
            reload_requires_restart(app, false) || (body.add_cua_mcp && body.cua_path.is_some());
        Ok(wire::SetupResponse {
            saved: true,
            restart_required,
        })
    })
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
    app.update_settings(|| {
        let workspace_changed = settings::persist_settings(app.paths(), app.workspace(), &body)?;
        let reload = (!body.providers.is_empty() || body.chat_route.is_some())
            && reload_requires_restart(app, body.chat_route.is_none());
        Ok(wire::UpdateSettingsResponse {
            saved: true,
            restart_required: workspace_changed || reload,
            settings: snapshot(app),
        })
    })
}

pub(crate) async fn route(app: &Composition, body: wire::ModelRouteRequest) -> Reply<RouteConfig> {
    if !app.has_provider(settings::resolve_provider(&body.provider)?) {
        return Err(RpcError::InvalidInput(
            "provider adapter unavailable".into(),
        ));
    }
    app.update_settings(|| {
        app.registry()
            .set_chat_route(&body.provider, &body.model, body.reasoning_effort)
            .map_err(invalid)?;
        app.registry()
            .route_for(TaskType::Chat)
            .ok_or_else(|| RpcError::NotFound("chat route unavailable".into()))
    })
}

pub(crate) async fn catalog(
    app: &Composition,
    provider: Option<String>,
) -> Reply<Vec<wire::ModelSummary>> {
    Ok(models(
        app,
        provider
            .as_deref()
            .map(settings::resolve_provider)
            .transpose()?,
    ))
}

fn changes(summary: refresh::RefreshSummary) -> wire::CatalogDiff {
    wire::CatalogDiff {
        added: summary.added,
        updated: summary.updated,
        removed: summary.removed,
        total: summary.total,
    }
}

pub(crate) async fn refresh_catalog(app: &Composition) -> Reply<wire::CatalogDiff> {
    let summary = refresh::refresh(app.paths())
        .await
        .map_err(|e| internal("refresh", &e))?;
    app.update_settings(|| Ok(changes(summary)))
}

pub(crate) async fn diff(app: &Composition) -> Reply<wire::CatalogDiff> {
    refresh::diff(app.paths())
        .await
        .map(changes)
        .map_err(|e| internal("diff", &e))
}

pub(crate) async fn reset(app: &Composition) -> Reply<()> {
    app.update_settings(|| refresh::reset(app.paths()).map_err(|e| internal("reset", &e)))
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
        setup::update_config_json(app.paths(), true, |root, _| {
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
