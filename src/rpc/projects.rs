use super::workspace;
use super::{encoding, invalid, wire, Composition, Reply, RpcError};
use crate::{
    composition::{Project, ProjectError},
    kernel::SettingKey,
};

use miumiu_core::{profiles::WORKSPACE_READ, session::SessionId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

impl From<ProjectError> for RpcError {
    fn from(error: ProjectError) -> Self {
        match error {
            ProjectError::Kernel(err) => err.into(),
            ProjectError::Encoding(err) => encoding(err),
            ProjectError::Missing => RpcError::NotFound(error.to_string()),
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

pub(crate) async fn all(app: &Composition) -> Result<Vec<wire::Project>, RpcError> {
    Ok(app.projects().await?.into_iter().map(Into::into).collect())
}

pub(crate) async fn create(
    app: &Composition,
    request: wire::CreateProjectRequest,
) -> Reply<wire::Project> {
    let project = app
        .create_project(request.name, request.workspace_root, request.instructions)
        .await?;
    Ok(project.into())
}

pub(crate) async fn update(
    app: &Composition,
    id: String,
    request: wire::PatchProject,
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
    Ok(project.into())
}

pub(crate) async fn delete(
    app: &Composition,
    id: String,
    expected: wire::Expected,
) -> Reply<wire::Revision> {
    remove(app, SettingKey::Project(id), expected).await
}

async fn remove(
    app: &Composition,
    key: SettingKey,
    expected: wire::Expected,
) -> Reply<wire::Revision> {
    if expected.expected_revision == 0 {
        return Err(RpcError::InvalidInput("missing revision".into()));
    }
    let revision = app
        .kernel()
        .set_setting(key, expected.expected_revision, None)
        .await?;
    Ok(wire::Revision { revision })
}

fn layout_key() -> SettingKey {
    SettingKey::Ui("layout".into())
}

#[derive(Serialize, Deserialize)]
struct Layout {
    format: wire::LayoutFormat,
    value: Value,
}

pub(crate) async fn layout(app: &Composition) -> Reply<wire::DesktopLayout> {
    let row = app
        .kernel()
        .setting(layout_key())
        .await?
        .ok_or_else(|| RpcError::NotFound("layout not found".into()))?;
    let layout: Layout = serde_json::from_value(row.value).map_err(encoding)?;
    Ok(wire::DesktopLayout {
        revision: row.revision,
        format: layout.format,
        value: layout.value,
    })
}

fn check_layout(value: &Value, depth: usize) -> Result<(), RpcError> {
    if depth >= 64 && (value.is_array() || value.is_object()) {
        return Err(RpcError::InvalidInput(
            "layout exceeds 64 nested containers".into(),
        ));
    }
    match value {
        Value::Array(items) => items.iter().try_for_each(|v| check_layout(v, depth + 1)),
        Value::Object(map) => map.values().try_for_each(|v| check_layout(v, depth + 1)),
        _ => Ok(()),
    }
}

pub(crate) async fn put_layout(
    app: &Composition,
    body: wire::PutDesktopLayout,
) -> Reply<wire::Revision> {
    check_layout(&body.value, 0)?;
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
    Ok(wire::Revision { revision })
}

pub(crate) async fn delete_layout(
    app: &Composition,
    expected: wire::Expected,
) -> Reply<wire::Revision> {
    remove(app, layout_key(), expected).await
}

pub(crate) async fn files(
    app: &Composition,
    query: wire::WorkspaceFilesQuery,
) -> Reply<wire::WorkspaceFiles> {
    if !app.features().contains_feature_id(WORKSPACE_READ) {
        return Err(RpcError::Denied("workspace read disabled".into()));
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
    workspace::files(root, query).await
}

pub(crate) const MAX_LAYOUT_BYTES: usize = 256 * 1024;
pub(crate) const LAYOUT_TOO_LARGE: &str = "layout exceeds 256 KiB";
