//! CAS layout for projects and UI. A row is a big-endian revision followed
//! by one JSON value. An empty tail is a tombstone, distinct from JSON null.
use super::*;
use serde_json::Value;

#[derive(Clone, Copy)]
pub enum SettingKey<'a> {
    Project(&'a str),
    Ui(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Setting {
    pub revision: u64,
    pub value: Value,
}

impl Storage {
    fn setting_address(&self, key: SettingKey<'_>) -> Result<(&Space, Digest)> {
        let (space, name) = match key {
            SettingKey::Project(id) => (&self.spaces.projects, id),
            SettingKey::Ui(name) => (&self.spaces.ui, name),
        };
        if name.is_empty() {
            return Err(StoreError::Invalid("empty setting key"));
        }
        let digest = blake3::keyed_hash(&self.identity.digest_key, name.as_bytes());
        Ok((space, *digest.as_bytes()))
    }
}

fn row(bytes: &[u8]) -> Result<(u64, &[u8])> {
    let (prefix, value) = bytes
        .split_at_checked(8)
        .ok_or(StoreError::Corrupt("short setting"))?;
    let revision = u64::from_be_bytes(fixed(prefix)?);
    if revision == 0 {
        return Err(StoreError::Corrupt("invalid setting revision"));
    }
    Ok((revision, value))
}

impl ReadView {
    pub fn setting(&self, key: SettingKey<'_>) -> Result<Option<Setting>> {
        let (space, digest) = self.storage.setting_address(key)?;
        let Some(raw) = self.snapshot.get(space, digest)? else {
            return Ok(None);
        };
        let (revision, bytes) = row(&raw)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(Setting {
            revision,
            value: decode(bytes)?,
        }))
    }
}

impl Store {
    /// The committer compares against zero for absence. Deleting a row
    /// hides it but preserves its revision so a stale writer cannot update
    /// a recreated row. Returns the global cursor and the new row revision.
    pub fn commit_setting(
        &self,
        key: SettingKey<'_>,
        expected_revision: u64,
        value: Option<&Value>,
    ) -> Result<(CommitCursor, u64)> {
        let (space, digest) = self.0.setting_address(key)?;
        let mut tx = self
            .0
            .engine
            .write_tx()
            .durability(Some(PersistMode::SyncAll));
        let raw = tx.get(space, digest)?;
        let (previous, bytes) = raw.as_deref().map(row).transpose()?.unwrap_or_default();
        let visible = if bytes.is_empty() { 0 } else { previous };
        if expected_revision != visible {
            return Err(StoreError::SettingConflict { current: visible });
        }
        let revision = previous
            .checked_add(1)
            .ok_or(StoreError::Invalid("setting revision exhausted"))?;
        let mut encoded = revision.to_be_bytes().to_vec();
        if let Some(value) = value {
            serde_json::to_writer(&mut encoded, value)?;
        }
        tx.insert(space, digest, encoded);
        let cursor = self.0.spaces.reserve_cursor(&mut tx)?;
        tx.commit()?;
        Ok((cursor, revision))
    }
}
