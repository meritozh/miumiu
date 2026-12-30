//! Session-tree execution on the single MMDB commit line.
mod builtin;
mod committer;
mod compaction;
mod external;
mod history;
pub mod memory;
pub mod ports;
mod recovery;
mod store;
mod supervisor;
mod tree;
mod views;
mod watch;

use committer::Committer;
pub use history::{PreviewDigest, PurgeReport};
use miumiu_core::{
    model::ModelClient,
    decide::{ChangeSet, Receipt, Rejection, Submission},
    entry::{Answer, Resolution},
    permission::{exposes, resolve, Asked, Bound, DriverModes, EffectiveMode, Reach, Runner},
    profiles::KNOWLEDGE_MEMORY,
    session::{
        AgentRef, AgentsFile, GateId, GateRevision, HeadError, Model, ReceiptId, Seq, SessionHead,
        SessionId, SessionKind, SessionSpec,
    },
    AgentOptionValue, FeatureSnapshot,
};
pub use mmdb::store::{Setting, SettingKey};
use mmdb::{store_format::StoreEraId, StoreError};
use ports::{Clock, Store, ToolHost};
use std::{path::PathBuf, sync::Arc, thread};
use store::Reader;
use supervisor::Supervisor;
use tokio_util::sync::DropGuard;
use uuid::Uuid;
pub use views::{HistoryPage, SessionSummary};
pub use watch::{Draft, Inbox, InboxPage, Page, Watch};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("kernel stopped, reopen the store before continuing")]
    Stopped,
    #[error("session tree {0:?} could not be recovered, reopen before continuing")]
    RecoveryBlocked(SessionId),
    #[error("unknown or retired session")]
    NotFound,
    #[error(transparent)]
    Rejected(#[from] Rejection),
    #[error(transparent)]
    Head(#[from] HeadError),
    #[error("{0}")]
    Mode(String),
    #[error("memory revision changed to {current}")]
    MemoryConflict { current: u64 },
    #[error("setting revision changed to {current}")]
    SettingConflict { current: u64 },
    #[error("store failed, reopen and check durable receipts: {0}")]
    Store(#[from] StoreError),
    #[error("kernel worker failed: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Host(#[from] anyhow::Error),
}

impl Error {
    // A rejected owner request leaves the transaction untouched. Only
    // ambiguous storage failures fence the writer and its live workers.
    fn request(error: StoreError) -> Self {
        match error {
            StoreError::Invalid(_) => Rejection::InvalidInput.into(),
            StoreError::MemoryConflict { current } => Self::MemoryConflict { current },
            StoreError::ReceiptConflict | StoreError::MergeOutdated => Rejection::Conflict.into(),
            StoreError::SettingConflict { current } => Self::SettingConflict { current },
            StoreError::Stale => Rejection::Stale.into(),
            StoreError::Gone => Self::NotFound,
            other => Self::Store(other),
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Trusted host inputs, including the resolved workspace and authorization
/// ceiling. Child and fork lineage may only be chosen inside the kernel.
pub struct OpenSession {
    pub agent: AgentRef,
    pub project: Option<String>,
    pub cwd: PathBuf,
    pub agents_files: Vec<AgentsFile>,
    pub mode: EffectiveMode,
    pub features: FeatureSnapshot,
    pub model: Model,
    pub system: String,
    pub disclose_memory: bool,
}

/// Host bindings shared by session creation and serialized mode edits.
pub struct ModePolicy {
    pub bound: Bound,
    pub builtin: DriverModes,
    pub external: std::collections::BTreeMap<String, DriverModes>,
}

impl ModePolicy {
    pub fn resolve(
        &self,
        profile: Option<&str>,
        features: &FeatureSnapshot,
        asked: Asked,
    ) -> Result<EffectiveMode> {
        let modes = match profile {
            None => self.builtin,
            Some(id) => *self.external.get(id)
                .ok_or_else(|| Error::Mode("unknown or unauthorized external agent".into()))?,
        };
        let runner = Runner {
            in_process: profile.is_none(),
            modes,
            profile_ceiling: None,
        };
        resolve(asked, self.bound, runner, Reach::of(features))
            .map_err(|refused| Error::Mode(refused.reason))
    }
}

#[derive(Clone)]
pub struct Drivers {
    pub alignment: Arc<dyn miumiu_core::alignment::AlignmentProvider>,
    pub modes: Arc<ModePolicy>,
    /// Only explicitly bound profiles may receive a disclosure.
    pub external: std::collections::BTreeMap<String, Arc<dyn ports::ExternalAgent>>,
    pub tools: Arc<dyn ToolHost>,
    pub model: Arc<dyn ModelClient>,
    pub clock: Arc<dyn Clock>,
    /// Host ceilings for newly admitted turns. Never supplied by an HTTP client.
    pub turn_limits: miumiu_core::llm::AgentRunBudget,
    /// Lookup by the frozen model, with output space already reserved.
    pub input_tokens: Arc<dyn Fn(&Model) -> anyhow::Result<usize> + Send + Sync>,
}

impl Drivers {
    /// The host can stop an external agent on a deadline but cannot count
    /// its private model requests or enforce its token limit.
    pub(crate) fn permits_external(limits: &miumiu_core::llm::AgentRunBudget) -> bool {
        limits.max_model_iterations.is_none() && limits.max_total_tokens.is_none()
    }
}

pub struct Kernel {
    _guard: DropGuard,
    supervisor: Supervisor,
    reader: Reader,
    writer: Committer,
    thread: thread::JoinHandle<()>,
    era: StoreEraId,
    drivers: Drivers,
    trees: tree::Trees,
}

fn definable(spec: &SessionSpec, offers: Vec<ports::ToolOffer>) -> Vec<ports::ToolOffer> {
    offers
        .into_iter()
        .filter(|t| exposes(&t.effect, &spec.mode_ceiling))
        .filter(|t| {
            !matches!(spec.kind, SessionKind::Child { .. })
                || t.effect.approval != miumiu_core::tool::ApprovalClass::Child
        })
        .collect()
}

impl Kernel {
    /// Take exclusive ownership. No caller shares the MMDB write handle.
    pub fn start(store: impl Store + 'static, drivers: Drivers) -> Result<Self> {
        let store: Arc<dyn Store> = Arc::new(store);
        let era = store.snapshot().era().clone();
        let supervisor = Supervisor::default();
        let reader = Reader {
            store: Arc::downgrade(&store),
            supervisor: supervisor.clone(),
        };
        let (writer, thread) = Committer::start(store, &supervisor, drivers.clone())?;
        Ok(Self {
            _guard: supervisor.root.clone().drop_guard(),
            supervisor,
            reader,
            writer,
            thread,
            era,
            drivers,
            trees: tree::Trees::default(),
        })
    }

    pub async fn open(&self, open: OpenSession) -> Result<SessionId> {
        self.supervisor.running()?;
        let id = SessionId(Uuid::now_v7());
        let drivers = self.drivers.clone();
        let (head, visibility) = self.reader.read(move |db| {
            let head = Self::chat_head(db, &drivers, open, id, None)?;
            Ok((head, db.visibility_epoch()?))
        }).await?;
        self.writer.commit_at(vec![ChangeSet::open(&head)], Some(visibility)).await?;
        Ok(id)
    }

    fn chat_head(
        db: &mmdb::ReadView,
        drivers: &Drivers,
        open: OpenSession,
        id: SessionId,
        source: Option<(&SessionSpec, Seq)>,
    ) -> Result<SessionHead> {
        // History from a memory-free parent must stay out of memory upkeep.
        if source.is_some_and(|(parent, _)| !parent.features.contains_feature_id(KNOWLEDGE_MEMORY))
            && open.features.contains_feature_id(KNOWLEDGE_MEMORY)
        {
            return Err(Rejection::InvalidInput.into());
        }
        let epoch = match source {
            Some((parent, _)) => parent.epoch.checked_add(1).ok_or(HeadError::InvalidEpoch)?,
            None => 1,
        };
        // A cold fork retains its audit trail. Do not reauthorize memory
        // disclosures copied across a project or route boundary.
        let memory_visible_from = match source {
            None => 1,
            Some((parent, at)) if parent.disclose_memory && parent.project == open.project => {
                parent.memory_visible_from.min(at.saturating_add(1))
            }
            Some((_, at)) => at.saturating_add(1),
        };
        let spec = SessionSpec {
            id,
            memory_visible_from,
            session_root: id,
            kind: SessionKind::Chat,
            disclose_memory: open.disclose_memory
                && matches!(open.agent, AgentRef::Builtin { .. })
                && open.features.contains_feature_id(KNOWLEDGE_MEMORY),
            agent: open.agent,
            project: open.project,
            cwd: open.cwd,
            agents_files: open.agents_files,
            mode_ceiling: open.mode,
            features: open.features,
            model: open.model,
            forked_from: source.map(|(parent, at)| (parent.id, at)),
            epoch,
            visible_from: 1,
        };
        let card = if spec.disclose_memory {
            let scope = miumiu_core::alignment::CardScope { project: spec.project.clone() };
            let (facts, basis) = memory::card_facts(db, &scope)?;
            let lines = drivers.alignment.card(&facts, &scope);
            Some(miumiu_core::alignment::OwnerCard::freeze(lines, &facts, basis))
        } else {
            None
        };
        Self::open_head(drivers, spec, open.system, card)
    }

    fn open_head(
        drivers: &Drivers,
        spec: SessionSpec,
        system: String,
        card: Option<miumiu_core::alignment::OwnerCard>,
    ) -> Result<SessionHead> {
        let tools = match spec.agent {
            AgentRef::Builtin { .. } => definable(&spec, drivers.tools.snapshot(&spec)?)
                .into_iter()
                .map(|t| t.definition)
                .collect(),
            AgentRef::External { .. } => Vec::new(),
        };
        Ok(SessionHead::freeze(spec, system, tools, card)?)
    }

    async fn mailbox(&self, id: SessionId) -> Result<tree::Mailbox> {
        self.trees
            .route(id, &self.reader, &self.writer, &self.drivers)
            .await
    }

    pub async fn submit(&self, session: SessionId, input: Submission) -> Result<Receipt> {
        self.submit_with_media(session, input, Default::default())
            .await
    }

    /// Media bytes enter with their references on the same commit line.
    /// A digest alone never grants access to another session's content.
    pub async fn submit_with_media(
        &self,
        session: SessionId,
        input: Submission,
        media: std::collections::BTreeMap<miumiu_core::session::BlobRef, Vec<u8>>,
    ) -> Result<Receipt> {
        let receipt = input.receipt;
        let result = match self.mailbox(session).await {
            Ok(mailbox) => mailbox.submit(input, media).await,
            Err(error) => Err(error),
        };
        if matches!(result, Err(Error::NotFound)) {
            let retired = self
                .reader
                .read(move |db| {
                    Ok(db
                        .receipt(session, receipt)?
                        .is_some_and(|r| r.status == miumiu_core::decide::ReceiptStatus::Tombstone))
                })
                .await?;
            if retired {
                return Err(Rejection::Gone.into());
            }
        }
        result
    }

    pub async fn withdraw(&self, session: SessionId, receipt: ReceiptId) -> Result<()> {
        self.mailbox(session).await?.withdraw(receipt).await
    }

    /// An omitted sequence selects the last closed turn on the actor's snapshot.
    pub async fn fork(&self, session: SessionId, at: impl Into<Option<Seq>>) -> Result<SessionId> {
        self.mailbox(session).await?.fork(at.into(), None).await
    }

    /// Change agent, model, workspace or ceiling only by explicitly
    /// freezing a new head in a new cache lineage.
    pub async fn fork_with(
        &self,
        session: SessionId,
        at: impl Into<Option<Seq>>,
        open: OpenSession,
    ) -> Result<SessionId> {
        self.mailbox(session).await?.fork(at.into(), Some(open)).await
    }

    /// Expire the idle tree only if no session activity raced the upkeep
    /// decision. Source references and derived memories remain purgeable.
    pub async fn expire_session(&self, id: SessionId, version: u64) -> Result<()> {
        self.mailbox(id).await?.expire_session(version).await
    }

    pub async fn purge(
        &self,
        session: SessionId,
        confirm: Option<PreviewDigest>,
    ) -> Result<PurgeReport> {
        self.mailbox(session).await?.purge(confirm).await
    }

    pub async fn setting(&self, key: SettingKey) -> Result<Option<Setting>> {
        self.reader
            .read(move |db| db.setting(key).map_err(Error::request))
            .await
    }

    pub async fn projects(&self) -> Result<Vec<Setting>> {
        self.reader
            .read(|db| Ok(db.projects().collect::<Result<_, _>>()?))
            .await
    }

    /// The patch runs on the single writer and must be a pure value transform.
    pub(crate) async fn patch_setting(
        &self,
        key: SettingKey,
        expected: u64,
        patch: impl FnOnce(serde_json::Value) -> serde_json::Result<serde_json::Value> + Send + 'static,
    ) -> Result<Option<Setting>> {
        self.writer.patch_setting(key, expected, Box::new(patch)).await
    }

    pub async fn set_setting(
        &self,
        key: SettingKey,
        expected: u64,
        value: Option<serde_json::Value>,
    ) -> Result<u64> {
        self.writer.set_setting(key, expected, value).await
    }

    pub async fn visibility_epoch(&self) -> Result<mmdb::CommitCursor> {
        self.reader.read(|db| Ok(db.visibility_epoch()?)).await
    }

    pub fn modes(&self) -> &ModePolicy {
        &self.drivers.modes
    }

    pub async fn change_mode(&self, session: SessionId, mode: Asked) -> Result<()> {
        self.mailbox(session).await?.change_mode(mode).await
    }

    /// Subsequent external attempts use this choice. None clears the override.
    pub async fn set_agent_option(
        &self,
        session: SessionId,
        option: String,
        value: Option<AgentOptionValue>,
    ) -> Result<()> {
        self.mailbox(session)
            .await?
            .set_agent_option(option, value)
            .await
    }

    pub async fn stop(&self, session: SessionId) -> Result<()> {
        self.mailbox(session).await?.stop().await
    }

    pub async fn answer(&self, gate: GateId, revision: GateRevision, answer: Answer) -> Result<()> {
        self.gate_owner(gate)
            .await?
            .answer(gate, revision, answer)
            .await
    }

    async fn gate_owner(&self, gate: GateId) -> Result<tree::Mailbox> {
        let id = self
            .reader
            .read(move |db| Ok(db.gate(gate)?.ok_or(Rejection::StaleGate)?.session))
            .await?;
        self.mailbox(id).await
    }

    pub async fn resolve(
        &self,
        gate: GateId,
        evidence: String,
        resolution: Resolution,
    ) -> Result<()> {
        self.gate_owner(gate)
            .await?
            .resolve(gate, evidence, resolution)
            .await
    }

    /// A client resuming in another era must drop both sequence and inbox cursors.
    pub fn era(&self) -> &StoreEraId {
        &self.era
    }

    pub fn inbox(&self, from: Option<mmdb::CommitCursor>) -> Inbox {
        Inbox {
            after: from,
            reader: self.reader.clone(),
            published: self.writer.published.clone(),
        }
    }

    pub fn watch(&self, session: SessionId, from: Option<Seq>) -> Watch {
        Watch {
            session,
            after: from,
            last_draft: None,
            reader: self.reader.clone(),
            published: self.writer.published.clone(),
        }
    }

    /// Storage failures cancel the host too. Ordinary host shutdown can
    /// still drain its consumers before asking the kernel to stop.
    pub(crate) fn host_token(&self) -> tokio_util::sync::CancellationToken {
        self.supervisor.root.child_token()
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.supervisor.root.is_cancelled()
    }

    pub async fn shutdown(self) -> Result<()> {
        self.supervisor.shutdown().await;
        drop(self.writer);
        tokio::task::spawn_blocking(move || self.thread.join())
            .await?
            .map_err(|_| anyhow::anyhow!("committer panicked"))?;
        Ok(())
    }

    /// Explicit recovery boundary after an ambiguous write. Old subscriptions
    /// cannot cross the lease. The next read consults the reopened database.
    pub async fn reopen(self, root: PathBuf) -> Result<Self> {
        let era = self.era.clone();
        let drivers = self.drivers.clone();
        self.shutdown().await?;
        let store = tokio::task::spawn_blocking(move || mmdb::Store::open(root)).await??;
        if store.snapshot().era() != &era {
            return Err(StoreError::Corrupt("store era changed on reopen").into());
        }
        Self::start(store, drivers)
    }
}

#[cfg(test)]
mod tests;
