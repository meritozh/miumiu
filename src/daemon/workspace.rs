use super::error::ApiError;
use miumiu_client::{WorkspaceFiles, WorkspaceFilesQuery};

pub(super) async fn files(
    root: std::path::PathBuf,
    query: WorkspaceFilesQuery,
) -> Result<WorkspaceFiles, ApiError> {
    // Matching happens during the walk, so the result cap applies to matches, not to
    // the first files walked (a large repository would otherwise hide later matches).
    fn collect(
        root: &std::path::Path,
        dir: &std::path::Path,
        depth: usize,
        needle: Option<&str>,
        out: &mut Vec<String>,
    ) {
        if depth > 16 || out.len() >= MAX_WORKSPACE_FILES {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_file() {
                if let Ok(rel) = path.strip_prefix(root) {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    if needle.is_none_or(|n| rel.to_lowercase().contains(n))
                        && out.len() < MAX_WORKSPACE_FILES
                    {
                        out.push(rel);
                    }
                }
            } else if ft.is_dir()
                && !matches!(
                    name.as_str(),
                    "target" | "node_modules" | "dist" | "build" | "coverage"
                )
            {
                dirs.push(path);
            }
        }
        dirs.sort();
        for dir in dirs {
            collect(root, &dir, depth + 1, needle, out);
        }
    }
    const MAX_WORKSPACE_FILES: usize = 5_000;

    let needle = query
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let mut files = tokio::task::spawn_blocking(move || {
        let mut files = Vec::new();
        collect(&root, &root, 0, needle.as_deref(), &mut files);
        files
    })
    .await
    .map_err(|e| ApiError::internal("walkWorkspace", &anyhow::anyhow!(e)))?;
    files.sort();
    files.dedup();
    if let Some(limit) = query.limit {
        files.truncate(limit.min(MAX_WORKSPACE_FILES));
    }
    Ok(WorkspaceFiles { files })
}
