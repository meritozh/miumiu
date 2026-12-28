use super::{encoding, invalid, wire, ApiError, App, Reply};
use crate::{
    daemon::workspace,
    kernel::{Setting, SettingKey},
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, patch},
    Json, Router,
};
use miumiu_contracts::session::ProjectRecord;
use miumiu_core::{profiles::WORKSPACE_READ, session::SessionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path as Directory;
use uuid::Uuid;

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

fn decode(row: Setting) -> Result<wire::Project, ApiError> {
    Ok(wire::Project {
        revision: row.revision,
        project: serde_json::from_value(row.value).map_err(encoding)?,
    })
}

async fn list(State(app): State<App>) -> Reply<Vec<wire::Project>> {
    all(&app).await.map(Json)
}

pub(super) async fn all(app: &App) -> Result<Vec<wire::Project>, ApiError> {
    let mut rows = app
        .kernel()
        .projects()
        .await?
        .into_iter()
        .map(decode)
        .collect::<Result<Vec<_>, _>>()?;
    rows.sort_by_key(|row| std::cmp::Reverse(row.project.updated_at_ts));
    Ok(rows)
}

pub(super) async fn project(app: &App, id: String) -> Result<wire::Project, ApiError> {
    let row = app
        .kernel()
        .setting(SettingKey::Project(id))
        .await?
        .ok_or_else(|| ApiError::not_found("unknown project"))?;
    decode(row)
}

fn normalized(text: Option<String>) -> Option<String> {
    text.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

async fn save(app: &App, mut project: ProjectRecord, expected: u64) -> Reply<wire::Project> {
    project.name = project
        .name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if project.name.is_empty() {
        return Err(ApiError::bad_request("missing project name"));
    }
    project.instructions = normalized(project.instructions);
    project.workspace_root = normalized(project.workspace_root)
        .map(|path| {
            let canonical = app
                .session_workspace(Some(Directory::new(&path)))
                .map_err(invalid)?;
            Ok::<_, ApiError>(canonical.to_string_lossy().into_owned())
        })
        .transpose()?;
    project.updated_at_ts = chrono::Utc::now().timestamp_millis() as u64;
    if expected == 0 {
        project.created_at_ts = project.updated_at_ts;
    }
    let revision = app
        .kernel()
        .set_setting(
            SettingKey::Project(project.id.clone()),
            expected,
            Some(serde_json::to_value(&project).map_err(encoding)?),
        )
        .await?;
    Ok(Json(wire::Project { project, revision }))
}

async fn create(
    State(app): State<App>,
    Json(request): Json<wire::CreateProjectRequest>,
) -> Reply<wire::Project> {
    save(
        &app,
        ProjectRecord {
            id: Uuid::now_v7().to_string(),
            name: request.name,
            workspace_root: request.workspace_root,
            instructions: request.instructions,
            created_at_ts: 0,
            updated_at_ts: 0,
        },
        0,
    )
    .await
}

async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(request): Json<wire::PatchProject>,
) -> Reply<wire::Project> {
    let mut row = project(&app, id).await?;
    if row.revision != request.expected_revision {
        return Err(crate::kernel::Error::SettingConflict {
            current: row.revision,
        }
        .into());
    }
    let patch = request.patch;
    if let Some(name) = patch.name {
        row.project.name = name;
    }
    if let Some(root) = patch.workspace_root {
        row.project.workspace_root = root;
    }
    if let Some(text) = patch.instructions {
        row.project.instructions = text;
    }
    save(&app, row.project, row.revision).await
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
        project(&app, id)
            .await?
            .project
            .workspace_root
            .map(Into::into)
    } else {
        None
    };
    let root = app.session_workspace(path.as_deref()).map_err(invalid)?;
    workspace::files(root, query).await.map(Json)
}
