//! Checkout-specific protections on top of descriptor-relative file access.
use std::{
    fs::File,
    io::Read,
    path::{Component, Path},
};
pub(super) const FILE_LIMIT: usize = 512 * 1024;

pub(super) fn validate(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.components().count() > 0,
        "expected relative checkout path"
    );
    for component in path.components() {
        let Component::Normal(s) = component else {
            anyhow::bail!("expected relative checkout path");
        };
        let text = s
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("UTF-8 path required"))?;
        // macOS may ignore Unicode format controls when looking up a filename.
        let folded: String = text.chars().filter(|c|!matches!(*c,'\u{200c}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{206a}'..='\u{206f}'|'\u{feff}')).collect();
        anyhow::ensure!(
            !folded.eq_ignore_ascii_case(".git")
                && !folded.to_ascii_lowercase().starts_with("git~"),
            "Git metadata is protected"
        );
    }
    Ok(())
}
pub(super) fn read(root: &File, path: &Path) -> anyhow::Result<Vec<u8>> {
    validate(path)?;
    read_file(crate::rooted_file::open_regular(root, path)?)
}
pub(super) fn read_file(f: File) -> anyhow::Result<Vec<u8>> {
    let meta = f.metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.len() <= FILE_LIMIT as u64,
        "file type or size unsupported"
    );
    let mut bytes = Vec::new();
    f.take(FILE_LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= FILE_LIMIT, "file grew past limit");
    Ok(bytes)
}
pub(super) fn write(root: &File, path: &Path, content: &[u8]) -> anyhow::Result<()> {
    validate(path)?;
    anyhow::ensure!(content.len() <= FILE_LIMIT, "write exceeds limit");
    crate::rooted_file::replace(root, path, content)
}

/// Check identity both on the open handle and at the directory entry. The
/// interactive read limit is independent of the verification byte budget.
pub(super) fn fingerprint(
    root: &File,
    path: &Path,
    remaining: usize,
    capture: Option<usize>,
) -> anyhow::Result<(u32, usize, blake3::Hash, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    validate(path)?;
    let mut f = crate::rooted_file::open_regular(root, path)?;
    let stamp = |m: std::fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.mode(),
            m.len(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    let before = stamp(f.metadata()?);
    let budget = capture.map_or(remaining, |limit| remaining.min(limit));
    anyhow::ensure!(
        before.3 <= budget as u64,
        "{} exceeds remaining verification budget of {} bytes",
        path.display(),
        budget
    );
    let mut data = Vec::new();
    let mut size = 0;
    let mut hash = blake3::Hasher::new();
    let mut buf = [0u8; 32768];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        size += n;
        anyhow::ensure!(
            size <= budget,
            "{} grew beyond verification budget",
            path.display()
        );
        hash.update(&buf[..n]);
        if capture.is_some() {
            data.extend_from_slice(&buf[..n]);
        }
    }
    anyhow::ensure!(
        size as u64 == before.3
            && before == stamp(f.metadata()?)
            && before == stamp(crate::rooted_file::open_regular(root, path)?.metadata()?),
        "{} changed during verification",
        path.display()
    );
    Ok((before.2, size, hash.finalize(), data))
}
