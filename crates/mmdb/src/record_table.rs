use crate::database::{open_partition, DatabaseError, Result};
use crate::{RecordState, Scope};
use fjall::{Batch, Keyspace, PartitionHandle};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use ulid::Ulid;

const CONTEXT: u8 = 0;
const EVIDENCE_MEMORY: u8 = 1;

/// A record identity in the database's common revision, head and payload tables.
pub(crate) struct RecordKey(Vec<u8>);

impl RecordKey {
    pub(crate) fn scoped(owner: &str, family: u8, id: Ulid) -> Self {
        let mut key = Self::scoped_prefix(owner, family);
        key.extend_from_slice(&id.0.to_be_bytes());
        Self(key)
    }

    pub(crate) fn scoped_prefix(owner: &str, family: u8) -> Vec<u8> {
        let mut key = vec![CONTEXT];
        key.extend_from_slice(&(owner.len() as u32).to_be_bytes());
        key.extend_from_slice(owner.as_bytes());
        key.push(family);
        key
    }

    pub(crate) fn operator(family: u8, id: Ulid) -> Self {
        let mut key = Self::operator_prefix(family).to_vec();
        key.extend_from_slice(&id.0.to_be_bytes());
        Self(key)
    }

    pub(crate) fn operator_prefix(family: u8) -> [u8; 2] {
        [EVIDENCE_MEMORY, family]
    }

    pub(crate) fn into_bytes(self) -> Vec<u8> {
        self.0
    }

    pub(crate) fn revision(self, revision: u64) -> Vec<u8> {
        let mut key = self.0;
        key.extend_from_slice(&revision.to_be_bytes());
        key
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Head {
    pub(crate) scope: Scope,
    pub(crate) state: RecordState,
    pub(crate) revision: u64,
}

pub(crate) struct RecordTable {
    revisions: PartitionHandle,
    pub(crate) heads: PartitionHandle,
    pub(crate) payloads: PartitionHandle,
}

impl RecordTable {
    pub(crate) fn open(keyspace: &Keyspace) -> Result<Self> {
        Ok(Self {
            revisions: open_partition(keyspace, "record_revisions_v1")?,
            heads: open_partition(keyspace, "record_heads_v1")?,
            payloads: open_partition(keyspace, "record_payloads_v1")?,
        })
    }

    pub(crate) fn head(&self, key: RecordKey) -> Result<Option<Head>> {
        self.read(&self.heads, key.into_bytes())
    }

    pub(crate) fn revision<T: DeserializeOwned>(
        &self,
        key: RecordKey,
        revision: u64,
    ) -> Result<Option<T>> {
        self.read(&self.revisions, key.revision(revision))
    }

    pub(crate) fn write<T: Serialize>(
        &self,
        batch: &mut Batch,
        key: RecordKey,
        revision: u64,
        value: &T,
        head: Option<&Head>,
    ) -> Result<()> {
        debug_assert!(head.is_none_or(|head| head.revision == revision));
        if let Some(head) = head {
            batch.insert(&self.heads, &key.0, serde_json::to_vec(head)?);
        }
        batch.insert(
            &self.revisions,
            key.revision(revision),
            serde_json::to_vec(value)?,
        );
        Ok(())
    }

    fn read<T: DeserializeOwned>(
        &self,
        partition: &PartitionHandle,
        key: Vec<u8>,
    ) -> Result<Option<T>> {
        partition
            .get(key)
            .map_err(|error| DatabaseError::Storage(error.to_string()))?
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|error| DatabaseError::Corrupt(error.to_string()))
            })
            .transpose()
    }
}
