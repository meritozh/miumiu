//! Stream into a private directory on the payload filesystem and publish by rename.
use crate::{fs, metadata::MetaStore, CHUNK_SIZE, INLINE_THRESHOLD};
use mmdb_core::Result;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::fs::{self as disk, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) struct Upload {
    temp: tempfile::TempDir,
    pub hash: [u8; 32],
    pub size: u64,
    pub inline: Option<Vec<u8>>,
}

impl Upload {
    pub fn receive(root: &Path, mut reader: impl Read) -> Result<Self> {
        let temp = tempfile::Builder::new()
            .prefix("upload-")
            .tempdir_in(root.join("blob-staging"))?;
        let mut hash = blake3::Hasher::new();
        let mut size = 0u64;
        let mut buf = Vec::new();
        let mut inline = None;
        for index in 0u64.. {
            buf.clear();
            reader
                .by_ref()
                .take(CHUNK_SIZE as u64)
                .read_to_end(&mut buf)?;
            if index != 0 && buf.is_empty() {
                break;
            }
            hash.update(&buf);
            size += buf.len() as u64;
            let mut file = File::create(temp.path().join(format!("{index:08}.chunk")))?;
            file.write_all(&buf)?;
            file.sync_all()?;
            if buf.len() < CHUNK_SIZE {
                if size <= INLINE_THRESHOLD as u64 {
                    inline = Some(buf);
                }
                break;
            }
        }
        Ok(Self {
            temp,
            hash: *hash.finalize().as_bytes(),
            size,
            inline,
        })
    }

    pub fn publish(&self, root: &Path) -> Result<()> {
        let target = fs::blob_path(root, &self.hash);
        let parent = target.parent().expect("blob shard");
        disk::create_dir_all(parent)?;
        // May remain after a crash between publishing the bytes and the metadata.
        fs::remove_blob_bytes(root, &self.hash)?;
        let source = if self.inline.is_some() {
            self.temp.path().join("00000000.chunk")
        } else {
            sync_dir(self.temp.path())?;
            self.temp.path().to_path_buf()
        };
        disk::rename(source, target.as_path())?;
        sync_dir(parent)?;
        sync_dir(&root.join("blobs"))?;
        Ok(())
    }
}

#[cfg(unix)]
fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
#[cfg(not(unix))]
fn sync_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) type ReaderCounts = Arc<Mutex<BTreeMap<[u8; 32], usize>>>;

/// The metadata lease stays live until the last reader finishes. GC skips the
/// pinned hash, so opening subsequent chunks never races physical deletion.
pub(super) struct ChunkReader {
    path: PathBuf,
    chunk: u64,
    remaining: u64,
    file: Option<File>,
    hash: [u8; 32],
    readers: ReaderCounts,
    _lease: Arc<MetaStore>,
}

impl ChunkReader {
    pub fn open(
        path: PathBuf,
        hash: [u8; 32],
        size: u64,
        readers: ReaderCounts,
        lease: Arc<MetaStore>,
    ) -> io::Result<Self> {
        let first = Self::open_chunk(&path, 0, size)?;
        *readers.lock().entry(hash).or_default() += 1;
        Ok(Self {
            path,
            hash,
            readers,
            _lease: lease,
            chunk: 0,
            remaining: size,
            file: Some(first),
        })
    }

    fn open_chunk(path: &Path, chunk: u64, remaining: u64) -> io::Result<File> {
        let file = File::open(path.join(format!("{chunk:08}.chunk")))?;
        if file.metadata()?.len() != remaining.min(CHUNK_SIZE as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid blob chunk length",
            ));
        }
        Ok(file)
    }
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        if self.file.is_none() {
            self.file = Some(Self::open_chunk(&self.path, self.chunk, self.remaining)?);
        }
        let n = self.file.as_mut().unwrap().read(buf)?;
        if n == 0 {
            self.file = None;
            self.chunk += 1;
            return self.read(buf);
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

impl Drop for ChunkReader {
    fn drop(&mut self) {
        let mut counts = self.readers.lock();
        if let Some(n) = counts.get_mut(&self.hash) {
            *n -= 1;
            if *n == 0 {
                counts.remove(&self.hash);
            }
        }
    }
}
