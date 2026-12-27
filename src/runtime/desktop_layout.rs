//! One opaque desktop preference per data root, independent of sessions.
use super::control_events::ControlEvents;
use crate::daemon::protocol::DaemonEventPayload;
use miumiu_contracts::desktop_layout::{DesktopLayout, LayoutFormat, PutDesktopLayout};
use mmdb::{StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

const NAMESPACE: &str = "runtime.desktop_layout_v1";
const KEY: &[u8] = b"main";
const MAX_VALUE_BYTES: usize = 256 * 1024;
// Leave room under serde_json's recursion limit for both the layout and MMDB envelopes.
const MAX_VALUE_DEPTH: usize = 64;

#[derive(Serialize, Deserialize)]
struct StoredLayout {
    format: LayoutFormat,
    value: Value,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum LayoutError {
    #[error("desktop layout not found")]
    Missing,
    #[error("desktop layout revision conflict")]
    Conflict(u64),
    #[error("desktop layout exceeds 256 KiB")]
    TooLarge,
    #[error("desktop layout exceeds {MAX_VALUE_DEPTH} nested containers")]
    TooDeep,
    #[error(transparent)]
    Storage(#[from] mmdb::core::Error),
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
}

fn validate_depth(value: &Value) -> Result<(), LayoutError> {
    let mut pending = vec![(value, 0)];
    while let Some((node, depth)) = pending.pop() {
        if depth == MAX_VALUE_DEPTH && (node.is_array() || node.is_object()) {
            return Err(LayoutError::TooDeep);
        }
        match node {
            Value::Array(items) => pending.extend(items.iter().map(|item| (item, depth + 1))),
            Value::Object(fields) => pending.extend(fields.values().map(|item| (item, depth + 1))),
            _ => {}
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct DesktopLayoutStore {
    state: Arc<StateStore>,
    events: ControlEvents,
}

impl DesktopLayoutStore {
    pub(crate) fn new(state: Arc<StateStore>, events: ControlEvents) -> Self {
        Self { state, events }
    }

    pub(crate) fn get(&self) -> Result<DesktopLayout, LayoutError> {
        let row = self.state.get(NAMESPACE, KEY)?.ok_or(LayoutError::Missing)?;
        let StoredLayout { format, value } = serde_json::from_value(row.value)?;
        Ok(DesktopLayout { format, value, revision: row.revision })
    }

    pub(crate) fn put(&self, request: PutDesktopLayout) -> Result<u64, LayoutError> {
        let PutDesktopLayout { format, value, expected_revision } = request;
        if serde_json::to_vec(&value)?.len() > MAX_VALUE_BYTES {
            return Err(LayoutError::TooLarge);
        }
        validate_depth(&value)?;
        self.commit(StateMutation::Put {
            key: KEY.to_vec(),
            value: serde_json::to_value(StoredLayout { format, value })?,
            expected_revision: Some(expected_revision),
        })
    }

    pub(crate) fn delete(&self, expected: u64) -> Result<u64, LayoutError> {
        // MMDB would accept a delete of an absent key at revision zero.
        if expected == 0 {
            return Err(LayoutError::Conflict(self.get()?.revision));
        }
        match self.commit(StateMutation::Delete {
            key: KEY.to_vec(),
            expected_revision: Some(expected),
        }) {
            Err(LayoutError::Conflict(0)) => Err(LayoutError::Missing),
            result => result,
        }
    }

    fn commit(&self, mutation: StateMutation) -> Result<u64, LayoutError> {
        let revision = self.state.apply_one(NAMESPACE, mutation).map_err(|error| match error {
            mmdb::core::Error::StateRevisionConflict { actual, .. } => LayoutError::Conflict(actual),
            other => LayoutError::Storage(other),
        })?;
        self.events.emit(DaemonEventPayload::DesktopLayoutChanged { revision });
        Ok(revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::store::{open_state_store, RuntimeStore};
    use serde_json::json;

    #[test]
    fn size_limit_counts_serialized_value_bytes_and_failed_writes_are_silent() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(open_state_store(dir.path().join("state")).unwrap());
        let events = ControlEvents::new(Arc::new(RuntimeStore::new(state.clone())));
        let mut changes = events.subscribe();
        let store = DesktopLayoutStore::new(state, events);
        let request = |bytes| PutDesktopLayout {
            format: LayoutFormat::try_from("future.v2".to_owned()).unwrap(),
            expected_revision: 0,
            value: json!("x".repeat(bytes - 2usize)),
        };
        assert!(matches!(store.put(request(MAX_VALUE_BYTES + 1)), Err(LayoutError::TooLarge)));
        assert!(matches!(store.get(), Err(LayoutError::Missing)));
        assert_eq!(store.put(request(MAX_VALUE_BYTES)).unwrap(), 1);
        assert!(matches!(changes.try_recv(), Ok(DaemonEventPayload::DesktopLayoutChanged { revision: 1 })));
        assert_eq!(store.get().unwrap().revision, 1);
        assert!(matches!(store.put(request(10)), Err(LayoutError::Conflict(1))));
        assert!(changes.is_empty());
    }
}
