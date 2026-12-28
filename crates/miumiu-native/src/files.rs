use base64::Engine;
use miumiu_contracts::session::{mime_type_for_path, AttachmentRef};
use std::path::{Path, PathBuf};

const MAX_IMAGE_DATA_URL_BYTES: u64 = 10 * 1024 * 1024;

pub(crate) fn attachments_from_paths(paths: Vec<PathBuf>) -> Vec<AttachmentRef> {
    paths
        .into_iter()
        .filter_map(|p| {
            let canonical = std::fs::canonicalize(&p).unwrap_or(p);
            let meta = std::fs::metadata(&canonical).ok()?;
            if !meta.is_file() {
                return None;
            }
            let (mime_type, is_image) = mime_type_for_path(&canonical);
            let name = canonical
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment")
                .to_string();
            Some(AttachmentRef {
                path: canonical.to_string_lossy().into_owned(),
                name,
                mime_type,
                size_bytes: Some(meta.len()),
                is_image,
            })
        })
        .collect()
}

pub(crate) fn read_image_data_url(
    path: &str,
    workspace_root: &str,
) -> anyhow::Result<Option<String>> {
    let (trimmed, ws_trimmed) = (path.trim(), workspace_root.trim());
    if trimmed.is_empty() || ws_trimmed.is_empty() {
        return Ok(None);
    }
    let Some(canonical) = miumiu_contracts::session::confine_existing_to_workspace(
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
    miumiu_contracts::session::confine_existing_to_workspace(
        std::path::Path::new(path.trim()),
        std::path::Path::new(workspace_root.trim()),
    )
    .ok_or_else(|| "refusing to open path outside the active workspace".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let refs = attachments_from_paths(vec![img.clone(), pdf.clone()]);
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
