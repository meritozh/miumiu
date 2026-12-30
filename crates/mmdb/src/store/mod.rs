//! Exclusive mmdb-v10 store. A ReadView pins one cross-keyspace snapshot
//! and the lease, so reopening requires dropping all views of the old era.
mod blobs;
mod commit;
pub mod memory;
mod purge;
mod read;
mod search;
mod settings;

use crate::store_format::{
    require_managed_store, StoreEraId, StoreFormatError, StoreLease, StoreManifest,
};
use fjall::{
    KeyspaceCreateOptions, PersistMode, Readable, SingleWriterTxDatabase as Engine,
    SingleWriterTxKeyspace as Space, SingleWriterWriteTx as Tx,
};
use miumiu_core::{
    decide::{GateRecord, SessionState},
    entry::ResourceClaim,
    session::{Digest, HeadRecord, ReceiptId, SessionId, Turn},
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{fs, io, path::Path, sync::Arc};

pub use read::ReadView;
pub use search::{SessionHit, SessionSearch};
pub use settings::{Setting, SettingKey};

pub const STORE_FORMAT_ID: &str = "mmdb-v10";
const IDENTITY: &[u8] = b"identity";
const VISIBILITY: &[u8] = b"visibility";
const HINTS: &[u8] = b"change-hints";
const CURSOR: &[u8] = b"cursor";

/// Monotonic within a store era. Zero denotes the initial empty snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CommitCursor(pub u64);

/// Latest durable change to each refetchable view. Draft-only writes
/// deliberately do not move these resumable watermarks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeHints {
    pub sessions: CommitCursor,
    pub projects: CommitCursor,
    pub ui: CommitCursor,
    pub memory: CommitCursor,
}

impl ChangeHints {
    pub fn cursor(self) -> CommitCursor {
        self.sessions
            .max(self.projects)
            .max(self.ui)
            .max(self.memory)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Format(#[from] StoreFormatError),
    #[error("store I/O: {0}")]
    Io(#[from] io::Error),
    #[error("store encoding: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("corrupt mmdb-v10 store: {0}")]
    Corrupt(&'static str),
    #[error("invalid change: {0}")]
    Invalid(&'static str),
    #[error("session revision changed")]
    Stale,
    #[error("receipt already binds another submission")]
    ReceiptConflict,
    #[error("session or receipt was purged")]
    Gone,
    #[error("gate revision or owner changed")]
    StaleGate,
    #[error("resource already held by another turn")]
    ClaimConflict,
    #[error("missing blob content")]
    MissingBlob,
    #[error("memory revision changed to {current}")]
    MemoryConflict { current: u64 },
    #[error("a proposed merge member is no longer current")]
    MergeOutdated,
    #[error("setting revision changed to {current}")]
    SettingConflict { current: u64 },
}

impl From<fjall::Error> for StoreError {
    fn from(error: fjall::Error) -> Self {
        Self::Io(io::Error::other(error))
    }
}

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Serialize, Deserialize)]
struct Identity {
    format: String,
    era: StoreEraId,
    digest_key: Digest,
}

#[derive(Serialize, Deserialize)]
struct Session {
    // An expired session remains a purgeable catalog entry. Its prompt
    // bytes, turns and log have been retired and cannot be rehydrated.
    #[serde(default)]
    expired_at_ms: Option<u64>,
    head: HeadRecord,
    state: SessionState,
    // A fork has its own actor tree but shares its parent's cache lineage.
    root: SessionId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateProjection {
    pub session: SessionId,
    pub root: SessionId,
    pub gate: GateRecord,
    pub cursor: CommitCursor,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub resource: ResourceClaim,
    pub session: SessionId,
    pub turn: Turn,
}

// An active turn and each unresolved ConfirmEffect gate hold independently.
#[derive(Serialize, Deserialize)]
struct HeldClaim {
    holder: Claim,
    holds: u64,
}

pub struct Store(Arc<Storage>);

struct Storage {
    engine: Engine,
    spaces: Spaces,
    identity: Identity,
    // Drop after the last engine and keyspace handles.
    _lease: StoreLease,
}

struct Spaces {
    sessions: Space,
    session_terms: Space,
    log: Space,
    turns: Space,
    gates: Space,
    receipts: Space,
    claims: Space,
    blobs: Space,
    facts: Space,
    memory_events: Space,
    postings: Space,
    projects: Space,
    ui: Space,
    meta: Space,
}

impl Spaces {
    fn open(engine: &Engine, create: bool) -> Result<Self> {
        let space = |name: &str| -> Result<Space> {
            if !create && !engine.keyspace_exists(name) {
                return Err(StoreError::Corrupt("missing keyspace"));
            }
            Ok(engine.keyspace(name, KeyspaceCreateOptions::default)?)
        };
        Ok(Self {
            sessions: space("sessions")?,
            session_terms: space("session_terms")?,
            log: space("log")?,
            turns: space("turns")?,
            gates: space("gates")?,
            receipts: space("receipts")?,
            claims: space("claims")?,
            blobs: space("blobs")?,
            facts: space("facts")?,
            memory_events: space("memory_events")?,
            postings: space("postings")?,
            projects: space("projects")?,
            ui: space("ui")?,
            meta: space("meta")?,
        })
    }
}

impl Store {
    /// Create only at a new path. Never adopt, repair or reset an existing root.
    pub fn create(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let lease = StoreLease::acquire(root)?;
        let mut digest_key = [0; 32];
        getrandom::fill(&mut digest_key).map_err(|e| io::Error::other(e.to_string()))?;
        let identity = Identity {
            format: STORE_FORMAT_ID.into(),
            era: StoreEraId::new(),
            digest_key,
        };
        fs::create_dir(root)?;
        StoreManifest::new(STORE_FORMAT_ID, identity.era.clone())?.write_new(root)?;
        let engine = Engine::builder(root).open()?;
        let spaces = Spaces::open(&engine, true)?;
        let mut tx = engine.write_tx().durability(Some(PersistMode::SyncAll));
        tx.insert(&spaces.meta, IDENTITY, serde_json::to_vec(&identity)?);
        tx.insert(&spaces.meta, CURSOR, 0_u64.to_be_bytes());
        tx.commit()?;
        Ok(Self(Arc::new(Storage {
            engine,
            spaces,
            identity,
            _lease: lease,
        })))
    }

    /// Check the external marker before opening fjall and the inner identity
    /// before exposing any data. An incomplete create cannot start a new era.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let lease = StoreLease::acquire(root)?;
        let managed = require_managed_store(root, STORE_FORMAT_ID)?;
        // fjall 3 would silently create a database if its version file were missing.
        if !managed.canonical_root().join("version").try_exists()? {
            return Err(StoreError::Corrupt("missing database"));
        }
        let engine = Engine::builder(managed.canonical_root()).open()?;
        let spaces = Spaces::open(&engine, false)?;
        let snapshot = engine.read_tx();
        let identity: Identity = get(&snapshot, &spaces.meta, IDENTITY)?
            .ok_or(StoreError::Corrupt("missing identity"))?;
        if identity.format != STORE_FORMAT_ID || &identity.era != managed.manifest().store_era_id()
        {
            return Err(StoreError::Corrupt("identity differs from manifest"));
        }
        cursor(&snapshot, &spaces)?;
        Ok(Self(Arc::new(Storage {
            engine,
            spaces,
            identity,
            _lease: lease,
        })))
    }

    pub fn snapshot(&self) -> ReadView {
        ReadView {
            snapshot: self.0.engine.read_tx(),
            storage: self.0.clone(),
        }
    }
}

fn cursor(reader: &impl Readable, spaces: &Spaces) -> Result<CommitCursor> {
    let value = reader
        .get(&spaces.meta, CURSOR)?
        .ok_or(StoreError::Corrupt("missing cursor"))?;
    Ok(CommitCursor(u64::from_be_bytes(fixed(&value)?)))
}

fn get<T: DeserializeOwned>(
    reader: &impl Readable,
    space: &Space,
    key: impl AsRef<[u8]>,
) -> Result<Option<T>> {
    reader.get(space, key)?.as_deref().map(decode).transpose()
}

fn decode<T: DeserializeOwned>(value: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(value)?)
}

fn fixed<const N: usize>(bytes: &[u8]) -> Result<[u8; N]> {
    bytes
        .try_into()
        .map_err(|_| StoreError::Corrupt("wrong field width"))
}

fn numbered(id: SessionId, n: u64) -> [u8; 24] {
    let mut key = [0; 24];
    key[..16].copy_from_slice(id.0.as_bytes());
    key[16..].copy_from_slice(&n.to_be_bytes());
    key
}

fn receipt_key(id: SessionId, receipt: ReceiptId) -> [u8; 32] {
    let mut key = [0; 32];
    key[..16].copy_from_slice(id.0.as_bytes());
    key[16..].copy_from_slice(receipt.0.as_bytes());
    key
}
