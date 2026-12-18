use crate::context::storage::TAG_DATABASE_METADATA;
use crate::context::ContextPartitions;
use crate::memory::MemoryStore;
use crate::record_table::RecordTable;
use crate::search_index::SearchIndex;
use crate::store_format::{
    require_managed_store, StoreEraId, StoreFormatError, StoreLease, StoreManifest,
};
use crate::EraId;
use fjall::{Config, Keyspace, PartitionCreateOptions, PartitionHandle, PersistMode};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path, sync::Arc};
use ulid::Ulid;

/// The on-disk format shared by Context and Memory.
pub const DATABASE_FORMAT_ID: &str = "mmdb-content-v4";

pub(crate) const MEMORY_INDEX_PARTITION: &str = "memory_metadata_v1";
/// The database era and digest key, kept in `context_meta_v1`.
pub(crate) const DATABASE_METADATA_KEY: [u8; 1] = [TAG_DATABASE_METADATA];

#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    StoreFormat(#[from] StoreFormatError),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("codec error: {0}")]
    Codec(#[from] serde_json::Error),
    #[error("corrupt database: {0}")]
    Corrupt(String),
    #[error("{0}")]
    InvalidInput(String),
}

pub(crate) type Result<T> = std::result::Result<T, DatabaseError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DatabaseMetadata {
    pub(crate) store_era_id: String,
    pub(crate) digest_key: [u8; 32],
}

/// Owns the shared database for conversation context and evidence memory.
pub struct Database {
    pub(crate) storage: Arc<Storage>,
    memory: Arc<MemoryStore>,
}

impl Database {
    /// Create a fresh database. Existing roots are never adopted or reset.
    pub fn create(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let lease = StoreLease::acquire(root)?;
        match fs::symlink_metadata(root) {
            Ok(_) => {
                return Err(DatabaseError::InvalidInput(format!(
                    "refusing to initialize an existing store root: {}",
                    root.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(DatabaseError::Io(error)),
        }
        fs::create_dir(root)?;
        let store_era_id = StoreEraId::new();
        StoreManifest::new(DATABASE_FORMAT_ID, store_era_id)?.write_new(root)?;
        Self::open_with_lease(root, lease, true)
    }

    /// Open only an existing root with the exact clean-store marker and database
    /// format without converting or modifying an older format.
    /// The outer check happens before fjall sees the path.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let lease = StoreLease::acquire(root)?;
        let allow_metadata_initialization = root_contains_only_outer_manifest(root)?;
        Self::open_with_lease(root, lease, allow_metadata_initialization)
    }

    fn open_with_lease(
        root: &Path,
        lease: StoreLease,
        allow_metadata_initialization: bool,
    ) -> Result<Self> {
        let managed = require_managed_store(root, DATABASE_FORMAT_ID)?;
        let outer_store_era_id = managed.manifest().store_era_id().as_str().to_owned();
        let era_ulid = outer_store_era_id.parse::<Ulid>().map_err(|error| {
            DatabaseError::Corrupt(format!("outer store era is not a ULID: {error}"))
        })?;
        let keyspace = Config::new(managed.canonical_root())
            .open()
            .map_err(|error| DatabaseError::Storage(error.to_string()))?;
        let context = ContextPartitions::open(&keyspace)?;
        let metadata = load_or_create_metadata(
            &keyspace,
            &context.meta,
            &outer_store_era_id,
            allow_metadata_initialization,
        )?;
        if metadata.store_era_id != outer_store_era_id {
            return Err(DatabaseError::Corrupt(format!(
                "database metadata era {} does not match outer store era {outer_store_era_id}",
                metadata.store_era_id
            )));
        }
        let records = RecordTable::open(&keyspace)?;
        let search = SearchIndex::open(&keyspace, metadata.digest_key)?;
        let storage = Arc::new(Storage {
            keyspace,
            context,
            records,
            search,
            era_id: EraId(era_ulid),
            digest_key: metadata.digest_key,
            write_lock: Mutex::new(()),
            _lease: lease,
        });
        let indexes = open_partition(&storage.keyspace, MEMORY_INDEX_PARTITION)?;
        let memory = Arc::new(MemoryStore::open(storage.clone(), indexes)?);
        Ok(Self {
            storage,
            memory,
        })
    }

    pub fn era_id(&self) -> EraId {
        self.storage.era_id
    }

    pub fn memory(&self) -> &Arc<MemoryStore> {
        &self.memory
    }
}

pub(crate) struct Storage {
    pub(crate) keyspace: Keyspace,
    pub(crate) context: ContextPartitions,
    pub(crate) records: RecordTable,
    pub(crate) search: SearchIndex,
    pub(crate) era_id: EraId,
    pub(crate) digest_key: [u8; 32],
    pub(crate) write_lock: Mutex<()>,
    _lease: StoreLease,
}

impl Storage {
    pub(crate) fn durable_batch(&self) -> fjall::Batch {
        self.keyspace.batch().durability(Some(PersistMode::SyncAll))
    }
}

fn storage_error(error: fjall::Error) -> DatabaseError {
    DatabaseError::Storage(error.to_string())
}

fn load_or_create_metadata(
    keyspace: &Keyspace,
    meta: &PartitionHandle,
    outer_store_era_id: &str,
    allow_initialization: bool,
) -> Result<DatabaseMetadata> {
    if let Some(metadata) = meta
        .get(DATABASE_METADATA_KEY)
        .map_err(storage_error)?
    {
        return Ok(serde_json::from_slice(&metadata)?);
    }
    if !allow_initialization {
        return Err(DatabaseError::Corrupt(
            "database metadata is missing from a non-pristine store".into(),
        ));
    }
    let first = Ulid::new().0.to_be_bytes();
    let second = Ulid::new().0.to_be_bytes();
    let mut digest_key = [0_u8; 32];
    digest_key[..16].copy_from_slice(&first);
    digest_key[16..].copy_from_slice(&second);
    let metadata = DatabaseMetadata {
        store_era_id: outer_store_era_id.to_owned(),
        digest_key,
    };
    let mut batch = keyspace.batch().durability(Some(PersistMode::SyncAll));
    batch.insert(meta, DATABASE_METADATA_KEY, serde_json::to_vec(&metadata)?);
    batch.commit().map_err(storage_error)?;
    Ok(metadata)
}

fn root_contains_only_outer_manifest(root: &Path) -> Result<bool> {
    let mut entries = fs::read_dir(root).map_err(DatabaseError::Io)?;
    let Some(entry) = entries.next() else {
        return Ok(false);
    };
    Ok(
        entry.map_err(DatabaseError::Io)?.file_name() == crate::store_format::STORE_MANIFEST_FILE
            && entries.next().is_none(),
    )
}

pub(crate) fn open_partition(keyspace: &Keyspace, name: &str) -> Result<PartitionHandle> {
    keyspace
        .open_partition(name, PartitionCreateOptions::default())
        .map_err(|error| DatabaseError::Storage(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ContextAccess, HistoryInput, HistoryKind, TurnKind, TurnMark};
    use crate::store_format::{inspect_store_root, StoreRootState, STORE_MANIFEST_FILE};
    use crate::{Actor, OperationId, Scope};
    use fjall::PersistMode;

    #[test]
    fn store_lifecycle_lease_and_internal_metadata_safety() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("context");
        let first_era = Database::create(&root).unwrap().era_id();
        let db = Database::open(&root).unwrap();
        assert_eq!(db.era_id(), first_era);
        assert!(root.join(STORE_MANIFEST_FILE).is_file());

        // The exclusive lease blocks a concurrent open; the outer manifest names the era.
        assert!(matches!(Database::open(&root), Err(DatabaseError::StoreFormat(StoreFormatError::Busy(_)))));
        drop(db);
        Database::open(&root).unwrap();
        match inspect_store_root(&root).unwrap().state() {
            StoreRootState::Managed(manifest) => {
                assert_eq!(manifest.format_id(), DATABASE_FORMAT_ID);
                assert_eq!(manifest.store_era_id().as_str(), first_era.to_string());
            }
            other => panic!("expected a managed store root, found {other:?}"),
        }

        // Foreign, format-mismatch, and corrupted internal metadata fail closed.
        let parent = tempfile::tempdir().unwrap();
        let empty = parent.path().join("empty");
        fs::create_dir(&empty).unwrap();
        assert!(matches!(Database::open(&empty), Err(DatabaseError::StoreFormat(_))));
        assert!(matches!(Database::create(&empty), Err(DatabaseError::InvalidInput(_))));
        let wrong = parent.path().join("wrong");
        fs::create_dir(&wrong).unwrap();
        StoreManifest::new("some-other-format", StoreEraId::new()).unwrap().write_new(&wrong).unwrap();
        assert!(matches!(Database::open(&wrong), Err(DatabaseError::StoreFormat(StoreFormatError::FormatMismatch { .. }))));
        assert_eq!(fs::read_dir(&wrong).unwrap().count(), 1);

        // Wrong internal era id & missing internal metadata fail closed.
        {
            let db = Database::open(&root).unwrap();
            let input = HistoryInput {
                sources: Vec::new(),
                session: "session".into(),
                topic_id: None,
                event_id: "metadata".into(),
                scope: Scope::Personal,
                kind: HistoryKind::UserMessage,
                turn: TurnMark::once(TurnKind::Notice),
                media_type: "text/plain".into(),
                occurred_at_ms: 10,
                expected_sequence: None,
            };
            db.context(ContextAccess::new("owner", Actor::User))
                .unwrap()
                .append_history(OperationId::new(), input, b"metadata".as_slice())
                .unwrap();
        }
        let ks = Config::new(&root).open().unwrap();
        let meta = open_partition(&ks, "context_meta_v1").unwrap();
        let foreign = DatabaseMetadata { store_era_id: Ulid::new().to_string(), digest_key: [7; 32] };
        meta.insert(DATABASE_METADATA_KEY, serde_json::to_vec(&foreign).unwrap()).unwrap();
        ks.persist(PersistMode::SyncAll).unwrap();
        drop((meta, ks));
        assert!(matches!(Database::open(&root), Err(DatabaseError::Corrupt(m)) if m.contains("database metadata era")));

        let ks = Config::new(&root).open().unwrap();
        let meta = open_partition(&ks, "context_meta_v1").unwrap();
        meta.remove(DATABASE_METADATA_KEY).unwrap();
        ks.persist(PersistMode::SyncAll).unwrap();
        drop((meta, ks));
        assert!(matches!(Database::open(&root), Err(DatabaseError::Corrupt(m)) if m.contains("database metadata")));
    }
}
