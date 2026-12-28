use super::{invalid, projects, sessions, setup, wire, ApiError, App, Reply};
use crate::{
    daemon::settings,
    llm::{
        catalog::refresh,
        types::{ProviderId, RouteConfig, TaskType},
    },
};
use axum::{
    extract::{Query, State},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/bootstrap", get(bootstrap))
        .route("/v2/setup/status", get(status))
        .route("/v2/setup", post(save_setup))
        .route("/v2/setup/skip", post(skip))
        .route("/v2/settings", get(read).post(update))
        .route("/v2/settings/chat-route", post(route))
        .route("/v2/settings/catalog", get(catalog))
        .route("/v2/settings/catalog/refresh", post(refresh_catalog))
        .route("/v2/settings/catalog/diff", get(diff))
        .route("/v2/settings/catalog/reset", post(reset))
        .route("/v2/harness/profiles", get(profiles).post(save_profile))
        .route("/v2/harness/candidates", get(candidates))
}

async fn bootstrap(State(app): State<App>) -> Reply<wire::Bootstrap> {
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
    Ok(Json(wire::Bootstrap {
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
        sessions: sessions::all(&app).await?,
        projects: projects::all(&app).await?,
        providers,
        mcp: app.mcp_status().await,
        skills: app.skills().to_vec(),
        models: models(&app, None),
        chat_route: app.registry().route_for(TaskType::Chat),
    }))
}

fn models(app: &App, provider: Option<ProviderId>) -> Vec<wire::ModelSummary> {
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

async fn status(State(app): State<App>) -> Json<wire::ControlStatus> {
    Json(setup::build_control_status(
        app.paths(),
        setup::validate_runtime_configuration(app.paths()).is_err(),
    ))
}

fn reload_requires_restart(app: &App, preserve: bool) -> bool {
    match app.reload_providers(preserve) {
        Ok(()) => false,
        Err(error) => {
            tracing::warn!(%error,"settings saved but provider reload requires restart");
            true
        }
    }
}

async fn save_setup(
    State(app): State<App>,
    Json(body): Json<wire::SetupRequest>,
) -> Reply<wire::SetupResponse> {
    app.update_settings(|| {
        setup::persist_valid_choices(app.paths(), &body).map_err(invalid)?;
        let restart_required =
            reload_requires_restart(&app, false) || (body.add_cua_mcp && body.cua_path.is_some());
        Ok(Json(wire::SetupResponse {
            saved: true,
            restart_required,
        }))
    })
}

async fn skip(State(app): State<App>) -> Reply<wire::SetupResponse> {
    if setup::validate_runtime_configuration(app.paths()).is_ok() {
        return Ok(Json(wire::SetupResponse {
            saved: true,
            restart_required: false,
        }));
    }
    app.update_settings(|| {
        setup::persist_skip_setup(app.paths()).map_err(invalid)?;
        Ok(Json(wire::SetupResponse {
            saved: true,
            restart_required: reload_requires_restart(&app, false),
        }))
    })
}

fn snapshot(app: &App) -> wire::SettingsSnapshot {
    settings::build_settings_snapshot(app.paths(), app.workspace(), app.registry())
}

async fn read(State(app): State<App>) -> Json<wire::SettingsSnapshot> {
    Json(snapshot(&app))
}

async fn update(
    State(app): State<App>,
    Json(body): Json<wire::UpdateSettingsRequest>,
) -> Reply<wire::UpdateSettingsResponse> {
    app.update_settings(|| {
        let workspace_changed = settings::persist_settings(app.paths(), app.workspace(), &body)?;
        let reload = (!body.providers.is_empty() || body.chat_route.is_some())
            && reload_requires_restart(&app, body.chat_route.is_none());
        Ok(Json(wire::UpdateSettingsResponse {
            saved: true,
            restart_required: workspace_changed || reload,
            settings: snapshot(&app),
        }))
    })
}

async fn route(
    State(app): State<App>,
    Json(body): Json<wire::ModelRouteRequest>,
) -> Reply<RouteConfig> {
    if !app.has_provider(settings::resolve_provider(&body.provider)?) {
        return Err(ApiError::bad_request("provider adapter unavailable"));
    }
    app.update_settings(|| {
        app.registry()
            .set_chat_route(&body.provider, &body.model, body.reasoning_effort)
            .map_err(invalid)?;
        app.registry()
            .route_for(TaskType::Chat)
            .map(Json)
            .ok_or_else(|| ApiError::not_found("chat route unavailable"))
    })
}

#[derive(Deserialize)]
struct CatalogQuery {
    provider: Option<String>,
}

async fn catalog(
    State(app): State<App>,
    Query(q): Query<CatalogQuery>,
) -> Reply<Vec<wire::ModelSummary>> {
    Ok(Json(models(
        &app,
        q.provider
            .as_deref()
            .map(settings::resolve_provider)
            .transpose()?,
    )))
}

fn changes(summary: refresh::RefreshSummary) -> Json<wire::CatalogDiff> {
    Json(wire::CatalogDiff {
        added: summary.added,
        updated: summary.updated,
        removed: summary.removed,
        total: summary.total,
    })
}

async fn refresh_catalog(State(app): State<App>) -> Reply<wire::CatalogDiff> {
    let summary = refresh::refresh(app.paths())
        .await
        .map_err(|e| ApiError::internal("refresh", &e))?;
    app.update_settings(|| Ok(changes(summary)))
}

async fn diff(State(app): State<App>) -> Reply<wire::CatalogDiff> {
    refresh::diff(app.paths())
        .await
        .map(changes)
        .map_err(|e| ApiError::internal("diff", &e))
}

async fn reset(State(app): State<App>) -> Reply<()> {
    app.update_settings(|| {
        refresh::reset(app.paths())
            .map(Json)
            .map_err(|e| ApiError::internal("reset", &e))
    })
}

async fn profiles(State(app): State<App>) -> Reply<Vec<wire::Profile>> {
    let plugin_config::LoadConfigResult::Ok(config) =
        plugin_config::load_config(app.paths()).map_err(invalid)?
    else {
        return Err(ApiError::bad_request("configuration required"));
    };
    Ok(Json(
        config
            .harnesses
            .into_iter()
            .map(|(id, driver)| wire::Profile { id, driver })
            .collect(),
    ))
}

async fn save_profile(
    State(app): State<App>,
    Json(profile): Json<wire::Profile>,
) -> Reply<wire::SetupResponse> {
    app.update_settings(|| {
        setup::update_config_json(app.paths(), true, |root, _| {
            setup::ensure_obj(root, "harnesses", "harnesses")?
                .insert(profile.id, serde_json::to_value(profile.driver)?);
            Ok(())
        })
        .map_err(invalid)?;
        Ok(Json(wire::SetupResponse {
            saved: true,
            restart_required: true,
        }))
    })
}

async fn candidates(State(app): State<App>) -> Json<Vec<wire::Candidate>> {
    Json(
        app.candidates()
            .map(|(id, modes)| wire::Candidate {
                id: id.into(),
                modes,
            })
            .collect(),
    )
}
