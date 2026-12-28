//! Project metadata and local workspace attachments.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    pub created_at_ts: u64,
    pub updated_at_ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub path: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub is_image: bool,
}

pub fn mime_type_for_path(path: &Path) -> (Option<String>, bool) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => (Some("image/png".to_string()), true),
        Some("jpg" | "jpeg") => (Some("image/jpeg".to_string()), true),
        Some("gif") => (Some("image/gif".to_string()), true),
        Some("webp") => (Some("image/webp".to_string()), true),
        Some("svg") => (Some("image/svg+xml".to_string()), false),
        Some("pdf") => (Some("application/pdf".to_string()), false),
        Some("md") => (Some("text/markdown".to_string()), false),
        Some("txt" | "log") => (Some("text/plain".to_string()), false),
        Some("json") => (Some("application/json".to_string()), false),
        Some("html" | "htm") => (Some("text/html".to_string()), false),
        Some("csv") => (Some("text/csv".to_string()), false),
        _ => (None, false),
    }
}

/// Resolves an existing path inside `workspace_root`, rejecting any missing path,
/// workspace root itself, `..` traversal, or symlink escaping outside `workspace_root`.
pub fn confine_existing_to_workspace(candidate: &Path, workspace_root: &Path) -> Option<PathBuf> {
    if candidate.as_os_str().is_empty() || workspace_root.as_os_str().is_empty() {
        return None;
    }
    let canonical_root = std::fs::canonicalize(workspace_root).ok()?;
    if !canonical_root.is_dir() {
        return None;
    }
    let canonical = canonical_root.join(candidate).canonicalize().ok()?;
    (canonical != canonical_root && canonical.starts_with(&canonical_root)).then_some(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_attachments_must_resolve_inside_the_workspace() {
        let base = tempfile::tempdir().unwrap();
        let ws = base.path().join("workspace");
        let outside = base.path().join("outside");
        std::fs::create_dir(&ws).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let inside_png = ws.join("inside.png");
        let outside_png = outside.join("secret.png");
        std::fs::write(&inside_png, b"png").unwrap();
        std::fs::write(&outside_png, b"secret").unwrap();

        let resolve = |path: &str| confine_existing_to_workspace(Path::new(path), &ws);
        assert_eq!(
            resolve("inside.png"),
            Some(inside_png.canonicalize().unwrap())
        );
        assert_eq!(
            confine_existing_to_workspace(&inside_png, &ws),
            resolve("inside.png")
        );
        assert!(confine_existing_to_workspace(&ws, &ws).is_none());
        assert!(confine_existing_to_workspace(&outside_png, &ws).is_none());
        assert!(resolve("../outside/secret.png").is_none());
        assert!(resolve("missing.png").is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_png, ws.join("link-file.png")).unwrap();
            std::os::unix::fs::symlink(&outside, ws.join("link-dir")).unwrap();
            assert!(resolve("link-file.png").is_none());
            assert!(resolve("link-dir/secret.png").is_none());
        }
    }
}
