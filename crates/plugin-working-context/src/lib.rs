//! Per-run derived context. Canonical bodies remain in MMDB; this store
//! persists their roles and exact revisions. Reading always checks current
//! source validity, including after an application or store restart.
mod telemetry;
use anyhow::{ensure, Context, Result};
use mmdb::context::{ContextAccess, RecordBody, RecordPin, MAX_CONTEXT_SOURCES};
use mmdb::native_memory::{EraId, MemoryDatabase};
use mmdb::{StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};
pub use telemetry::{
    DispatchObservation, DispatchRecord, DispatchStatus, ProductionRequest, ShadowCandidate,
};

const NS: &str = "miumiu.working-context.v1";
const SCHEMA: u32 = 1;
const REVISIONS: u64 = 8;
const MAX_RECENT: usize = 8;

/// Sources are role-tagged, never copies of user messages or tool output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Milestone {
    ToolSucceeded,
    ToolRejected,
    ToolFailed,
    EffectUnknown,
    Progress,
    Finished,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRef {
    pub sequence: u64,
    pub kind: Milestone,
    pub pin: RecordPin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub schema: u32,
    pub revision: u64,
    pub era: EraId,
    pub run_id: String,
    pub session: String,
    pub original: RecordPin,
    /// Set only for a work run that received an authorized execution input.
    pub goal: Option<RecordPin>,
    pub constraints: Vec<RecordPin>,
    /// The confirmed checkpoint contains goal, constraints, progress and next_step.
    /// Its plan is an inference, never execution authority.
    pub checkpoint: Option<RecordPin>,
    #[serde(default)]
    pub selected_sources: Vec<RecordPin>,
    #[serde(default)]
    pub omitted_sources: usize,
    pub recent: Vec<EventRef>,
}

#[derive(Clone)]
pub enum Boundary {
    Start {
        original: RecordPin,
        goal: Option<RecordPin>,
        constraints: Vec<RecordPin>,
    },
    Checkpoint(RecordPin),
    Selection {
        original: RecordPin,
        sources: Vec<RecordPin>,
    },
    Event(EventRef),
}

impl RunSnapshot {
    pub fn source_count(&self) -> usize {
        self.pins().len()
    }
    fn pins(&self) -> Vec<RecordPin> {
        std::iter::once(&self.original)
            .chain(self.goal.iter())
            .chain(&self.constraints)
            .chain(self.checkpoint.iter())
            .chain(&self.selected_sources)
            .chain(self.recent.iter().map(|e| &e.pin))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
    fn check(&self, b: &Backing, access: &ContextAccess) -> Result<()> {
        ensure!(
            self.schema == SCHEMA && self.revision > 0,
            "unsupported working-context revision"
        );
        ensure!(
            self.era == b.db.era_id()
                && Some(&self.run_id) == access.run.as_ref()
                && Some(&self.session) == access.session.as_ref(),
            "working-context identity mismatch"
        );
        ensure!(
            self.recent.len() <= MAX_RECENT && self.pins().len() <= MAX_CONTEXT_SOURCES,
            "working-context source budget exceeded"
        );
        Ok(())
    }
}

/// A derived view of current task facts. Confirmed checkpoint text is read
/// from its native revision on demand, subject to the same revocation checks
/// as the pin manifest. A work mandate is independently authoritative and is
/// never replaced by a checkpoint inference.
#[derive(Serialize)]
pub struct WorkingView {
    pub snapshot: RunSnapshot,
    pub confirmed_checkpoint: Option<plugin_context::window::CheckpointSummary>,
}

fn resolve(b: &Backing, access: &ContextAccess, snapshot: RunSnapshot) -> Result<WorkingView> {
    let ctx = b.db.context(access.clone())?;
    let confirmed_checkpoint = match &snapshot.checkpoint {
        Some(pin) => match ctx.read(pin)?.body {
            RecordBody::Checkpoint(body) => Some(serde_json::from_value(body)?),
            _ => anyhow::bail!("expected a saved task checkpoint"),
        },
        None => None,
    };
    ctx.validate_current(&snapshot.pins(), Some(mmdb::now_ms()))?;
    Ok(WorkingView {
        snapshot,
        confirmed_checkpoint,
    })
}

struct Backing {
    db: Arc<MemoryDatabase>,
    state: Arc<StateStore>,
}

pub struct WorkingContext {
    backing: RwLock<Option<Backing>>,
    observe: telemetry::Writer,
    shadow: bool,
    generation: mmdb::native_memory::OperationId,
}

impl WorkingContext {
    pub fn new(db: Arc<MemoryDatabase>, state: Arc<StateStore>, shadow: bool) -> Result<Self> {
        let observe = telemetry::Writer::new(state.clone())?;
        Ok(Self {
            backing: RwLock::new(Some(Backing { db, state })),
            observe,
            shadow,
            generation: mmdb::native_memory::OperationId::new(),
        })
    }
    fn with<T>(&self, f: impl FnOnce(&Backing) -> Result<T>) -> Result<T> {
        let backing = self
            .backing
            .read()
            .map_err(|_| anyhow::anyhow!("working-context lease poisoned"))?;
        f(backing.as_ref().context("working-context service closed")?)
    }
    /// Close admission, release the root leases and join the metadata writer.
    pub fn close(&self) -> Result<()> {
        self.backing
            .write()
            .map_err(|_| anyhow::anyhow!("working-context lease poisoned"))?
            .take();
        self.observe.close()
    }

    /// Same-root CAS commits pointer and revision slot together. Replays of the
    /// same boundary do not create another revision. Keep eight revisions, so
    /// compaction never deletes source records or accumulates tombstones.
    pub fn apply(&self, access: ContextAccess, boundary: Boundary) -> Result<()> {
        self.with(|b| {
            let prefix = identity(b, &access)?;
            let ctx = b.db.context(access.clone())?;
            let head_key = format!("{prefix}/head");
            for _ in 0..8 {
                let head = b.state.get(NS, &head_key)?;
                let old = head
                    .as_ref()
                    .map(|e| serde_json::from_value::<RunSnapshot>(e.value.clone()))
                    .transpose()?;
                if let Some(old) = &old {
                    old.check(b, &access)?;
                }
                let mut next = match (&boundary, &old) {
                    (
                        Boundary::Start {
                            original,
                            goal,
                            constraints,
                        },
                        None,
                    ) => RunSnapshot {
                        schema: SCHEMA,
                        revision: 0,
                        era: b.db.era_id(),
                        run_id: access.run.clone().unwrap(),
                        session: access.session.clone().unwrap(),
                        original: original.clone(),
                        goal: goal.clone(),
                        constraints: constraints.clone(),
                        checkpoint: None,
                        selected_sources: Vec::new(),
                        omitted_sources: 0,
                        recent: Vec::new(),
                    },
                    (_, Some(old)) => old.clone(),
                    _ => anyhow::bail!("working-context start missing"),
                };
                let fresh = match &boundary {
                    Boundary::Start {
                        original,
                        goal,
                        constraints,
                    } => {
                        ensure!(
                            &next.original == original
                                && &next.goal == goal
                                && &next.constraints == constraints,
                            "run input changed"
                        );
                        original
                    }
                    Boundary::Selection { original, sources } => {
                        ensure!(original == &next.original, "wrong run input");
                        let unique = sources.iter().collect::<BTreeSet<_>>();
                        let remaining = MAX_CONTEXT_SOURCES
                            .saturating_sub(next.constraints.len() + MAX_RECENT + 3)
                            .min(16);
                        next.selected_sources = unique
                            .iter()
                            .take(remaining)
                            .map(|p| (*p).clone())
                            .collect();
                        next.omitted_sources = unique.len().saturating_sub(remaining);
                        original
                    }
                    Boundary::Checkpoint(pin) => {
                        next.checkpoint = Some(pin.clone());
                        pin
                    }
                    Boundary::Event(event) => {
                        match next
                            .recent
                            .binary_search_by_key(&event.sequence, |item| item.sequence)
                        {
                            Ok(index) => {
                                ensure!(next.recent[index] == *event, "history sequence conflict");
                                return Ok(());
                            }
                            Err(0) if next.recent.len() == MAX_RECENT => return Ok(()),
                            Err(index) => next.recent.insert(index, event.clone()),
                        }
                        if next.recent.len() > MAX_RECENT {
                            next.recent.remove(0);
                        }
                        &event.pin
                    }
                };
                let header = ctx.inspect_header(fresh)?;
                ensure!(
                    header.provenance.run == access.run
                        && header.provenance.session == access.session,
                    "source belongs to another run"
                );
                if let Boundary::Event(e) = &boundary {
                    ensure!(
                        header
                            .history
                            .as_ref()
                            .is_some_and(|h| h.sequence == e.sequence),
                        "event does not reference the committed history position"
                    );
                }
                if let Boundary::Checkpoint(_) = &boundary {
                    ensure!(header.checkpoint.is_some(), "expected a saved checkpoint");
                    if let Some(prev) = old.as_ref().and_then(|s| s.checkpoint.as_ref()) {
                        let prev = ctx.inspect_header(prev)?;
                        if prev.checkpoint.as_ref().map(|c| c.window)
                            > header.checkpoint.as_ref().map(|c| c.window)
                        {
                            return Ok(());
                        }
                    }
                }
                if old.as_ref() == Some(&next) {
                    return Ok(());
                }
                next.revision = next
                    .revision
                    .checked_add(1)
                    .context("working-context revision exhausted")?;
                next.check(b, &access)?;
                let pins = next.pins();
                let value = serde_json::to_value(&next)?;
                let writes = vec![
                    StateMutation::Put {
                        key: head_key.as_bytes().to_vec(),
                        value: value.clone(),
                        expected_revision: Some(head.as_ref().map_or(0, |e| e.revision)),
                    },
                    StateMutation::Put {
                        key: format!("{prefix}/revision/{}", next.revision % REVISIONS)
                            .into_bytes(),
                        value,
                        expected_revision: None,
                    },
                ];
                // Native source guard before operational state, never the reverse.
                let _guard = ctx.validate_current_guard(&pins, Some(mmdb::now_ms()), None)?;
                match b.state.apply(NS, writes) {
                    Err(mmdb::core::Error::StateRevisionConflict { .. }) => continue,
                    result => return Ok(result?),
                }
            }
            anyhow::bail!("working-context CAS contention")
        })
    }

    pub fn view(
        &self,
        access: ContextAccess,
        revision: Option<u64>,
    ) -> Result<Option<WorkingView>> {
        self.with(|b| {
            load(b, &access, revision)?
                .map(|s| resolve(b, &access, s))
                .transpose()
        })
    }

    /// Missing (old run, reset era, compacted revision) is distinct from
    /// unavailable sources or corrupt/future data. No raw payload is returned.
    pub fn snapshot(
        &self,
        access: ContextAccess,
        revision: Option<u64>,
    ) -> Result<Option<RunSnapshot>> {
        self.with(|b| load(b, &access, revision))
    }
}

fn identity(b: &Backing, access: &ContextAccess) -> Result<String> {
    let run = access
        .run
        .as_deref()
        .context("working context requires a run")?;
    let session = access
        .session
        .as_deref()
        .context("working context requires a session")?;
    let _ = b.db.context(access.clone())?;
    Ok(format!(
        "{}/{}",
        b.db.era_id().as_ulid(),
        blake3::hash(&serde_json::to_vec(&(&access.owner, session, run))?).to_hex()
    ))
}

fn load(b: &Backing, access: &ContextAccess, revision: Option<u64>) -> Result<Option<RunSnapshot>> {
    let prefix = identity(b, access)?;
    let key = match revision {
        Some(rev) => format!("{prefix}/revision/{}", rev % REVISIONS),
        None => format!("{prefix}/head"),
    };
    let Some(entry) = b.state.get(NS, key)? else {
        return Ok(None);
    };
    let snapshot: RunSnapshot = serde_json::from_value(entry.value)?;
    snapshot.check(b, access)?;
    if revision.is_some_and(|rev| rev != snapshot.revision) {
        return Ok(None);
    }
    b.db.context(access.clone())?
        .validate_current(&snapshot.pins(), Some(mmdb::now_ms()))?;
    Ok(Some(snapshot))
}
