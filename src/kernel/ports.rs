//! Capabilities supplied by the host. Drivers report observations and have
//! no handle to the actor's session state or the writer.
use async_trait::async_trait;
use miumiu_contracts::{harness::NativeBinding, permission::RequestKind};
use miumiu_core::{
    brief::Disclosure,
    decide::{ChangeSet, Completion},
    entry::{Execution, Intent},
    permission::{EffectiveMode, Reach},
    session::{EffectKey, SessionSpec, ToolDefinition},
    tool::ToolEffectContract,
    RunContext,
};
use mmdb::{CommitCursor, ReadView, StoreError};
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub trait Store: Send + Sync {
    fn expire(
        &self,
        sessions: &[(miumiu_core::session::SessionId, u64)],
        at_ms: u64,
    ) -> Result<CommitCursor, StoreError>;
    fn commit_memory(
        &self,
        mutation: &mmdb::store::memory::Mutation,
        now_ms: u64,
    ) -> Result<(Option<CommitCursor>, mmdb::store::memory::Applied), StoreError>;
    fn commit_title(
        &self,
        id: miumiu_core::session::SessionId,
        title: Option<&str>,
    ) -> Result<CommitCursor, StoreError>;
    fn commit_setting(
        &self,
        key: super::SettingKey,
        expected: u64,
        value: Option<&serde_json::Value>,
    ) -> Result<(CommitCursor, u64), StoreError>;
    fn snapshot(&self) -> ReadView;
    fn purge(
        &self,
        sessions: &[(miumiu_core::session::SessionId, u64)],
    ) -> Result<CommitCursor, StoreError>;
    fn commit_tree(&self, batch: &[ChangeSet]) -> Result<CommitCursor, StoreError>;
}

impl Store for mmdb::Store {
    fn expire(
        &self,
        sessions: &[(miumiu_core::session::SessionId, u64)],
        at_ms: u64,
    ) -> Result<CommitCursor, StoreError> {
        self.expire(sessions, at_ms)
    }

    fn commit_memory(
        &self,
        mutation: &mmdb::store::memory::Mutation,
        now_ms: u64,
    ) -> Result<(Option<CommitCursor>, mmdb::store::memory::Applied), StoreError> {
        self.commit_memory(mutation, now_ms)
    }

    fn commit_title(
        &self,
        id: miumiu_core::session::SessionId,
        title: Option<&str>,
    ) -> Result<CommitCursor, StoreError> {
        self.commit_title(id, title)
    }

    fn commit_setting(
        &self,
        key: super::SettingKey,
        expected: u64,
        value: Option<&serde_json::Value>,
    ) -> Result<(CommitCursor, u64), StoreError> {
        self.commit_setting(key, expected, value)
    }

    fn purge(
        &self,
        sessions: &[(miumiu_core::session::SessionId, u64)],
    ) -> Result<CommitCursor, StoreError> {
        self.purge(sessions)
    }

    fn snapshot(&self) -> ReadView {
        self.snapshot()
    }

    fn commit_tree(&self, batch: &[ChangeSet]) -> Result<CommitCursor, StoreError> {
        self.commit_tree(batch)
    }
}

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOffer {
    pub definition: ToolDefinition,
    pub effect: ToolEffectContract,
    pub execution: Execution,
    pub revision: String,
}

/// An already committed physical attempt, including its opaque effect key.
pub struct Invocation<'a> {
    pub session: &'a SessionSpec,
    pub run: RunContext,
    pub intent: &'a Intent,
    pub arguments: &'a serde_json::Value,
}

/// A snapshot is scoped to a workspace and feature grants. Implementations
/// must execute the same revision they offered or refuse before dispatch.
#[async_trait]
pub trait ToolHost: Send + Sync {
    fn snapshot(&self, session: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>>;
    async fn invoke(&self, call: Invocation<'_>, stop: CancellationToken) -> Completion;
}

pub struct ExternalTarget {
    pub profile: String,
    pub cwd: PathBuf,
    pub mode: EffectiveMode,
}

#[derive(Debug)]
pub struct Probe {
    pub version: String,
    pub profile_rev: String,
    pub checkout_rev: Option<String>,
    pub resumable: bool,
}

pub struct ExternalSpec {
    pub target: ExternalTarget,
    pub probe: Probe,
    pub reach: Reach,
    pub key: EffectKey,
}

#[derive(Debug)]
pub enum ExternalEnd {
    Answered {
        text: String,
        binding: NativeBinding,
    },
    ResumeRefused {
        reason: String,
    },
    NotStarted {
        reason: String,
    },
    Failed {
        reason: String,
    },
    Cancelled,
    NeedsReconciliation {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolActivity {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub status: String,
    pub locations: Vec<PathBuf>,
}

impl ToolActivity {
    /// Only these protocol kinds exclude mutation.
    pub(crate) fn may_change(&self) -> bool {
        !matches!(self.kind.as_str(), "read" | "search" | "think")
    }
}

/// The digest identifies the exact request. A session grant matches the subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskedApproval {
    pub id: String,
    pub digest: String,
    pub kind: RequestKind,
    pub subject: String,
    pub description: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Reject,
    Cancel,
}

#[derive(Debug)]
pub enum Observed {
    /// Opening a native session reveals its id. Wait for the host to
    /// durably bind it to the submission before disclosing any prompt.
    Prepared {
        binding: NativeBinding,
        permit: oneshot::Sender<()>,
    },
    Accepted {
        binding: NativeBinding,
        message_id: String,
    },
    Draft {
        text: String,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    Activity {
        call: ToolActivity,
    },
    ContextUsage {
        used: u64,
        size: u64,
    },
    Decided {
        id: String,
        description: String,
        allowed: bool,
    },
    Permission {
        ask: AskedApproval,
        answer: oneshot::Sender<Verdict>,
    },
    Widened {
        reason: String,
    },
}

#[async_trait]
pub trait ExternalAgent: Send + Sync {
    async fn probe(&self, target: &ExternalTarget) -> anyhow::Result<Probe>;
    async fn prompt(
        &self,
        spec: &ExternalSpec,
        binding: Option<&NativeBinding>,
        input: Disclosure,
        events: mpsc::Sender<Observed>,
        stop: CancellationToken,
    ) -> anyhow::Result<ExternalEnd>;
}
