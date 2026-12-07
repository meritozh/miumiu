//! Descriptor-relative access. Every directory is opened without following links.
//! Atomic replacement also avoids writing through a hard link to another file.
use std::{
    ffi::CString,
    fs::File,
    io::Write,
    os::fd::{AsRawFd, FromRawFd},
    path::{Component, Path},
};
fn open(dir: &File, leaf: &CString, flags: i32, mode: u32) -> std::io::Result<File> {
    // SAFETY: descriptor and C string are live for openat; successful fd is owned.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            leaf.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}
fn parent(root: &File, path: &Path) -> anyhow::Result<(File, CString)> {
    let mut dir = root.try_clone()?;
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(segment) = part else {
            anyhow::bail!("expected a relative path under the checkout")
        };
        use std::os::unix::ffi::OsStrExt;
        let leaf = CString::new(segment.as_bytes())?;
        if parts.peek().is_none() {
            return Ok((dir, leaf));
        }
        dir = open(&dir, &leaf, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
    }
    anyhow::bail!("file path required")
}
pub fn open_regular(root: &File, path: &Path) -> anyhow::Result<File> {
    let (dir, leaf) = parent(root, path)?;
    let f = open(&dir, &leaf, libc::O_RDONLY, 0)?;
    anyhow::ensure!(f.metadata()?.is_file(), "expected regular file");
    Ok(f)
}
pub fn replace(root: &File, path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let (dir, leaf) = parent(root, path)?;
    replace_at(&dir, &leaf, content)
}

fn replace_at(dir: &File, leaf: &CString, content: &[u8]) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = match open(dir, leaf, libc::O_RDONLY, 0) {
        Ok(old) => {
            let meta = old.metadata()?;
            anyhow::ensure!(meta.is_file(), "expected regular file");
            Some(meta.permissions().mode() & 0o777)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let tmp = CString::new(format!(".miumiu-{}", uuid::Uuid::new_v4()))?;
    let mut f = open(
        &dir,
        &tmp,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        if mode.is_some() { 0o600 } else { 0o644 },
    )?;
    let result = (|| -> std::io::Result<()> {
        f.write_all(content)?;
        if let Some(mode) = mode {
            f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        }
        f.sync_all()?;
        if unsafe {
            libc::renameat(
                dir.as_raw_fd(),
                tmp.as_ptr(),
                dir.as_raw_fd(),
                leaf.as_ptr(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        dir.sync_all()
    })();
    if result.is_err() {
        unsafe { libc::unlinkat(dir.as_raw_fd(), tmp.as_ptr(), 0) };
    }
    Ok(result?)
}

/// An approved write targets this open directory and leaf, even when another
/// process changes a symlink or renames a directory after the approval.
#[derive(Debug)]
pub struct PinnedTarget {
    root: File,
    dir: File,
    leaf: CString,
    relative: std::path::PathBuf,
    root_id: (u64, u64),
    parent_id: (u64, u64),
    prior: Option<FileStamp>,
}

type FileStamp = (u64, u64, u64, i64, i64, i64, i64);

fn stamp(dir: &File, leaf: &CString) -> anyhow::Result<Option<FileStamp>> {
    use std::os::unix::fs::MetadataExt;
    match open(dir, leaf, libc::O_RDONLY, 0) {
        Ok(f) => {
            let m = f.metadata()?;
            anyhow::ensure!(m.is_file(), "expected regular file");
            Ok(Some((
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl PinnedTarget {
    pub fn capture(root: &File, path: &Path) -> anyhow::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let (dir, leaf) = parent(root, path)?;
        let r = root.metadata()?;
        let p = dir.metadata()?;
        let prior = stamp(&dir, &leaf)?;
        Ok(Self {
            root: root.try_clone()?,
            dir,
            leaf,
            relative: path.to_owned(),
            root_id: (r.dev(), r.ino()),
            parent_id: (p.dev(), p.ino()),
            prior,
        })
    }

    pub fn path(&self) -> &Path {
        &self.relative
    }
    pub fn prior_bytes(&self) -> Option<u64> {
        self.prior.map(|s| s.2)
    }
    pub fn witness(&self) -> String {
        format!("{:?}/{:?}/{:?}", self.root_id, self.parent_id, self.prior)
    }
    fn check(&self) -> anyhow::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let (current, _) = parent(&self.root, &self.relative)?;
        let directory = current.metadata()?;
        anyhow::ensure!(
            (directory.dev(), directory.ino()) == self.parent_id,
            "approved parent directory moved"
        );
        anyhow::ensure!(
            stamp(&self.dir, &self.leaf)? == self.prior,
            "approved file changed"
        );
        Ok(())
    }
    pub fn open_regular(&self) -> anyhow::Result<File> {
        self.check()?;
        let f = open(&self.dir, &self.leaf, libc::O_RDONLY, 0)?;
        anyhow::ensure!(f.metadata()?.is_file(), "expected regular file");
        Ok(f)
    }
    pub fn replace(&self, content: &[u8]) -> anyhow::Result<()> {
        self.check()?;
        replace_at(&self.dir, &self.leaf, content)
    }
}
