//! Small local retry journal. A prepared message is synced before HTTP starts;
//! reopening can retrieve its receipt but never automatically resubmits it.
use crate::daemon::client::ChatSubmission;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io::Write, path::PathBuf};
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_REQUESTS: usize = 32;
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct SavedRequest {
    pub session: String,
    pub request: ChatSubmission,
    pub draft_revision: u64,
    pub accepted: bool,
    pub request_id: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Journal {
    version: u32,
    last_session: Option<String>,
    requests: Vec<SavedRequest>,
}
pub(super) struct Outbox {
    path: PathBuf,
    pub last_session: Option<String>,
    pub requests: HashMap<String, SavedRequest>,
}
impl Outbox {
    pub fn open(root: &str) -> anyhow::Result<Self> {
        let path = PathBuf::from(root).join("desktop-outbox-v1.json");
        let mut this = Self {
            path,
            last_session: None,
            requests: HashMap::new(),
        };
        if this.path.exists() {
            let metadata = std::fs::symlink_metadata(&this.path)?;
            anyhow::ensure!(
                metadata.is_file() && metadata.len() <= MAX_BYTES as u64,
                "invalid desktop retry journal"
            );
            let journal: Journal = serde_json::from_slice(&std::fs::read(&this.path)?)?;
            anyhow::ensure!(
                journal.version == 1 && journal.requests.len() <= MAX_REQUESTS,
                "unsupported desktop retry journal"
            );
            this.last_session = journal.last_session;
            this.requests = journal
                .requests
                .into_iter()
                .map(|r| (r.session.clone(), r))
                .collect();
        }
        Ok(this)
    }
    pub fn remember(&mut self, request: SavedRequest) -> anyhow::Result<()> {
        let key = request.session.clone();
        let previous = self.requests.insert(key.clone(), request);
        if let Err(error) = self.sync() {
            match previous {
                Some(v) => {
                    self.requests.insert(key, v);
                }
                None => {
                    self.requests.remove(&key);
                }
            }
            return Err(error);
        }
        Ok(())
    }
    pub fn forget(&mut self, session: &str) -> anyhow::Result<()> {
        let previous = self.requests.remove(session);
        if let Err(error) = self.sync() {
            if let Some(v) = previous {
                self.requests.insert(session.into(), v);
            }
            return Err(error);
        }
        Ok(())
    }
    pub fn sync(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.requests.len() <= MAX_REQUESTS,
            "too many unresolved messages; retrieve their receipts first"
        );
        let journal = Journal {
            version: 1,
            last_session: self.last_session.clone(),
            requests: self.requests.values().cloned().collect(),
        };
        let bytes = serde_json::to_vec(&journal)?;
        anyhow::ensure!(bytes.len() <= MAX_BYTES, "pending message storage is full");
        let temporary = self
            .path
            .with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &self.path)?;
            std::fs::File::open(self.path.parent().expect("root"))?.sync_all()?;
            anyhow::Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temporary);
        }
        result
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_journal_preserves_exact_prepared_identity_across_restart_and_rejects_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        let mut outbox = Outbox::open(root).unwrap();
        let request = ChatSubmission::new("原文".into(), "reference plus original".into());
        outbox
            .remember(SavedRequest {
                session: "one".into(),
                request: request.clone(),
                draft_revision: 4,
                accepted: false,
                request_id: None,
            })
            .unwrap();
        let mut reopened = Outbox::open(root).unwrap();
        assert_eq!(
            reopened.requests["one"].request.message_id,
            request.message_id
        );
        assert_eq!(
            reopened.requests["one"].request.model_message,
            request.model_message
        );
        let mut too_large = reopened.requests["one"].clone();
        too_large.request.model_message = "x".repeat(MAX_BYTES);
        assert!(reopened.remember(too_large).is_err());
        assert_eq!(
            reopened.requests["one"].request.model_message,
            request.model_message
        );
        reopened.forget("one").unwrap();
        assert!(Outbox::open(root).unwrap().requests.is_empty());
    }
}
