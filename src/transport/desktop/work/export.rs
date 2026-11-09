use crate::{
    daemon::{client::DaemonClient, work_wire::ContentRequest},
    work::ContentRecord,
};
use miumiu_core::WorkId;
use mmdb::context::PayloadPage;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// No final file is published until the exact pin's length and digest match.
/// Cancellation drops the temporary file, including during an HTTP read.
pub(super) async fn save(
    client: &DaemonClient,
    work: WorkId,
    record: &ContentRecord,
    target: &Path,
    overwrite: bool,
) -> anyhow::Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| anyhow::anyhow!("导出位置无效"))?;
    let original = match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            anyhow::ensure!(
                overwrite && meta.is_file() && !meta.file_type().is_symlink(),
                "文件已存在，请确认覆盖或选择其他名称"
            );
            Some((meta.len(), meta.modified()?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let temporary = Temporary(parent.join(format!(".miumiu-export-{}.tmp", uuid::Uuid::new_v4())));
    // Acquire the temporary file before the next await. An asynchronous open
    // can finish creating it after cancellation has already dropped its guard.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = tokio::fs::File::from_std(options.open(&temporary.0)?);
    let mut offset = 0u64;
    let mut digest = Sha256::new();
    loop {
        let page: PayloadPage = client
            .post_json(
                &format!("/v1/work-items/{work}/content"),
                &ContentRequest {
                    pin: record.pin.clone(),
                    offset,
                    limit: 64 * 1024,
                },
            )
            .await?;
        anyhow::ensure!(
            page.total_bytes == record.bytes as u64
                && offset + page.bytes.len() as u64 <= page.total_bytes,
            "产物长度与所选版本不一致"
        );
        anyhow::ensure!(
            !page.bytes.is_empty() || offset == page.total_bytes,
            "产物读取没有推进"
        );
        digest.update(&page.bytes);
        file.write_all(&page.bytes).await?;
        offset += page.bytes.len() as u64;
        match page.next_offset {
            Some(next) => anyhow::ensure!(
                next == offset && next < page.total_bytes,
                "产物分页位置不一致"
            ),
            None => break,
        }
    }
    anyhow::ensure!(
        offset == record.bytes as u64 && format!("{:x}", digest.finalize()) == record.sha256,
        "产物完整性校验失败，未保存最终文件"
    );
    file.sync_all().await?;
    drop(file);
    if let Some(expected) = original {
        let current = std::fs::symlink_metadata(target)?;
        anyhow::ensure!(
            current.is_file()
                && !current.file_type().is_symlink()
                && (current.len(), current.modified()?) == expected,
            "导出期间目标文件发生变化，请重新选择保存位置"
        );
        std::fs::rename(&temporary.0, target)?;
    } else {
        // A file created after the chooser must not be silently overwritten.
        std::fs::hard_link(&temporary.0, target)?;
    }
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
