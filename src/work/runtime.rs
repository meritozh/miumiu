//! The transport-facing work interface. Adapters provide text and intent;
//! trusted authority, durable originals and domain commands are coordinated here.
use super::{
    context::{operation, put, SaveContent, WorkContext},
    *,
};
use crate::tools::sandbox::Sandbox;
use miumiu_core::{FeatureSnapshot, WorkId};
use mmdb::{
    native_memory::{EraId, OperationId},
    StateMutation,
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock, Weak,
    },
};

const NS: &str = "runtime.work_intake_v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResearchSpec {
    #[serde(
        default,
        skip_serializing_if = "crate::harness::HarnessSelection::is_default"
    )]
    pub harness: crate::harness::HarnessSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub personal_goal: Option<super::GoalPlanInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coding: Option<CodingProject>,
    pub goal: String,
    pub requirements: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub directories: Vec<PathBuf>,
    #[serde(default)]
    pub web_origins: Vec<String>,
    #[serde(default = "human_review")]
    pub completion: CompletionPolicy,
    #[serde(default)]
    pub budget: WorkBudget,
}
fn human_review() -> CompletionPolicy {
    CompletionPolicy::HumanReview
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkCreateRequest {
    pub operation_id: OperationId,
    pub spec: ResearchSpec,
    pub related_work: Option<WorkId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_artifacts: Vec<mmdb::context::RecordPin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkCommandRequest {
    pub operation_id: OperationId,
    pub expected_revision: u64,
    pub text: String,
    pub action: WorkUserAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkUserAction {
    ReviewPlan {
        approved: bool,
    },
    ReconcileChild {
        child: ChildDecision,
        observation: ChildEffectObservation,
    },
    ArchiveEnvironment,
    CleanEnvironment,
    FollowUp {
        amendment: Option<SpecAmendment>,
        purpose: InputPurpose,
        resume: bool,
        answer: Option<AttentionVersion>,
    },
    Append {
        purpose: InputPurpose,
    },
    Revise {
        spec: ResearchSpec,
    },
    Pause,
    Resume,
    Cancel,
    Answer {
        attention: u64,
        expected_attention_revision: u64,
    },
    Accept {
        cycle_no: u64,
        spec_revision: u64,
        delivery_version: u64,
    },
    Retry,
    Reopen {
        spec: Option<ResearchSpec>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum IntakeRequest {
    Create(WorkCreateRequest),
    Command(WorkId, WorkCommandRequest),
}
impl IntakeRequest {
    pub(super) fn coding(&self) -> bool {
        match self {
            Self::Create(r) => r.spec.coding.is_some(),
            Self::Command(_, r) => match &r.action {
                WorkUserAction::Revise { spec } | WorkUserAction::Reopen { spec: Some(spec) } => {
                    spec.coding.is_some()
                }
                _ => false,
            },
        }
    }
    pub(super) fn operation(&self) -> OperationId {
        match self {
            Self::Create(v) => v.operation_id,
            Self::Command(_, v) => v.operation_id,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrontInput {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    references: Vec<mmdb::context::RecordPin>,
    source: mmdb::context::RecordPin,
    run_id: String,
    message_id: String,
}
#[derive(Serialize, Deserialize)]
struct IntakeIntent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<FrontInput>,
    era: EraId,
    digest: String,
    features: FeatureSnapshot,
    request: IntakeRequest,
}
#[derive(Serialize, Deserialize)]
struct IntakeReceipt {
    digest: String,
    receipt: WorkReceipt,
}
#[derive(Serialize, Deserialize)]
struct RejectedIntake {
    digest: String,
    error: IntakeRejection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkOperationStatus {
    Accepted {
        receipt: WorkReceipt,
    },
    Rejected {
        message: String,
    },
    Pending,
    /// Absence is not proof that a request had no effect.
    Unknown,
}
#[derive(Serialize, Deserialize)]
enum IntakeRejection {
    Revision { expected: u64, actual: u64 },
    Unauthorized,
    NotFound,
    Rejected(String),
}
impl IntakeRejection {
    fn from_error(error: &WorkError) -> Option<Self> {
        Some(match error {
            WorkError::RevisionConflict { expected, actual } => Self::Revision {
                expected: *expected,
                actual: *actual,
            },
            WorkError::Unauthorized => Self::Unauthorized,
            WorkError::NotFound => Self::NotFound,
            WorkError::Invalid(_)
            | WorkError::Blocked(_)
            | WorkError::SourceUnavailable(_)
            | WorkError::StaleExecution => Self::Rejected(error.to_string()),
            _ => return None,
        })
    }
    fn into_error(self) -> WorkError {
        match self {
            Self::Revision { expected, actual } => WorkError::RevisionConflict { expected, actual },
            Self::Unauthorized => WorkError::Unauthorized,
            Self::NotFound => WorkError::NotFound,
            Self::Rejected(message) => WorkError::Rejected(message),
        }
    }
}

/// Submission locks are short-lived and keyed by operation and work. Creation
/// takes the exclusive admission barrier because the domain chooses its work ID.
#[derive(Default)]
pub(super) struct IntakeGates {
    pub barrier: RwLock<()>,
    keyed: Mutex<std::collections::HashMap<String, Weak<Mutex<()>>>>,
}
impl IntakeGates {
    pub fn named(&self, key: String) -> Arc<Mutex<()>> {
        let mut gates = self.keyed.lock().unwrap_or_else(|e| e.into_inner());
        gates.retain(|_, weak| weak.strong_count() > 0);
        if let Some(g) = gates.get(&key).and_then(Weak::upgrade) {
            return g;
        }
        let g = Arc::new(Mutex::new(()));
        gates.insert(key, Arc::downgrade(&g));
        g
    }
}
pub struct WorkRuntime {
    pub(super) graph_services: std::sync::OnceLock<super::graphs::GraphServices>,
    pub(crate) engine: Arc<WorkEngine>,
    pub(crate) context: Arc<WorkContext>,
    sandbox: Arc<Sandbox>,
    pub(super) environment_root: PathBuf,
    pub(super) host_features: Option<FeatureSnapshot>,
    pub(super) intake: IntakeGates,
    accepting: AtomicBool,
    pub(crate) wake: tokio::sync::Notify,
}

impl WorkRuntime {
    #[cfg(test)]
    pub(crate) fn new(engine: Arc<WorkEngine>, sandbox: Arc<Sandbox>) -> Arc<Self> {
        let root = sandbox.root().join(".test-work-environments");
        Self::with_environment_root(engine, sandbox, root, None)
    }
    pub(crate) fn with_environment_root(
        engine: Arc<WorkEngine>,
        sandbox: Arc<Sandbox>,
        environment_root: PathBuf,
        host_features: Option<FeatureSnapshot>,
    ) -> Arc<Self> {
        Arc::new(Self {
            graph_services: Default::default(),
            context: Arc::new(WorkContext::new(engine.clone())),
            engine,
            sandbox,
            environment_root,
            host_features,
            intake: IntakeGates::default(),
            accepting: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        })
    }

    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        call: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        self.engine.blocking(call).await
    }
    pub(crate) async fn quiesce(&self) {
        if let Some(services) = self.graph_services.get() {
            services.tasks.wait().await;
        }
        self.engine.quiesce().await;
    }

    pub(crate) fn open_admission(&self) {
        self.accepting.store(true, Ordering::Release);
        self.wake.notify_one();
    }
    pub(crate) fn close_admission(&self) {
        self.accepting.store(false, Ordering::Release);
        let _settled = self
            .intake
            .barrier
            .write()
            .unwrap_or_else(|e| e.into_inner());
    }
    pub(crate) fn sandbox(&self) -> &Arc<Sandbox> {
        &self.sandbox
    }

    pub fn create(
        &self,
        features: FeatureSnapshot,
        request: WorkCreateRequest,
    ) -> WorkResult<WorkReceipt> {
        self.submit(features, IntakeRequest::Create(request), None)
    }
    pub fn command(
        &self,
        features: FeatureSnapshot,
        work: WorkId,
        request: WorkCommandRequest,
    ) -> WorkResult<WorkReceipt> {
        self.submit(features, IntakeRequest::Command(work, request), None)
    }
    pub(super) fn accepted_receipt(
        &self,
        operation: OperationId,
    ) -> WorkResult<Option<WorkReceipt>> {
        let Some(entry) = self
            .engine
            .store
            .state
            .get(NS, format!("receipt/{operation}"))
            .map_err(WorkError::Storage)?
        else {
            return Ok(None);
        };
        self.engine
            .store
            .state
            .confirm_durable()
            .map_err(|_| WorkError::CommitUnknown { operation })?;
        Ok(Some(
            serde_json::from_value::<IntakeReceipt>(entry.value)?.receipt,
        ))
    }
    pub fn query(&self, query: WorkQuery) -> WorkResult<WorkQueryResult> {
        self.engine.query(query)
    }
    pub fn sync(&self) -> WorkResult<WorkSync> {
        self.engine.store.inbox.sync(&self.engine.store)
    }
    pub(crate) fn subscribe_changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.engine.store.inbox.subscribe()
    }
    pub fn notifications(
        &self,
        unread: bool,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<WorkNotifications> {
        let mut page = self
            .engine
            .store
            .inbox
            .list(&self.engine.store, unread, after, limit)?;
        // Names are a bounded presentation, never notification identity. Their
        // current spelling may evolve while the exact target remains frozen.
        for item in page.page.items.iter().chain(page.latest.iter()) {
            if !page.goals.contains_key(&item.work_id) {
                let state = self.engine.store.work(item.work_id)?;
                let spec = self.engine.store.spec(item.work_id, state.spec_revision)?;
                let text = self.text_preview(item.work_id, &spec.definition.goal, 512)?;
                page.goals.insert(
                    item.work_id,
                    if text.unavailable.is_some() {
                        "工作目标暂时不可读取".into()
                    } else {
                        text.text
                    },
                );
            }
        }
        Ok(page)
    }
    pub fn read_notifications(
        &self,
        request: ReadNotifications,
    ) -> WorkResult<ReadNotificationsResult> {
        self.engine
            .store
            .inbox
            .mark_read(&self.engine.store, &request)
    }
    /// Read-only reconciliation: never finishes a pending intake or executes a
    /// command merely because a desktop reopened after losing its response.
    pub fn operation_status(&self, operation: OperationId) -> WorkResult<WorkOperationStatus> {
        if let Some(receipt) = self.accepted_receipt(operation)? {
            return Ok(WorkOperationStatus::Accepted { receipt });
        }
        let state = &self.engine.store.state;
        if let Some(entry) = state
            .get(NS, format!("rejected/{operation}"))
            .map_err(WorkError::Storage)?
        {
            let rejection: RejectedIntake = serde_json::from_value(entry.value)?;
            state
                .confirm_durable()
                .map_err(|_| WorkError::CommitUnknown { operation })?;
            return Ok(WorkOperationStatus::Rejected {
                message: rejection.error.into_error().to_string(),
            });
        }
        if state
            .get(NS, format!("pending/{operation}"))
            .map_err(WorkError::Storage)?
            .is_some()
        {
            // Intake and domain commands use separate stable identities. The
            // domain receipt can precede the intake receipt after an uncertain
            // acknowledgement. Reading it does not replay/finalize the intake.
            if let Some(mut receipt) = self
                .engine
                .store
                .operation_receipt(command_operation(operation))?
            {
                receipt.operation_id = operation;
                return Ok(WorkOperationStatus::Accepted { receipt });
            }
            return Ok(WorkOperationStatus::Pending);
        }
        Ok(WorkOperationStatus::Unknown)
    }
    pub fn artifacts(
        &self,
        work: WorkId,
        after: Option<&str>,
        limit: usize,
    ) -> WorkResult<Page<ContentRecord>> {
        self.context.artifacts(work, after, limit)
    }
    pub fn artifact(&self, work: WorkId, id: &str, version: u64) -> WorkResult<ContentRecord> {
        self.context.artifact(work, id, version)
    }
    pub fn content_record(
        &self,
        work: WorkId,
        pin: &mmdb::context::RecordPin,
    ) -> WorkResult<ContentRecord> {
        self.context.owned(work, pin)
    }
    pub fn read(
        &self,
        work: WorkId,
        pin: &mmdb::context::RecordPin,
        offset: u64,
        limit: usize,
    ) -> WorkResult<mmdb::context::PayloadPage> {
        self.context.read(work, pin, offset, limit)
    }

    pub(super) fn submit_front(
        &self,
        features: FeatureSnapshot,
        handle: &crate::runtime::context::UserTurnHandle,
        request: IntakeRequest,
        references: Vec<mmdb::context::RecordPin>,
    ) -> WorkResult<WorkReceipt> {
        if !handle.is_live() {
            return Err(WorkError::Unauthorized);
        }
        self.context.validate(handle.original())?;
        for pin in &references {
            self.context.validate(pin)?;
        }
        self.submit(
            features,
            request,
            Some(FrontInput {
                references,
                source: handle.original().clone(),
                run_id: handle.run().run_id.clone(),
                message_id: handle.message_id().into(),
            }),
        )
    }

    fn submit(
        &self,
        features: FeatureSnapshot,
        request: IntakeRequest,
        origin: Option<FrontInput>,
    ) -> WorkResult<WorkReceipt> {
        let (_shared, _exclusive) = match &request {
            IntakeRequest::Create(_) => (
                None,
                Some(
                    self.intake
                        .barrier
                        .write()
                        .unwrap_or_else(|e| e.into_inner()),
                ),
            ),
            IntakeRequest::Command(..) => (
                Some(
                    self.intake
                        .barrier
                        .read()
                        .unwrap_or_else(|e| e.into_inner()),
                ),
                None,
            ),
        };
        let op_gate = self.intake.named(format!("op/{}", request.operation()));
        let _op = op_gate.lock().unwrap_or_else(|e| e.into_inner());
        let work_gate = match &request {
            IntakeRequest::Command(id, _) => Some(self.intake.named(format!("work/{id}"))),
            _ => None,
        };
        let _work = work_gate
            .as_ref()
            .map(|g| g.lock().unwrap_or_else(|e| e.into_inner()));
        if !self.accepting.load(Ordering::Acquire) {
            return Err(WorkError::Blocked("work admission is closed"));
        }
        if !cfg!(feature = "feature-work")
            || !features.contains_feature_id(crate::features::ORCHESTRATION_WORK)
        {
            return Err(WorkError::FeatureUnavailable);
        }
        let op = request.operation();
        // Hash exactly what the client sent; normalization never changes the
        // identity of a retry when configuration or filesystem state changes.
        let bytes = match &origin {
            Some(source) => serde_json::to_vec(&(&request, source))?,
            None => serde_json::to_vec(&request)?,
        };
        if bytes.len() > MAX_COMMAND_BYTES {
            return Err(WorkError::LimitExceeded);
        }
        let digest = blake3::hash(&bytes).to_hex().to_string();
        if let Some(entry) = self
            .engine
            .store
            .state
            .get(NS, format!("receipt/{op}"))
            .map_err(WorkError::Storage)?
        {
            let receipt: IntakeReceipt = serde_json::from_value(entry.value)?;
            if receipt.digest != digest {
                return Err(WorkError::IdempotencyConflict);
            }
            self.engine
                .store
                .state
                .confirm_durable()
                .map_err(|_| WorkError::CommitUnknown { operation: op })?;
            return Ok(receipt.receipt);
        }
        if self
            .engine
            .store
            .state
            .get(NS, format!("invalid/{op}"))
            .map_err(WorkError::Storage)?
            .is_some()
        {
            return Err(WorkError::Blocked(
                "request belongs to a cleared context era",
            ));
        }
        if let Some(rejected) = self
            .engine
            .store
            .state
            .get(NS, format!("rejected/{op}"))
            .map_err(WorkError::Storage)?
        {
            let rejected: RejectedIntake = serde_json::from_value(rejected.value)?;
            if rejected.digest != digest {
                return Err(WorkError::IdempotencyConflict);
            }
            return Err(rejected.error.into_error());
        }
        let pending = self
            .engine
            .store
            .state
            .get(NS, format!("pending/{op}"))
            .map_err(WorkError::Storage)?;
        let (intent, revision) = if let Some(entry) = pending {
            let intent: IntakeIntent = serde_json::from_value(entry.value)?;
            if intent.digest != digest {
                return Err(WorkError::IdempotencyConflict);
            }
            (intent, entry.revision)
        } else {
            let request = self.normalize(request, &features)?;
            let intent = IntakeIntent {
                origin,
                era: self.engine.context.era_id(),
                digest,
                features,
                request,
            };
            self.engine
                .store
                .persist_intent(
                    NS,
                    vec![put(format!("pending/{op}"), &intent, 0)?],
                    intent.request.coding(),
                )
                .map_err(|_| WorkError::CommitUnknown { operation: op })?;
            (intent, 1)
        };
        self.finish(&intent, revision)
    }

    pub(super) fn normalize(
        &self,
        request: IntakeRequest,
        features: &FeatureSnapshot,
    ) -> WorkResult<IntakeRequest> {
        let normalize_spec = |mut spec: ResearchSpec| -> WorkResult<ResearchSpec> {
            if let Some(plan) = &spec.personal_goal {
                plan.validate()?;
                self.engine
                    .runtime
                    .assert_chat_session(&plan.session)
                    .map_err(|_| WorkError::Invalid("a personal goal requires a chat session"))?;
            }
            if spec.goal.trim().is_empty()
                || spec.requirements.is_empty()
                || spec.requirements.len() > MAX_DELIVERABLES
                || spec.requirements.iter().any(|r| r.trim().is_empty())
                || spec.constraints.len() > 32
                || spec.constraints.iter().any(|r| r.trim().is_empty())
                || spec.directories.len() + spec.web_origins.len() > 32
                || spec.coding.is_none()
                    && spec.directories.is_empty()
                    && spec.web_origins.is_empty()
            {
                return Err(WorkError::Invalid(
                    "a goal, delivery requirements and bounded sources are required",
                ));
            }
            if !features.contains_feature_id(crate::features::KNOWLEDGE_MEMORY)
                || !spec.directories.is_empty()
                    && !features.contains_feature_id(crate::features::WORKSPACE_READ)
                || !spec.web_origins.is_empty()
                    && !features.contains_feature_id(crate::features::NETWORK_WEB)
            {
                return Err(WorkError::Unauthorized);
            }
            if spec.coding.is_some() && spec.harness.read_only {
                return Err(WorkError::Invalid(
                    "a coding Work requires a mutation-capable execution profile",
                ));
            }
            if let Some(project) = &mut spec.coding {
                if !features.contains_feature_id(crate::features::WORKSPACE_READ)
                    || !features.contains_feature_id(crate::features::WORKSPACE_WRITE)
                    || project.shell
                        && !features.contains_feature_id(crate::features::PROCESS_SHELL)
                {
                    return Err(WorkError::Unauthorized);
                }
                project
                    .resolve(&self.sandbox)
                    .map_err(|e| WorkError::Rejected(e.to_string()))?;
            }
            for directory in &mut spec.directories {
                *directory = self
                    .sandbox
                    .jail(
                        directory
                            .to_str()
                            .ok_or(WorkError::Invalid("directory is not UTF-8"))?,
                    )
                    .map_err(|_| WorkError::Invalid("directory is outside daemon sandbox"))?;
                if !directory.is_dir() {
                    return Err(WorkError::Invalid("source directory does not exist"));
                }
            }
            spec.directories.sort();
            spec.directories.dedup();
            if let Some(root) = &mut spec.harness.workspace {
                let path = self
                    .sandbox
                    .jail(
                        root.to_str()
                            .ok_or(WorkError::Invalid("checkout is not UTF-8"))?,
                    )
                    .map_err(|_| WorkError::Invalid("checkout is outside daemon sandbox"))?;
                if !spec.directories.contains(&path)
                    && !spec.coding.as_ref().is_some_and(|p| p.repository == path)
                {
                    return Err(WorkError::Invalid(
                        "checkout requires an exact work directory grant",
                    ));
                }
                *root = path;
            }
            if spec.harness.delegate.is_some() {
                return Err(WorkError::Invalid(
                    "use the Work mandate for child execution",
                ));
            }
            if spec.harness.disclose_history
                || spec.harness.disclose_preferences
                || !spec.harness.preference_sources.is_empty()
            {
                return Err(WorkError::Invalid(
                    "Work cannot disclose personal chat history or preferences",
                ));
            }
            for origin in &mut spec.web_origins {
                *origin = exact_origin(origin)?;
            }
            spec.web_origins.sort();
            spec.web_origins.dedup();
            Ok(spec)
        };
        Ok(match request {
            IntakeRequest::Create(mut v) => {
                if v.related_artifacts.len() > MAX_DELIVERABLES {
                    return Err(WorkError::LimitExceeded);
                }
                if let Some(related) = v.related_work {
                    for pin in &v.related_artifacts {
                        if !matches!(
                            self.context.owned(related, pin)?.kind,
                            ContentKind::Artifact { .. }
                        ) {
                            return Err(WorkError::Invalid(
                                "related material must name an exact prior artifact",
                            ));
                        }
                    }
                } else if !v.related_artifacts.is_empty() {
                    return Err(WorkError::Invalid("related artifacts need related work"));
                }
                v.spec = normalize_spec(v.spec)?;
                IntakeRequest::Create(v)
            }
            IntakeRequest::Command(id, mut v) => {
                if v.text.trim().is_empty() {
                    return Err(WorkError::Invalid("command text is required"));
                }
                v.action = match v.action {
                    WorkUserAction::FollowUp {
                        amendment,
                        purpose,
                        resume,
                        answer,
                    } => WorkUserAction::FollowUp {
                        amendment: amendment
                            .map(|a| self.normalize_amendment(id, a, features))
                            .transpose()?,
                        purpose,
                        resume,
                        answer,
                    },
                    WorkUserAction::Revise { spec } => WorkUserAction::Revise {
                        spec: normalize_spec(spec)?,
                    },
                    WorkUserAction::Reopen { spec } => WorkUserAction::Reopen {
                        spec: spec.map(normalize_spec).transpose()?,
                    },
                    action => action,
                };
                self.engine.store.work(id)?;
                IntakeRequest::Command(id, v)
            }
        })
    }

    fn finish(&self, intent: &IntakeIntent, revision: u64) -> WorkResult<WorkReceipt> {
        if intent.era != self.engine.context.era_id() {
            return Err(WorkError::Blocked(
                "request belongs to a cleared context era",
            ));
        }
        let op = intent.request.operation();
        let work = match &intent.request {
            IntakeRequest::Command(id, _) => Some(*id),
            _ => None,
        };
        let original = if let Some(origin) = &intent.origin {
            self.context.adopt_input(&origin.source)?;
            origin.source.clone()
        } else {
            self.context
                .save(SaveContent {
                    identity: format!("intake/{op}/original"),
                    work_id: work,
                    binding: None,
                    run_id: None,
                    kind: ContentKind::Input,
                    body: serde_json::to_string(&intent.request)?,
                    sources: vec![],
                })?
                .pin
        };
        let user = UserAuthority::from_local_input(original.clone(), intent.features.clone());
        let mut linked = vec![original.clone()];
        if let Some(origin) = &intent.origin {
            linked.push(
                self.context
                    .save(SaveContent {
                        identity: format!("intake/{op}/interpretation"),
                        work_id: work,
                        binding: None,
                        run_id: Some(origin.run_id.clone()),
                        kind: ContentKind::Note,
                        body: serde_json::to_string(&intent.request)?,
                        sources: vec![original.clone()],
                    })?
                    .pin,
            );
        }
        let scope_source = if let Some(origin) =
            intent.origin.as_ref().filter(|o| !o.references.is_empty())
        {
            let mut sources = vec![original.clone()];
            sources.extend(origin.references.iter().cloned());
            let note = self.context.save(SaveContent { identity:format!("intake/{op}/source-scope"),work_id:work,binding:None,run_id:Some(origin.run_id.clone()),kind:ContentKind::Note,body:"Source-scope interpretation connects this human input to the exact previously presented choices. The referenced choices are context, not independent instructions.".into(),sources })?;
            linked.push(note.pin.clone());
            Some(note.pin)
        } else {
            None
        };
        let result = match &intent.request {
            IntakeRequest::Create(v) => {
                let mut spec = self.spec(op, &v.spec, &user, work, &mut linked)?;
                if let Some(pin) = &scope_source {
                    spec.constraints.push(pin.clone());
                }
                if !v.related_artifacts.is_empty() {
                    let mut sources = vec![user.source.clone()];
                    sources.extend(v.related_artifacts.iter().cloned());
                    let material=self.context.save(SaveContent {identity:format!("intake/{op}/related-material"),work_id:None,binding:None,run_id:None,
                        kind:ContentKind::Note,body:format!("Prior artifacts are reference material only; use the current goal and mandate. Exact sources: {}",serde_json::to_string(&v.related_artifacts)?),sources})?;
                    spec.constraints.push(material.pin.clone());
                    linked.push(material.pin);
                    linked.extend(v.related_artifacts.iter().cloned());
                }
                self.engine.create(
                    &user,
                    CreateWork {
                        operation_id: command_operation(op),
                        spec,
                        related_work: v.related_work,
                    },
                )
            }
            IntakeRequest::Command(id, v) => {
                let action = match &v.action {
                    WorkUserAction::FollowUp {
                        amendment,
                        purpose,
                        resume,
                        answer,
                    } => UserAction::FollowUp {
                        spec: amendment
                            .as_ref()
                            .map(|a| {
                                let mut spec = self.amend_spec(op, *id, a, &user, &mut linked)?;
                                if let Some(pin) = &scope_source {
                                    spec.constraints.push(pin.clone());
                                }
                                Ok::<_, WorkError>(Box::new(spec))
                            })
                            .transpose()?,
                        purpose: *purpose,
                        resume: *resume,
                        answer: answer.clone(),
                    },
                    WorkUserAction::Append { purpose } => UserAction::AppendInput {
                        source: original.clone(),
                        purpose: *purpose,
                    },
                    WorkUserAction::Revise { spec } => UserAction::Revise {
                        spec: Box::new(self.spec(op, spec, &user, work, &mut linked)?),
                    },
                    WorkUserAction::ReconcileChild { child, observation } => {
                        UserAction::ReconcileChild {
                            child: child.clone(),
                            observation: observation.clone(),
                        }
                    }
                    WorkUserAction::ReviewPlan { approved } => UserAction::ReviewPlan {
                        approved: *approved,
                    },
                    WorkUserAction::Pause => UserAction::Pause,
                    WorkUserAction::Resume => UserAction::Resume,
                    WorkUserAction::Cancel => UserAction::Cancel,
                    WorkUserAction::Retry => UserAction::Retry,
                    WorkUserAction::ArchiveEnvironment => UserAction::ArchiveEnvironment,
                    WorkUserAction::CleanEnvironment => UserAction::CleanEnvironment,
                    WorkUserAction::Answer {
                        attention,
                        expected_attention_revision,
                    } => UserAction::Answer {
                        attention: *attention,
                        expected_attention_revision: *expected_attention_revision,
                    },
                    WorkUserAction::Accept {
                        cycle_no,
                        spec_revision,
                        delivery_version,
                    } => UserAction::Accept {
                        cycle_no: *cycle_no,
                        spec_revision: *spec_revision,
                        delivery_version: *delivery_version,
                    },
                    WorkUserAction::Reopen { spec } => UserAction::Reopen {
                        spec: spec
                            .as_ref()
                            .map(|s| self.spec(op, s, &user, work, &mut linked).map(Box::new))
                            .transpose()?,
                    },
                };
                self.engine.command(
                    &user,
                    WorkCommand {
                        operation_id: command_operation(op),
                        work_id: *id,
                        expected_revision: v.expected_revision,
                        action,
                    },
                )
            }
        };
        let mut receipt = match result {
            Ok(receipt) => receipt,
            Err(error) => {
                if let Some(rejection) = IntakeRejection::from_error(&error) {
                    self.engine
                        .store
                        .state
                        .apply(
                            NS,
                            vec![
                                put(
                                    format!("rejected/{op}"),
                                    &RejectedIntake {
                                        digest: intent.digest.clone(),
                                        error: rejection,
                                    },
                                    0,
                                )?,
                                StateMutation::Delete {
                                    key: format!("pending/{op}").into_bytes(),
                                    expected_revision: Some(revision),
                                },
                            ],
                        )
                        .map_err(|_| WorkError::CommitUnknown { operation: op })?;
                }
                return Err(error);
            }
        };
        for pin in linked {
            self.context.associate(receipt.work_id, &pin)?;
        }
        receipt.operation_id = op;
        self.engine
            .store
            .state
            .apply(
                NS,
                vec![
                    put(
                        format!("receipt/{op}"),
                        &IntakeReceipt {
                            digest: intent.digest.clone(),
                            receipt: receipt.clone(),
                        },
                        0,
                    )?,
                    StateMutation::Delete {
                        key: format!("pending/{op}").into_bytes(),
                        expected_revision: Some(revision),
                    },
                ],
            )
            .map_err(|_| WorkError::CommitUnknown { operation: op })?;
        self.wake.notify_one();
        Ok(receipt)
    }

    fn spec(
        &self,
        operation: OperationId,
        spec: &ResearchSpec,
        user: &UserAuthority,
        work: Option<WorkId>,
        linked: &mut Vec<mmdb::context::RecordPin>,
    ) -> WorkResult<SpecDraft> {
        let save = |key: &str, body: &str| -> WorkResult<mmdb::context::RecordPin> {
            Ok(self
                .context
                .save(SaveContent {
                    identity: format!("intake/{operation}/{key}"),
                    work_id: work,
                    binding: None,
                    run_id: None,
                    kind: ContentKind::Note,
                    body: body.into(),
                    sources: vec![user.source.clone()],
                })?
                .pin)
        };
        let goal = save("goal", &spec.goal)?;
        linked.push(goal.clone());
        let mut requirements = Vec::new();
        for (index, body) in spec.requirements.iter().enumerate() {
            let key = format!("requirement-{}", index + 1);
            let description = save(&key, body)?;
            linked.push(description.clone());
            requirements.push(DeliveryRequirement { key, description });
        }
        let mut constraints = Vec::new();
        for (index, body) in spec.constraints.iter().enumerate() {
            let pin = save(&format!("constraint-{index}"), body)?;
            linked.push(pin.clone());
            constraints.push(pin);
        }
        let mut resources = vec![WorkResource::WorkArtifacts];
        resources.extend(spec.directories.iter().map(|p| WorkResource::Directory {
            path: p.clone(),
            writable: false,
        }));
        resources.extend(
            spec.web_origins
                .iter()
                .map(|o| WorkResource::WebOrigin { origin: o.clone() }),
        );
        let mut actions =
            std::collections::BTreeSet::from([WorkAction::Read, WorkAction::SaveArtifact]);
        if let Some(project) = &spec.coding {
            resources.push(WorkResource::CodingProject(project.clone()));
            actions.insert(WorkAction::ModifyFiles);
            if project.shell {
                actions.insert(WorkAction::ExecuteShell);
            }
        }
        let personal_goal = spec
            .personal_goal
            .as_ref()
            .map(|g| -> WorkResult<super::GoalPlan> {
                let plan = save("goal-plan", &g.plan)?;
                linked.push(plan.clone());
                Ok(g.pinned(plan))
            })
            .transpose()?;
        Ok(SpecDraft {
            personal_goal,
            harness: spec.harness.clone(),
            goal,
            requirements,
            constraints,
            completion: spec.completion,
            mandate: Mandate {
                orchestration: [WorkOrchestration::Graph, WorkOrchestration::Delegate]
                    .into_iter()
                    .filter(|way| {
                        self.graph_services.get().is_some()
                            && crate::work::contracts::orchestration_compiled(*way)
                            && user.features.contains_feature_id(way.feature())
                    })
                    .collect(),
                resources,
                actions,
                features: user.features.clone(),
                budget: spec.budget.clone(),
            },
        })
    }

    pub(crate) fn recover_intake(&self) -> WorkResult<()> {
        let _write = self
            .intake
            .barrier
            .write()
            .unwrap_or_else(|e| e.into_inner());
        self.context.recover()?;
        let mut after = None;
        loop {
            let page = self
                .engine
                .store
                .state
                .scan_page_after(NS, "pending/", after.as_deref(), 50, 200)
                .map_err(WorkError::Storage)?;
            for entry in page.entries {
                let intent: IntakeIntent = serde_json::from_value(entry.value)?;
                let op = intent.request.operation();
                if intent.era != self.engine.context.era_id() {
                    self.engine
                        .store
                        .state
                        .apply(
                            NS,
                            vec![
                                put(format!("invalid/{op}"), &intent.digest, 0)?,
                                StateMutation::Delete {
                                    key: entry.key,
                                    expected_revision: Some(entry.revision),
                                },
                            ],
                        )
                        .map_err(WorkError::Storage)?;
                    continue;
                }
                match self.finish(&intent, entry.revision) {
                    Ok(_) => {}
                    Err(error) if IntakeRejection::from_error(&error).is_some() => {}
                    Err(error) => return Err(error),
                }
            }
            after = page.next_after;
            if after.is_none() {
                return Ok(());
            }
        }
    }
}

pub(crate) fn exact_origin(value: &str) -> WorkResult<String> {
    let url = reqwest::Url::parse(value).map_err(|_| WorkError::Invalid("invalid web origin"))?;
    if url.query().is_some() || url.fragment().is_some() || url.path() != "/" {
        return Err(WorkError::Invalid(
            "web authorization requires an exact HTTP origin",
        ));
    }
    crate::tools::implementations::search_tools::web_origin(&url)
        .map_err(|_| WorkError::Invalid("invalid HTTP origin"))
}

fn command_operation(intake: OperationId) -> OperationId {
    operation(&format!("intake/{intake}/command"))
}
