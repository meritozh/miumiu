use crate::core::{Error, Result};
use crate::store_format::{
    inspect_store_root, require_managed_store, StoreFormatDescriptor, StoreFormatError, StoreLease,
    StoreRootState,
};
use fjall::{KeyspaceCreateOptions, PersistMode};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::{fs, io};

const STATE_KEYSPACE: &str = "app_state_v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StateEntry {
    pub key: Vec<u8>,
    pub value: Value,
    pub revision: u64,
    pub updated_at_ms: i64,
}

/// A bounded physical scan. An empty page with a cursor still made progress
/// through deleted records and must not be interpreted as the end of a scan.
#[derive(Debug, Clone)]
pub struct StatePage {
    pub entries: Vec<StateEntry>,
    pub next_after: Option<Vec<u8>>,
    pub examined: usize,
}

#[derive(Debug, Clone)]
pub enum StateMutation {
    Put { key: Vec<u8>, value: Value, expected_revision: Option<u64> },
    Delete { key: Vec<u8>, expected_revision: Option<u64> },
}

/// One state mutation together with its namespace.
/// Committed as one fjall write batch across namespaces.
#[derive(Debug, Clone)]
pub struct NamespacedStateMutation {
    namespace: String,
    mutation: StateMutation,
}

impl NamespacedStateMutation {
    pub fn new(namespace: impl Into<String>, mutation: StateMutation) -> Self {
        Self { namespace: namespace.into(), mutation }
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredValue {
    value: Value,
    revision: u64,
    updated_at_ms: i64,
    #[serde(default)]
    deleted: bool,
}

pub struct StateStore {
    tenant: u32,
    engine: fjall::Database,
    keyspace: fjall::Keyspace,
    write_lock: Mutex<()>,
    _lease: Option<StoreLease>,
}

impl StateStore {
    /// Open an operational state store in its own physical root.
    pub fn open_path(
        path: impl AsRef<Path>,
        tenant: u32,
        format: &StoreFormatDescriptor,
    ) -> Result<Self> {
        let path = path.as_ref();
        let lease = StoreLease::acquire(path).map_err(fmt_err)?;
        match fs::symlink_metadata(path) {
            Ok(_) => {
                if matches!(inspect_store_root(path).map_err(fmt_err)?.state(), StoreRootState::Empty) {
                    format.new_manifest().map_err(fmt_err)?.write_new(path).map_err(fmt_err)?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(path)?;
                format.new_manifest().map_err(fmt_err)?.write_new(path).map_err(fmt_err)?;
            }
            Err(error) => return Err(Error::Io(error)),
        }
        let managed = require_managed_store(path, format.format_id()).map_err(fmt_err)?;
        let engine = fjall::Database::builder(managed.canonical_root())
            .open()
            .map_err(|e| Error::Storage(e.to_string()))?;
        let keyspace = engine
            .keyspace(STATE_KEYSPACE, KeyspaceCreateOptions::default)
            .map_err(|e| Error::Storage(e.to_string()))?;
        Ok(Self { tenant, engine, keyspace, write_lock: Mutex::new(()), _lease: Some(lease) })
    }

    pub fn get(&self, namespace: &str, key: impl AsRef<[u8]>) -> Result<Option<StateEntry>> {
        let storage_key = state_key(self.tenant, namespace, key.as_ref())?;
        Ok(self
            .get_stored(&storage_key)?
            .filter(|stored| !stored.deleted)
            .map(|stored| StateEntry {
                key: key.as_ref().to_vec(),
                value: stored.value,
                revision: stored.revision,
                updated_at_ms: stored.updated_at_ms,
            }))
    }

    pub fn put(&self, namespace: &str, key: impl AsRef<[u8]>, value: Value) -> Result<u64> {
        self.apply_one(namespace, StateMutation::Put {
            key: key.as_ref().to_vec(), value, expected_revision: None,
        })
    }

    /// Return the committed revision, including for deletes and creates after a tombstone.
    pub fn apply_one(&self, namespace: &str, mutation: StateMutation) -> Result<u64> {
        let _guard = self.write_lock.lock();
        self.apply_namespaced_locked(vec![NamespacedStateMutation::new(namespace, mutation)])
    }

    pub fn apply(&self, namespace: &str, mutations: Vec<StateMutation>) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.apply_namespaced_locked(
            mutations.into_iter().map(|m| NamespacedStateMutation::new(namespace, m)).collect(),
        )?;
        Ok(())
    }

    /// Atomically apply mutations spanning multiple namespaces after validating all CAS preconditions.
    pub fn apply_namespaced(&self, mutations: Vec<NamespacedStateMutation>) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.apply_namespaced_locked(mutations)?;
        Ok(())
    }

    pub fn confirm_durable(&self) -> Result<()> {
        let _guard = self.write_lock.lock();
        self.engine
            .persist(PersistMode::SyncAll)
            .map_err(|e| Error::Storage(e.to_string()))
    }

    pub fn scan_prefix(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
        limit: usize,
    ) -> Result<Vec<StateEntry>> {
        self.scan_prefix_after(namespace, prefix, None, limit)
    }

    pub fn scan_prefix_after(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
        after_exclusive: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<StateEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.scan_page_after(namespace, prefix, after_exclusive, limit, usize::MAX)
            .map(|page| page.entries)
    }

    /// Scan at most `max_examined` physical records after the cursor and return
    /// at most `limit` live entries.
    pub fn scan_page_after(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
        after_exclusive: Option<&[u8]>,
        limit: usize,
        max_examined: usize,
    ) -> Result<StatePage> {
        if limit == 0 || max_examined == 0 {
            return Err(Error::InvalidArgument("state page budgets must be positive".into()));
        }
        let prefix = prefix.as_ref();
        if after_exclusive.is_some_and(|cursor| !cursor.starts_with(prefix)) {
            return Err(Error::InvalidArgument(
                "state scan cursor is outside the requested prefix".into(),
            ));
        }
        let ns_prefix = namespace_prefix(self.tenant, namespace)?;
        let storage_prefix = state_key(self.tenant, namespace, prefix)?;
        let after_storage = after_exclusive
            .map(|cursor| state_key(self.tenant, namespace, cursor))
            .transpose()?;
        let start = after_storage.clone().unwrap_or_else(|| storage_prefix.clone());

        let mut page = StatePage { entries: Vec::new(), next_after: None, examined: 0 };
        for item in self.keyspace.range(start..) {
            let (key, value) = item.into_inner().map_err(|e| Error::Storage(e.to_string()))?;
            if !key.starts_with(&storage_prefix) {
                break;
            }
            if after_storage.as_ref().is_some_and(|cursor| key.as_ref() <= cursor.as_slice()) {
                continue;
            }
            page.examined += 1;
            let stored: StoredValue = serde_json::from_slice(&value)?;
            let logical_key = key[ns_prefix.len()..].to_vec();
            if !stored.deleted {
                page.entries.push(StateEntry {
                    key: logical_key.clone(),
                    value: stored.value,
                    revision: stored.revision,
                    updated_at_ms: stored.updated_at_ms,
                });
            }
            if page.entries.len() >= limit || page.examined >= max_examined {
                page.next_after = Some(logical_key);
                break;
            }
        }
        Ok(page)
    }

    pub fn replace_prefix(
        &self,
        namespace: &str,
        prefix: impl AsRef<[u8]>,
        entries: Vec<(Vec<u8>, Value)>,
    ) -> Result<()> {
        let prefix = prefix.as_ref();
        let mut keys = HashSet::with_capacity(entries.len());
        for (key, _) in &entries {
            if !key.starts_with(prefix) {
                return Err(Error::InvalidArgument(
                    "replacement state key is outside the requested prefix".into(),
                ));
            }
            if !keys.insert(key.clone()) {
                return Err(Error::InvalidArgument("duplicate replacement state key".into()));
            }
        }
        let _guard = self.write_lock.lock();
        let existing = self.scan_prefix(namespace, prefix, usize::MAX)?;
        let mut mutations: Vec<_> = existing
            .into_iter()
            .filter(|e| !keys.contains(&e.key))
            .map(|e| NamespacedStateMutation::new(
                namespace,
                StateMutation::Delete { key: e.key, expected_revision: None },
            ))
            .collect();
        mutations.extend(entries.into_iter().map(|(key, value)| {
            NamespacedStateMutation::new(
                namespace,
                StateMutation::Put { key, value, expected_revision: None },
            )
        }));
        self.apply_namespaced_locked(mutations)?;
        Ok(())
    }

    fn apply_namespaced_locked(&self, mutations: Vec<NamespacedStateMutation>) -> Result<u64> {
        let mut prepared = Vec::with_capacity(mutations.len());
        let mut seen = HashSet::with_capacity(mutations.len());
        for NamespacedStateMutation { namespace, mutation } in mutations {
            let (key, expected_revision) = match &mutation {
                StateMutation::Put { key, expected_revision, .. }
                | StateMutation::Delete { key, expected_revision } => (key, expected_revision),
            };
            let storage_key = state_key(self.tenant, &namespace, key)?;
            if !seen.insert(storage_key.clone()) {
                return Err(Error::InvalidArgument("duplicate state key in batch".into()));
            }
            let current = self.get_stored(&storage_key)?;
            if let Some(expected) = expected_revision {
                // A deleted key is absent to readers (`get` hides tombstones), so a
                // create-if-absent (`Some(0)`) must succeed on it. The next revision still
                // continues from the tombstone, so a writer holding a pre-delete revision
                // keeps conflicting.
                let actual = current.as_ref().filter(|e| !e.deleted).map_or(0, |e| e.revision);
                if actual != *expected {
                    return Err(Error::StateRevisionConflict {
                        namespace,
                        key: key.clone(),
                        expected: *expected,
                        actual,
                    });
                }
            }
            prepared.push((storage_key, current, mutation));
        }

        let now = crate::now_ms();
        let mut last_revision = 0;
        let mut batch = self.engine.batch().durability(Some(PersistMode::SyncAll));
        for (storage_key, current, mutation) in prepared {
            let revision = current.map_or(1, |e| e.revision.saturating_add(1));
            last_revision = revision;
            let (value, deleted) = match mutation {
                StateMutation::Put { value, .. } => (value, false),
                StateMutation::Delete { .. } => (Value::Null, true),
            };
            batch.insert(
                &self.keyspace,
                storage_key,
                serde_json::to_vec(&StoredValue { value, revision, updated_at_ms: now, deleted })?,
            );
        }
        batch.commit().map_err(|e| Error::Storage(e.to_string()))?;
        Ok(last_revision)
    }

    fn get_stored(&self, key: &[u8]) -> Result<Option<StoredValue>> {
        self.keyspace
            .get(key)
            .map_err(|e| Error::Storage(e.to_string()))?
            .map(|value| serde_json::from_slice(&value).map_err(Into::into))
            .transpose()
    }
}

fn fmt_err(error: StoreFormatError) -> Error {
    Error::Storage(error.to_string())
}

fn namespace_prefix(tenant: u32, namespace: &str) -> Result<Vec<u8>> {
    let len = u16::try_from(namespace.len())
        .map_err(|_| Error::InvalidArgument("state namespace is too long".into()))?;
    let mut prefix = Vec::with_capacity(6 + namespace.len());
    prefix.extend_from_slice(&tenant.to_be_bytes());
    prefix.extend_from_slice(&len.to_be_bytes());
    prefix.extend_from_slice(namespace.as_bytes());
    Ok(prefix)
}

fn state_key(tenant: u32, namespace: &str, key: &[u8]) -> Result<Vec<u8>> {
    let mut output = namespace_prefix(tenant, namespace)?;
    let encoded_len = output
        .len()
        .checked_add(key.len())
        .ok_or_else(|| Error::InvalidArgument("state key is too long".into()))?;
    if encoded_len > u16::MAX as usize {
        return Err(Error::InvalidArgument("encoded state key exceeds 65535 bytes".into()));
    }
    output.extend_from_slice(key);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_state(dir: &Path, tenant: u32, fmt: &str) -> StateStore {
        StateStore::open_path(dir.join("state"), tenant, &StoreFormatDescriptor::new(fmt).unwrap()).unwrap()
    }

    #[test]
    fn round_trip_cas_delete_recreate_and_replace_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), 0, "state-test-v1");
        assert_eq!(state.put("chat", b"session/a", json!({"title": "A"})).unwrap(), 1);
        assert_eq!(state.put("chat", b"session/a", json!({"title": "B"})).unwrap(), 2);
        assert_eq!(state.get("chat", b"session/a").unwrap().unwrap().value, json!({"title": "B"}));

        state.apply("chat", vec![
            StateMutation::Put { key: b"msg/1".to_vec(), value: json!("one"), expected_revision: Some(0) },
            StateMutation::Put { key: b"msg/2".to_vec(), value: json!("two"), expected_revision: Some(0) },
        ]).unwrap();
        assert_eq!(state.scan_prefix("chat", b"msg/", usize::MAX).unwrap().len(), 2);

        state.replace_prefix("chat", b"msg/", vec![(b"msg/3".to_vec(), json!("three"))]).unwrap();
        let messages = state.scan_prefix("chat", b"msg/", usize::MAX).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].value, json!("three"));

        assert!(state.replace_prefix("chat", b"msg/", vec![(b"other".to_vec(), json!(1))]).is_err());

        assert_eq!(state.put("cas", b"k", json!("v1")).unwrap(), 1);
        state.apply("cas", vec![StateMutation::Delete { key: b"k".to_vec(), expected_revision: Some(1) }]).unwrap();
        assert!(state.get("cas", b"k").unwrap().is_none());
        assert_eq!(state.put("cas", b"k", json!("v2")).unwrap(), 3);
        let stale = state.apply("cas", vec![StateMutation::Put { key: b"k".to_vec(), value: json!("bad"), expected_revision: Some(1) }]).unwrap_err();
        assert!(stale.to_string().contains("revision conflict"));

        // Create-if-absent works again after a delete; a writer holding the pre-delete
        // revision still conflicts.
        let put = |expected| StateMutation::Put { key: b"absent".to_vec(), value: json!("v"), expected_revision: expected };
        state.apply("cas", vec![put(Some(0))]).unwrap();
        state.apply("cas", vec![StateMutation::Delete { key: b"absent".to_vec(), expected_revision: Some(1) }]).unwrap();
        assert_eq!(state.apply_one("cas", put(Some(0))).unwrap(), 3);
        assert_eq!(state.get("cas", b"absent").unwrap().unwrap().revision, 3);
        assert!(state.apply("cas", vec![put(Some(1))]).unwrap_err().to_string().contains("revision conflict"));
        state.apply("cas", vec![put(Some(3))]).unwrap();
    }

    #[test]
    fn prefix_cursor_physical_page_budget_and_ff_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), 0, "state-page-v1");
        state.apply("q", (0..12).map(|n| StateMutation::Put {
            key: format!("job/{n:02}").into_bytes(), value: json!(n), expected_revision: Some(0),
        }).collect()).unwrap();
        state.apply("q", (0..10).map(|n| StateMutation::Delete {
            key: format!("job/{n:02}").into_bytes(), expected_revision: Some(1),
        }).collect()).unwrap();
        state.put("q", "other/1", json!(99)).unwrap();

        let first = state.scan_page_after("q", "job/", None, 2, 3).unwrap();
        assert!(first.entries.is_empty() && first.examined == 3);
        let mut cursor = first.next_after;
        let mut values = Vec::new();
        loop {
            let page = state.scan_page_after("q", "job/", cursor.as_deref(), 2, 3).unwrap();
            assert!(page.examined <= 3);
            values.extend(page.entries.into_iter().map(|e| e.value));
            cursor = page.next_after;
            if cursor.is_none() { break; }
        }
        assert_eq!(values, vec![json!(10), json!(11)]);
        assert!(state.scan_prefix_after("q", b"job/", Some(b"other/1"), 2).is_err());

        let ff = vec![0xff; 512];
        state.put("binary", &ff, json!("v")).unwrap();
        assert_eq!(state.scan_prefix("binary", [], usize::MAX).unwrap().len(), 1);
        state.replace_prefix("binary", [], Vec::new()).unwrap();
        assert!(state.get("binary", &ff).unwrap().is_none());
    }

    #[test]
    fn namespaced_batch_atomicity_and_key_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path(), 0, "batch-test-v1");
        state.put("turns", b"run/1", json!({"s": "running"})).unwrap();
        state.apply_namespaced(vec![
            NamespacedStateMutation::new("turns", StateMutation::Put {
                key: b"run/1".to_vec(), value: json!({"s": "done"}), expected_revision: Some(1),
            }),
            NamespacedStateMutation::new("outbox", StateMutation::Put {
                key: b"run/1".to_vec(), value: json!({"s": "pending"}), expected_revision: Some(0),
            }),
        ]).unwrap();
        assert_eq!(state.get("outbox", b"run/1").unwrap().unwrap().value, json!({"s": "pending"}));

        let conflict = state.apply_namespaced(vec![
            NamespacedStateMutation::new("turns", StateMutation::Put {
                key: b"run/1".to_vec(), value: json!({"s": "err"}), expected_revision: Some(1),
            }),
            NamespacedStateMutation::new("outbox", StateMutation::Put {
                key: b"run/2".to_vec(), value: json!(1), expected_revision: Some(0),
            }),
        ]).unwrap_err();
        assert!(conflict.to_string().contains("revision conflict"));
        assert!(state.get("outbox", b"run/2").unwrap().is_none());

        assert!(state.apply("dup", vec![
            StateMutation::Put { key: b"k".to_vec(), value: json!(1), expected_revision: Some(0) },
            StateMutation::Put { key: b"k".to_vec(), value: json!(2), expected_revision: Some(0) },
        ]).unwrap_err().to_string().contains("duplicate state key"));
        assert!(state.put("n", vec![0; 65_529], json!(1)).unwrap_err().to_string().contains("65535"));
    }

    #[test]
    fn reopen_lease_exclusion_format_mismatch_and_tenant_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let fmt_a = StoreFormatDescriptor::new("alpha-state-v1").unwrap();
        let fmt_b = StoreFormatDescriptor::new("beta-state-v1").unwrap();
        let root = dir.path().join("runtime");
        {
            let s1 = StateStore::open_path(&root, 1, &fmt_a).unwrap();
            assert!(StateStore::open_path(&root, 1, &fmt_a).is_err());
            s1.put("chat", b"session", json!("one")).unwrap();
        }
        assert!(StateStore::open_path(&root, 1, &fmt_b).is_err());
        let s2 = StateStore::open_path(&root, 2, &fmt_a).unwrap();
        assert!(s2.get("chat", b"session").unwrap().is_none());
        drop(s2);
        let s1 = StateStore::open_path(&root, 1, &fmt_a).unwrap();
        assert_eq!(s1.get("chat", b"session").unwrap().unwrap().value, json!("one"));
    }
}
