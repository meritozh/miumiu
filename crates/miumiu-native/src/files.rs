use base64::Engine;
use miumiu_client::{rpc::MAX_MEDIA_BYTES, AttachmentRef};
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_IMAGE_DATA_URL_BYTES: u64 = 10 * 1024 * 1024;

/// Only the platform dialog supplies these paths. Freeze bytes here so
/// neither a later rename nor a JS path can redirect an upload.
pub(crate) fn attachments_from_paths(
    paths: Vec<PathBuf>,
    selected_bytes: u32,
) -> anyhow::Result<Vec<AttachmentRef>> {
    let mut remaining = MAX_MEDIA_BYTES.saturating_sub(selected_bytes as usize);
    let mut attachments = Vec::with_capacity(paths.len());
    for path in paths {
        let canonical = path.canonicalize()?;
        let meta = canonical.metadata()?;
        anyhow::ensure!(meta.is_file(), "selection is not a regular file");
        let (mime_type, is_image) = mime_type_for_path(&canonical);
        let image_base64 = if is_image {
            let bytes = read_selected_image(&canonical, &meta, remaining)?;
            remaining -= bytes.len();
            Some(base64::engine::general_purpose::STANDARD.encode(bytes))
        } else {
            None
        };
        let name = canonical.file_name().and_then(|n| n.to_str()).unwrap_or("attachment");
        attachments.push(AttachmentRef {
            path: canonical.to_string_lossy().into_owned(),
            name: name.to_owned(),
            mime_type,
            size_bytes: Some(meta.len()),
            is_image,
            image_base64,
        });
    }
    Ok(attachments)
}

fn read_selected_image(
    path: &Path,
    selected: &std::fs::Metadata,
    remaining: usize,
) -> anyhow::Result<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    anyhow::ensure!(selected.len() <= remaining as u64, "image limit exceeded");
    let file = std::fs::File::open(path)?;
    let opened = file.metadata()?;
    anyhow::ensure!(
        opened.is_file() && (opened.dev(), opened.ino()) == (selected.dev(), selected.ino()),
        "selected image changed"
    );
    let mut bytes = Vec::with_capacity(selected.len() as usize);
    file.take(selected.len() + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 == selected.len(), "selected image changed");
    Ok(bytes)
}

pub(crate) fn read_image_data_url(
    path: &str,
    workspace_root: &str,
) -> anyhow::Result<Option<String>> {
    let (trimmed, ws_trimmed) = (path.trim(), workspace_root.trim());
    if trimmed.is_empty() || ws_trimmed.is_empty() {
        return Ok(None);
    }
    let Some(canonical) = confine_existing_to_workspace(
        Path::new(trimmed),
        Path::new(ws_trimmed),
    ) else {
        return Ok(None);
    };
    let Ok(meta) = std::fs::metadata(&canonical) else {
        return Ok(None);
    };
    if !meta.is_file() || meta.len() > MAX_IMAGE_DATA_URL_BYTES {
        return Ok(None);
    }
    let (mime_type, is_image) = mime_type_for_path(&canonical);
    let Some(mime) = mime_type.filter(|m| is_image || *m == "image/svg+xml") else {
        return Ok(None);
    };
    let bytes = std::fs::read(&canonical)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(Some(format!("data:{mime};base64,{encoded}")))
}

pub(crate) fn resolve_confined_open_path(
    path: &str,
    workspace_root: &str,
) -> Result<PathBuf, String> {
    confine_existing_to_workspace(
        std::path::Path::new(path.trim()),
        std::path::Path::new(workspace_root.trim()),
    )
    .ok_or_else(|| "refusing to open path outside the active workspace".to_string())
}

fn mime_type_for_path(path: &Path) -> (Option<String>, bool) {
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
fn confine_existing_to_workspace(candidate: &Path, workspace_root: &Path) -> Option<PathBuf> {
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

    #[test]
    fn picked_images_share_the_input_limit_and_cannot_be_redirected() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("large.png");
        let file = std::fs::File::create(&image).unwrap();
        file.set_len(MAX_MEDIA_BYTES as u64).unwrap();
        let pick = |used| attachments_from_paths(vec![image.clone()], used);
        let picked = pick(0).unwrap();
        assert_eq!(
            picked[0].image_base64.as_ref().unwrap().len(),
            MAX_MEDIA_BYTES.div_ceil(3) * 4
        );
        assert!(pick(1).is_err());
        file.set_len(MAX_MEDIA_BYTES as u64 + 1).unwrap();
        assert!(pick(0).is_err());

        file.set_len(16).unwrap();
        let selected = file.metadata().unwrap();
        std::fs::remove_file(&image).unwrap();
        std::fs::write(&image, [0; 16]).unwrap();
        assert!(read_selected_image(&image, &selected, MAX_MEDIA_BYTES).is_err());
    }

    #[test]
    fn attachments_and_preview_paths_stay_confined() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let (dir, outside) = (base.join("workspace"), base.join("outside"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (img, pdf, outside_img, outside_svg) = (
            dir.join("map.png"),
            dir.join("A week in Paris.pdf"),
            outside.join("secret.png"),
            outside.join("secret.svg"),
        );
        std::fs::write(&img, [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(&pdf, b"%PDF-1.4").unwrap();
        std::fs::write(&outside_img, [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(&outside_svg, b"<svg/>").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_img, dir.join("escape.png")).unwrap();

        let refs = attachments_from_paths(vec![img.clone(), pdf.clone()], 0).unwrap();
        assert_eq!(
            (refs.len(), refs[0].is_image, refs[0].mime_type.as_deref()),
            (2, true, Some("image/png"))
        );
        assert_eq!(
            (refs[1].is_image, refs[1].mime_type.as_deref()),
            (false, Some("application/pdf"))
        );

        let ws = dir.to_str().unwrap();
        assert!(read_image_data_url(img.to_str().unwrap(), ws)
            .unwrap()
            .unwrap()
            .starts_with("data:image/png;base64,"));
        for bad in [&pdf, &outside_img, &outside_svg] {
            assert_eq!(
                read_image_data_url(bad.to_str().unwrap(), ws).unwrap(),
                None
            );
        }
        #[cfg(unix)]
        {
            assert_eq!(
                read_image_data_url(dir.join("escape.png").to_str().unwrap(), ws).unwrap(),
                None
            );
            assert!(resolve_confined_open_path("escape.png", ws).is_err());
        }
        assert!(resolve_confined_open_path(img.to_str().unwrap(), ws).is_ok());
        assert!(resolve_confined_open_path(outside_img.to_str().unwrap(), ws).is_err());
    }
}
