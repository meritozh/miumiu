//! Frozen, root/store-bound button submissions. Opening this journal authorizes
//! receipt lookup only; replay always requires another explicit user action.
use crate::work::*;
use miumiu_core::WorkId;
use mmdb::native_memory::OperationId;
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

const MAX_RECORDS: usize = 32;
const MAX_BYTES: u64 = 4 * 1024 * 1024;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "request", rename_all = "snake_case")]
pub(super) enum Submission {
    Create(WorkCreateRequest),
    Command {
        work_id: WorkId,
        body: WorkCommandRequest,
    },
}
impl Submission {
    pub fn semantic_key(&self) -> String {
        let mut value = serde_json::to_value(self).expect("typed work request");
        match self {
            Self::Create(_) => value["request"]["operation_id"] = serde_json::Value::Null,
            Self::Command { .. } => {
                value["request"]["body"]["operation_id"] = serde_json::Value::Null
            }
        }
        value.to_string()
    }
    pub fn set_operation(&mut self, id: OperationId) {
        match self {
            Self::Create(body) => body.operation_id = id,
            Self::Command { body, .. } => body.operation_id = id,
        }
    }
    pub fn operation(&self) -> OperationId {
        match self {
            Self::Create(r) => r.operation_id,
            Self::Command { body, .. } => body.operation_id,
        }
    }
    pub fn work(&self) -> Option<WorkId> {
        match self {
            Self::Create(_) => None,
            Self::Command { work_id, .. } => Some(*work_id),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PendingOperation {
    pub store_identity: String,
    #[serde(default)]
    pub minimum_change_cursor: u64,
    pub draft_key: String,
    pub request: Submission,
    pub outcome: Option<WorkOperationStatus>,
    /// Persisted: acknowledging a replacement/rewound store must never make an
    /// old uncertain command eligible for replay against that new history.
    #[serde(default)]
    pub quarantined: bool,
    #[serde(skip)]
    pub busy: bool,
    #[serde(skip)]
    pub error: Option<String>,
}
impl PendingOperation {
    pub fn terminal(&self) -> bool {
        matches!(
            self.outcome,
            Some(WorkOperationStatus::Accepted { .. } | WorkOperationStatus::Rejected { .. })
        )
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Journal {
    version: u32,
    root: PathBuf,
    records: Vec<PendingOperation>,
    #[serde(default)]
    observed: Option<WorkSync>,
}
#[derive(Clone)]
pub(super) struct Outbox {
    path: PathBuf,
    journal: Journal,
}
impl Outbox {
    pub fn open(root: &str) -> anyhow::Result<Self> {
        let root = Path::new(root).canonicalize()?;
        let path = root.join("desktop-work-outbox-v1.json");
        let journal = if path.exists() {
            let metadata = std::fs::symlink_metadata(&path)?;
            anyhow::ensure!(
                metadata.is_file() && metadata.len() <= MAX_BYTES,
                "工作待查回记录无效"
            );
            let journal: Journal = serde_json::from_slice(&std::fs::read(&path)?)?;
            anyhow::ensure!(
                journal.version == 1
                    && journal.records.len() <= MAX_RECORDS
                    && journal.root == root,
                "工作待查回记录属于其他目录或版本"
            );
            journal
        } else {
            Journal {
                version: 1,
                root,
                records: Vec::new(),
                observed: None,
            }
        };
        Ok(Self { path, journal })
    }
    pub fn records(&self) -> &[PendingOperation] {
        &self.journal.records
    }
    pub fn observed(&self) -> Option<&WorkSync> {
        self.journal.observed.as_ref()
    }
    pub fn observe(&mut self, sync: &WorkSync, reset: bool) -> anyhow::Result<()> {
        if !reset && self.journal.observed.as_ref() == Some(sync) {
            return Ok(());
        }
        let mut next = self.clone();
        next.journal.observed = Some(sync.clone());
        if reset {
            for record in &mut next.journal.records {
                if !record.terminal() {
                    record.quarantined = true;
                    record.busy = false;
                }
            }
        }
        next.sync()?;
        *self = next;
        Ok(())
    }
    pub fn remember(&mut self, mut operation: PendingOperation) -> anyhow::Result<()> {
        let mut next = self.clone();
        let id = operation.request.operation();
        if let Some(previous) = next
            .journal
            .records
            .iter_mut()
            .find(|r| r.request.operation() == id)
        {
            anyhow::ensure!(
                previous.store_identity == operation.store_identity
                    && previous.minimum_change_cursor == operation.minimum_change_cursor
                    && serde_json::to_vec(&previous.request)?
                        == serde_json::to_vec(&operation.request)?,
                "操作身份与原请求不一致"
            );
            operation.quarantined |= previous.quarantined;
            *previous = operation;
        } else {
            // Retain uncertain outcomes. Terminal records may be evicted only
            // when space is needed; their authoritative receipt is on daemon.
            if next.journal.records.len() >= MAX_RECORDS {
                if let Some(ix) = next
                    .journal
                    .records
                    .iter()
                    .position(PendingOperation::terminal)
                {
                    next.journal.records.remove(ix);
                }
            }
            anyhow::ensure!(
                next.journal.records.len() < MAX_RECORDS,
                "待查回操作已满，请先核对现有操作"
            );
            next.journal.records.push(operation);
        }
        next.sync()?;
        *self = next;
        Ok(())
    }
    fn sync(&self) -> anyhow::Result<()> {
        let bytes = serde_json::to_vec(&self.journal)?;
        anyhow::ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "待查回操作正文超过存储上限"
        );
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
            std::fs::File::open(&self.journal.root)?.sync_all()?;
            anyhow::Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(temporary);
        }
        result
    }
}
