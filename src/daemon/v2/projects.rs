use super::{encoding, invalid, wire, ApiError, App, Reply};
use crate::{
    composition::{Project, ProjectError},
    daemon::workspace,
    kernel::SettingKey,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch},
    Json, Router,
};
use miumiu_core::{profiles::WORKSPACE_READ, session::SessionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/v2/projects", get(list).post(create))
        .route("/v2/projects/{id}", patch(update).delete(delete))
        .route(
            "/v2/ui/layout",
            get(layout).put(put_layout).delete(delete_layout),
        )
        .route("/v2/workspace/files", get(files))
}

impl From<ProjectError> for ApiError {
    fn from(error: ProjectError) -> Self {
        match error {
            ProjectError::Kernel(err) => err.into(),
            ProjectError::Encoding(err) => encoding(err),
            ProjectError::Missing => ApiError::not_found(error.to_string()),
            ProjectError::EmptyName | ProjectError::Workspace(_) => invalid(error),
        }
    }
}

impl From<Project> for wire::Project {
    fn from(row: Project) -> Self {
        Self {
            revision: row.revision,
            project: row.record,
        }
    }
}

async fn list(State(app): State<App>) -> Reply<Vec<wire::Project>> {
    all(&app).await.map(Json)
}

pub(super) async fn all(app: &App) -> Result<Vec<wire::Project>, ApiError> {
    Ok(app.projects().await?.into_iter().map(Into::into).collect())
}

async fn create(
    State(app): State<App>,
    Json(request): Json<wire::CreateProjectRequest>,
) -> Reply<wire::Project> {
    let project = app
        .create_project(request.name, request.workspace_root, request.instructions)
        .await?;
    Ok(Json(project.into()))
}

async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(request): Json<wire::PatchProject>,
) -> Reply<wire::Project> {
    let patch = request.patch;
    let project = app
        .update_project(
            id,
            request.expected_revision,
            patch.name,
            patch.workspace_root,
            patch.instructions,
        )
        .await?;
    Ok(Json(project.into()))
}

async fn delete(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(expected): Query<wire::Expected>,
) -> Reply<wire::Revision> {
    remove(&app, SettingKey::Project(id), expected).await
}

async fn remove(app: &App, key: SettingKey, expected: wire::Expected) -> Reply<wire::Revision> {
    if expected.expected_revision == 0 {
        return Err(ApiError::bad_request("missing revision"));
    }
    let revision = app
        .kernel()
        .set_setting(key, expected.expected_revision, None)
        .await?;
    Ok(Json(wire::Revision { revision }))
}

fn layout_key() -> SettingKey {
    SettingKey::Ui("layout".into())
}

#[derive(Serialize, Deserialize)]
struct Layout {
    format: wire::LayoutFormat,
    value: Value,
}

async fn layout(State(app): State<App>) -> Reply<wire::DesktopLayout> {
    let row = app
        .kernel()
        .setting(layout_key())
        .await?
        .ok_or_else(|| ApiError::not_found("layout not found"))?;
    let layout: Layout = serde_json::from_value(row.value).map_err(encoding)?;
    Ok(Json(wire::DesktopLayout {
        revision: row.revision,
        format: layout.format,
        value: layout.value,
    }))
}

fn check_layout(value: &Value, depth: usize) -> Result<(), ApiError> {
    if depth >= 64 && (value.is_array() || value.is_object()) {
        return Err(ApiError::bad_request("layout exceeds 64 nested containers"));
    }
    match value {
        Value::Array(items) => items.iter().try_for_each(|v| check_layout(v, depth + 1)),
        Value::Object(map) => map.values().try_for_each(|v| check_layout(v, depth + 1)),
        _ => Ok(()),
    }
}

async fn put_layout(
    State(app): State<App>,
    Json(body): Json<wire::PutDesktopLayout>,
) -> Reply<wire::Revision> {
    check_layout(&body.value, 0)?;
    if serde_json::to_vec(&body.value).map_err(encoding)?.len() > 256 * 1024 {
        return Err(ApiError::status(
            StatusCode::PAYLOAD_TOO_LARGE,
            "layout exceeds 256 KiB",
        ));
    }
    let layout = Layout {
        format: body.format,
        value: body.value,
    };
    let revision = app
        .kernel()
        .set_setting(
            layout_key(),
            body.expected_revision,
            Some(serde_json::to_value(layout).map_err(encoding)?),
        )
        .await?;
    Ok(Json(wire::Revision { revision }))
}

async fn delete_layout(
    State(app): State<App>,
    Query(expected): Query<wire::Expected>,
) -> Reply<wire::Revision> {
    remove(&app, layout_key(), expected).await
}

async fn files(
    State(app): State<App>,
    Query(query): Query<wire::WorkspaceFilesQuery>,
) -> Reply<wire::WorkspaceFiles> {
    if !app.features().contains_feature_id(WORKSPACE_READ) {
        return Err(ApiError::status(
            StatusCode::FORBIDDEN,
            "workspace read disabled",
        ));
    }
    let path = if let Some(id) = query.session_id.as_ref() {
        Some(
            app.kernel()
                .head(SessionId(id.parse().map_err(invalid)?))
                .await?
                .head
                .spec
                .cwd,
        )
    } else if let Some(id) = query.project_id.clone() {
        app.project(id).await?.record.workspace_root.map(Into::into)
    } else {
        None
    };
    let root = app.session_workspace(path.as_deref()).map_err(invalid)?;
    workspace::files(root, query).await.map(Json)
}
