//! CAS layout for projects and UI. A row is a big-endian revision followed
//! by one JSON value. An empty tail is a tombstone, distinct from JSON null.
use super::*;
use serde_json::Value;

pub(super) fn title_key(id: SessionId) -> Vec<u8> {
    [b"title/".as_slice(), id.0.as_bytes()].concat()
}

impl ReadView {
    pub fn title(&self, id: SessionId) -> Result<Option<String>> {
        get(&self.snapshot, &self.storage.spaces.meta, title_key(id))
    }
}

impl Store {
    /// A label never changes a prompt or the actor's expected version.
    pub fn commit_title(&self, id: SessionId, title: Option<&str>) -> Result<CommitCursor> {
        let spaces = &self.0.spaces;
        let mut tx = self
            .0
            .engine
            .write_tx()
            .durability(Some(PersistMode::SyncAll));
        spaces.session(&tx, id)?.ok_or(StoreError::Gone)?;
        match title {
            Some(label) if label.trim().is_empty() => {
                return Err(StoreError::Invalid("empty title"))
            }
            Some(label) => tx.insert(&spaces.meta, title_key(id), serde_json::to_vec(label)?),
            None => tx.remove(&spaces.meta, title_key(id)),
        }
        spaces.retitle(&mut tx, id, title)?;
        let next = spaces.reserve_cursor(&mut tx)?;
        spaces.update_hints(&mut tx, |h| h.sessions = next)?;
        tx.commit()?;
        Ok(next)
    }
}

#[derive(Clone, Copy)]
pub enum SettingKey<T = String> {
    Project(T),
    Ui(T),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Setting {
    pub revision: u64,
    pub value: Value,
}

impl Storage {
    fn setting_address(&self, key: &SettingKey<impl AsRef<str>>) -> Result<(&Space, Digest)> {
        let (space, name) = match key {
            SettingKey::Project(id) => (&self.spaces.projects, id),
            SettingKey::Ui(name) => (&self.spaces.ui, name),
        };
        let name = name.as_ref();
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
    pub fn setting(&self, key: SettingKey<impl AsRef<str>>) -> Result<Option<Setting>> {
        let (space, digest) = self.storage.setting_address(&key)?;
        let Some(raw) = self.snapshot.get(space, digest)? else {
            return Ok(None);
        };
        decode_setting(&raw)
    }

    /// Project values include their public IDs. Never expose the keyed hashes.
    pub fn projects(&self) -> impl Iterator<Item = Result<Setting>> + '_ {
        self.snapshot
            .iter(&self.storage.spaces.projects)
            .map(|item| decode_setting(&item.value()?))
            .filter_map(Result::transpose)
    }
}

fn decode_setting(raw: &[u8]) -> Result<Option<Setting>> {
    let (revision, bytes) = row(raw)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    Ok(Some(Setting {
        revision,
        value: decode(bytes)?,
    }))
}

impl Store {
    /// The committer compares against zero for absence. Deleting a row
    /// hides it but preserves its revision so a stale writer cannot update
    /// a recreated row. Returns the global cursor and the new row revision.
    pub fn commit_setting(
        &self,
        key: SettingKey<impl AsRef<str>>,
        expected_revision: u64,
        value: Option<&Value>,
    ) -> Result<(CommitCursor, u64)> {
        let (space, digest) = self.0.setting_address(&key)?;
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
        self.0.spaces.update_hints(&mut tx, |h| match key {
            SettingKey::Project(_) => h.projects = cursor,
            SettingKey::Ui(_) => h.ui = cursor,
        })?;
        tx.commit()?;
        Ok((cursor, revision))
    }
}
