//! Project settings own their record format. Resolve workspace paths before
//! entering the writer, where an update only merges already validated fields.
use super::Composition;
use crate::kernel::{self, Setting, SettingKey};
use miumiu_core::workspace::ProjectRecord;
use std::path::Path;
use uuid::Uuid;

pub(crate) struct Project {
    pub record: ProjectRecord,
    pub revision: u64,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ProjectError {
    #[error("unknown project")]
    Missing,
    #[error("missing project name")]
    EmptyName,
    #[error(transparent)]
    Workspace(anyhow::Error),
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
    #[error(transparent)]
    Kernel(#[from] kernel::Error),
}

type Result<T> = std::result::Result<T, ProjectError>;

fn decode(row: Setting) -> Result<Project> {
    Ok(Project {
        revision: row.revision,
        record: serde_json::from_value(row.value)?,
    })
}

fn name(text: String) -> Result<String> {
    let name = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err(ProjectError::EmptyName);
    }
    Ok(name)
}

fn normalized(text: Option<String>) -> Option<String> {
    text.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn now() -> u64 {
    chrono::Utc::now().timestamp_millis() as u64
}

impl Composition {
    pub(crate) async fn projects(&self) -> Result<Vec<Project>> {
        let mut rows = self
            .kernel
            .projects()
            .await?
            .into_iter()
            .map(decode)
            .collect::<Result<Vec<_>>>()?;
        rows.sort_by_key(|row| std::cmp::Reverse(row.record.updated_at_ts));
        Ok(rows)
    }

    pub(crate) async fn project(&self, id: String) -> Result<Project> {
        let row = self.kernel.setting(SettingKey::Project(id)).await?;
        decode(row.ok_or(ProjectError::Missing)?)
    }

    fn project_workspace(&self, path: Option<String>) -> Result<Option<String>> {
        normalized(path)
            .map(|path| {
                self.session_workspace(Some(Path::new(&path)))
                    .map(|dir| dir.to_string_lossy().into_owned())
                    .map_err(ProjectError::Workspace)
            })
            .transpose()
    }

    pub(crate) async fn create_project(
        &self,
        title: String,
        workspace: Option<String>,
        instructions: Option<String>,
    ) -> Result<Project> {
        let at = now();
        let record = ProjectRecord {
            id: Uuid::now_v7().to_string(),
            name: name(title)?,
            workspace_root: self.project_workspace(workspace)?,
            instructions: normalized(instructions),
            created_at_ts: at,
            updated_at_ts: at,
        };
        let revision = self
            .kernel
            .set_setting(
                SettingKey::Project(record.id.clone()),
                0,
                Some(serde_json::to_value(&record)?),
            )
            .await?;
        Ok(Project { record, revision })
    }

    pub(crate) async fn update_project(
        &self,
        id: String,
        expected: u64,
        title: Option<String>,
        workspace: Option<Option<String>>,
        instructions: Option<Option<String>>,
    ) -> Result<Project> {
        let title = title.map(name).transpose()?;
        let workspace = workspace
            .map(|path| self.project_workspace(path))
            .transpose()?;
        let at = now();
        let row = self
            .kernel
            .patch_setting(SettingKey::Project(id), expected, move |value| {
                let mut record: ProjectRecord = serde_json::from_value(value)?;
                if let Some(title) = title {
                    record.name = title;
                }
                if let Some(path) = workspace {
                    record.workspace_root = path;
                }
                if let Some(text) = instructions {
                    record.instructions = normalized(text);
                }
                record.updated_at_ts = at;
                serde_json::to_value(record)
            })
            .await?;
        decode(row.ok_or(ProjectError::Missing)?)
    }
}
