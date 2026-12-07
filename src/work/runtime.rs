//! The transport-facing work interface. Adapters provide text and intent;
//! trusted authority, durable originals and domain commands are coordinated here.
use super::environment::ResolveCodingProject;
use super::{
    context::{SaveContent, WorkContext},
    execution::WorkControl,
    store::WorkStore,
    *,
};
use crate::{runtime::store::RuntimeStore, tools::sandbox::Sandbox};
use miumiu_core::{FeatureSnapshot, WorkId};
use mmdb::{
    context::{ContextAccess, RecordPin},
    native_memory::{Actor, MemoryDatabase, OperationId},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
};

pub use miumiu_contracts::work::{
    ResearchSpec, WorkCommandRequest, WorkCreateRequest, WorkUserAction,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) enum IntakeRequest {
    Create(WorkCreateRequest),
    Command(WorkId, WorkCommandRequest),
}
impl IntakeRequest {
    pub(super) fn operation(&self) -> OperationId {
        match self {
            Self::Create(v) => v.operation_id,
            Self::Command(_, v) => v.operation_id,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrontInput {
    source: RecordPin,
    run_id: String,
    message_id: String,
}

#[derive(Default)]
pub(super) struct IntakeGates {
    pub barrier: RwLock<()>,
    keyed: Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>,
}
impl IntakeGates {
    pub fn named(&self, key: String) -> Arc<Mutex<()>> {
        let mut gates = self.keyed.lock().unwrap_or_else(|e| e.into_inner());
        gates.retain(|_, weak| weak.strong_count() > 0);
        if let Some(g) = gates.get(&key).and_then(std::sync::Weak::upgrade) {
            return g;
        }
        let g = Arc::new(Mutex::new(()));
        gates.insert(key, Arc::downgrade(&g));
        g
    }
}

pub struct WorkRuntime {
    pub(super) graph_services: std::sync::OnceLock<super::graphs::GraphServices>,
    pub(crate) store: WorkStore,
    pub(crate) runtime: Arc<RuntimeStore>,
    pub(crate) database: Arc<MemoryDatabase>,
    pub(crate) access: ContextAccess,
    pub(super) control: Mutex<HashMap<WorkId, Arc<Mutex<WorkControl>>>>,
    pub(super) defaults: WorkBudget,
    pub(super) activity: Arc<crate::runtime::blocking::BlockingTasks>,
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
    pub(crate) fn new(
        runtime: Arc<RuntimeStore>,
        database: Arc<MemoryDatabase>,
        owner: &str,
        sandbox: Arc<Sandbox>,
    ) -> WorkResult<Arc<Self>> {
        let root = sandbox.root().join(".test-work-environments");
        Self::with_options(
            runtime,
            database,
            owner,
            WorkBudget::default(),
            sandbox,
            root,
            None,
        )
    }

    pub fn with_options(
        runtime: Arc<RuntimeStore>,
        database: Arc<MemoryDatabase>,
        owner: &str,
        defaults: WorkBudget,
        sandbox: Arc<Sandbox>,
        environment_root: PathBuf,
        host_features: Option<FeatureSnapshot>,
    ) -> WorkResult<Arc<Self>> {
        let access = ContextAccess::new(owner, Actor::System);
        database
            .context(access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let store = WorkStore::open(runtime.shared_state(), owner)?;
        let context = Arc::new(WorkContext::new(
            store.clone(),
            runtime.clone(),
            database.clone(),
            access.clone(),
        ));
        Ok(Arc::new(Self {
            graph_services: Default::default(),
            store,
            runtime,
            database,
            access,
            control: Mutex::new(Default::default()),
            defaults,
            activity: Arc::default(),
            context,
            sandbox,
            environment_root,
            host_features,
            intake: IntakeGates::default(),
            accepting: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        }))
    }

    pub(crate) async fn blocking<T: Send + 'static>(
        &self,
        call: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    ) -> anyhow::Result<T> {
        self.activity.run(call).await?
    }

    pub(crate) async fn quiesce(&self) {
        if let Some(services) = self.graph_services.get() {
            services.tasks.wait().await;
        }
        self.activity.drain().await;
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
        self.create_with_origin(features, request, None)
    }

    pub fn command(
        &self,
        features: FeatureSnapshot,
        work: WorkId,
        request: WorkCommandRequest,
    ) -> WorkResult<WorkReceipt> {
        self.command_with_origin(features, work, request, None)
    }

    pub(super) fn accepted_receipt(&self, operation: OperationId) -> WorkResult<Option<WorkReceipt>> {
        self.store.receipt(operation)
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

    pub fn content_record(&self, work: WorkId, pin: &RecordPin) -> WorkResult<ContentRecord> {
        self.context.owned(work, pin)
    }

    pub fn read(
        &self,
        work: WorkId,
        pin: &RecordPin,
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
    ) -> WorkResult<WorkReceipt> {
        if !handle.is_live() {
            return Err(WorkError::Unauthorized);
        }
        self.context.validate(handle.original())?;
        let origin = Some(FrontInput {
            source: handle.original().clone(),
            run_id: handle.run().run_id.clone(),
            message_id: handle.message_id().into(),
        });
        match request {
            IntakeRequest::Create(req) => self.create_with_origin(features, req, origin),
            IntakeRequest::Command(id, req) => self.command_with_origin(features, id, req, origin),
        }
    }

    fn ensure_admitting(&self, features: &FeatureSnapshot) -> WorkResult<()> {
        if !self.accepting.load(Ordering::Acquire) {
            return Err(WorkError::Blocked("work admission is closed"));
        }
        if !cfg!(feature = "feature-work")
            || !features.contains_feature_id(crate::features::ORCHESTRATION_WORK)
        {
            return Err(WorkError::FeatureUnavailable);
        }
        Ok(())
    }

    fn create_with_origin(
        &self,
        features: FeatureSnapshot,
        mut request: WorkCreateRequest,
        origin: Option<FrontInput>,
    ) -> WorkResult<WorkReceipt> {
        let _exclusive = self
            .intake
            .barrier
            .write()
            .unwrap_or_else(|e| e.into_inner());
        self.ensure_admitting(&features)?;
        let raw_len = match &origin {
            Some(source) => serde_json::to_vec(&(&request, source))?.len(),
            None => serde_json::to_vec(&request)?.len(),
        };
        if raw_len > MAX_COMMAND_BYTES {
            return Err(WorkError::LimitExceeded);
        }
        let op = request.operation_id;
        let (original_pin, saved_original) = match &origin {
            Some(o) => (o.source.clone(), None),
            None => {
                let record = self.context.save(SaveContent {
                    identity: format!("intake/{op}/original"),
                    work_id: None,
                    binding: None,
                    run_id: None,
                    kind: ContentKind::Input,
                    body: serde_json::to_string(&request)?,
                    sources: vec![],
                })?;
                let pin = record.pin.clone();
                (pin, Some(record))
            }
        };
        let digest = engine::digest(&("create", &original_pin, &request))?;
        let associate_all =
            |work_id: WorkId, related_records: &[ContentRecord]| -> WorkResult<()> {
                if let Some(o) = &origin {
                    self.context.adopt_input(work_id, &o.source)?;
                } else if let Some(rec) = &saved_original {
                    self.context.associate_record(work_id, rec)?;
                }
                for rec in related_records {
                    self.context.associate_record(work_id, rec)?;
                }
                Ok(())
            };
        if let Some(receipt) = self.store.replay(op, &digest)? {
            let related_records = request
                .related_work
                .map(|related| {
                    request
                        .related_artifacts
                        .iter()
                        .map(|pin| self.context.owned(related, pin))
                        .collect::<WorkResult<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default();
            associate_all(receipt.work_id, &related_records)?;
            return Ok(receipt);
        }
        let user = UserAuthority::from_local_input(original_pin, features);
        self.verify_user(&user)?;
        if request.related_artifacts.len() > MAX_DELIVERABLES {
            return Err(WorkError::LimitExceeded);
        }
        let mut related_records = Vec::new();
        if let Some(related) = request.related_work {
            self.store.work(related)?;
            for pin in &request.related_artifacts {
                let record = self.context.owned(related, pin)?;
                if !matches!(record.kind, ContentKind::Artifact { .. }) {
                    return Err(WorkError::Invalid(
                        "related material must name an exact prior artifact",
                    ));
                }
                related_records.push(record);
            }
        } else if !request.related_artifacts.is_empty() {
            return Err(WorkError::Invalid("related artifacts need related work"));
        }
        request.spec = self.normalize_spec(request.spec, &user.features)?;
        let spec = self.build_spec(&request.spec, request.related_artifacts, &user.features)?;
        let receipt = self.create_work_with_digest(&user, op, spec, request.related_work, &digest)?;
        associate_all(receipt.work_id, &related_records)?;
        self.wake.notify_one();
        Ok(receipt)
    }

    fn command_with_origin(
        &self,
        features: FeatureSnapshot,
        work: WorkId,
        mut request: WorkCommandRequest,
        origin: Option<FrontInput>,
    ) -> WorkResult<WorkReceipt> {
        if request.text.trim().is_empty() {
            return Err(WorkError::Invalid("command text is required"));
        }
        let _shared = self
            .intake
            .barrier
            .read()
            .unwrap_or_else(|e| e.into_inner());
        self.ensure_admitting(&features)?;
        let raw_len = match &origin {
            Some(source) => serde_json::to_vec(&(&work, &request, source))?.len(),
            None => serde_json::to_vec(&(&work, &request))?.len(),
        };
        if raw_len > MAX_COMMAND_BYTES {
            return Err(WorkError::LimitExceeded);
        }
        let op = request.operation_id;
        let gate = self.gate(work);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let original_pin = match &origin {
            Some(o) => o.source.clone(),
            None => {
                if self.store.receipt(op)?.is_none() {
                    self.store.work(work)?;
                }
                self.context
                    .save(SaveContent {
                        identity: format!("intake/{op}/original"),
                        work_id: Some(work),
                        binding: None,
                        run_id: None,
                        kind: ContentKind::Input,
                        body: serde_json::to_string(&request)?,
                        sources: vec![],
                    })?
                    .pin
            }
        };
        let digest = engine::digest(&("user_command", &original_pin, work, &request))?;
        if let Some(receipt) = self.store.replay(op, &digest)? {
            self.refresh_control(&mut control, op, &Ok(receipt.clone()));
            if let Some(o) = &origin {
                self.context.adopt_input(receipt.work_id, &o.source)?;
            }
            return Ok(receipt);
        }
        let user = UserAuthority::from_local_input(original_pin, features);
        let resolved_spec = match &mut request.action {
            WorkUserAction::FollowUp {
                amendment: Some(patch),
                ..
            } => Some(self.apply_amendment(work, patch.clone(), &user.features)?),
            WorkUserAction::Revise { spec } => {
                let normalized = self.normalize_spec(spec.clone(), &user.features)?;
                Some(self.build_spec(&normalized, vec![], &user.features)?)
            }
            WorkUserAction::Reopen { spec: Some(spec) } => {
                let normalized = self.normalize_spec(spec.clone(), &user.features)?;
                Some(self.build_spec(&normalized, vec![], &user.features)?)
            }
            _ => None,
        };
        let result = self.command_work_locked(
            &user,
            work,
            request.expected_revision,
            op,
            &request.action,
            resolved_spec.as_ref(),
            &digest,
        );
        self.refresh_control(&mut control, op, &result);
        let receipt = result?;
        if let Some(o) = &origin {
            self.context.adopt_input(receipt.work_id, &o.source)?;
        }
        self.wake.notify_one();
        Ok(receipt)
    }

    pub(super) fn normalize(
        &self,
        request: IntakeRequest,
        features: &FeatureSnapshot,
    ) -> WorkResult<IntakeRequest> {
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
                v.spec = self.normalize_spec(v.spec, features)?;
                IntakeRequest::Create(v)
            }
            IntakeRequest::Command(id, mut v) => {
                if v.text.trim().is_empty() {
                    return Err(WorkError::Invalid("command text is required"));
                }
                self.store.work(id)?;
                v.action = match v.action {
                    WorkUserAction::FollowUp {
                        amendment,
                        purpose,
                        resume,
                        answer,
                    } => {
                        if let Some(patch) = &amendment {
                            self.apply_amendment(id, patch.clone(), features)?;
                        }
                        WorkUserAction::FollowUp {
                            amendment,
                            purpose,
                            resume,
                            answer,
                        }
                    }
                    WorkUserAction::Revise { spec } => WorkUserAction::Revise {
                        spec: self.normalize_spec(spec, features)?,
                    },
                    WorkUserAction::Reopen { spec } => WorkUserAction::Reopen {
                        spec: spec
                            .map(|s| self.normalize_spec(s, features))
                            .transpose()?,
                    },
                    action => action,
                };
                IntakeRequest::Command(id, v)
            }
        })
    }

    fn normalize_spec(
        &self,
        mut spec: ResearchSpec,
        features: &FeatureSnapshot,
    ) -> WorkResult<ResearchSpec> {
        if let Some(plan) = &spec.personal_goal {
            plan.validate()?;
            self.runtime
                .assert_chat_session(&plan.session)
                .map_err(|_| WorkError::Invalid("a personal goal requires a chat session"))?;
        }
        if spec.goal.trim().is_empty()
            || spec.goal.len() > 32 * 1024
            || spec.requirements.is_empty()
            || spec.requirements.len() > MAX_DELIVERABLES
            || spec
                .requirements
                .iter()
                .any(|r| r.trim().is_empty() || r.len() > 32 * 1024)
            || spec.constraints.len() > 32
            || spec
                .constraints
                .iter()
                .any(|r| r.trim().is_empty() || r.len() > 32 * 1024)
            || spec.directories.len() + spec.web_origins.len() > 32
            || spec.coding.is_none() && spec.directories.is_empty() && spec.web_origins.is_empty()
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
    }

    fn build_spec(
        &self,
        spec: &ResearchSpec,
        related_artifacts: Vec<RecordPin>,
        features: &FeatureSnapshot,
    ) -> WorkResult<SpecDraft> {
        let requirements = spec
            .requirements
            .iter()
            .enumerate()
            .map(|(index, description)| DeliveryRequirement {
                key: format!("requirement-{}", index + 1),
                description: description.clone(),
            })
            .collect();
        let mut constraints = spec.constraints.clone();
        if !related_artifacts.is_empty() {
            constraints.push(format!(
                "Prior artifacts are reference material only; use the current goal and mandate. Exact sources: {}",
                serde_json::to_string(&related_artifacts)?
            ));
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
        let mut actions = BTreeSet::from([WorkAction::Read, WorkAction::SaveArtifact]);
        if let Some(project) = &spec.coding {
            resources.push(WorkResource::CodingProject(project.clone()));
            actions.insert(WorkAction::ModifyFiles);
            if project.shell {
                actions.insert(WorkAction::ExecuteShell);
            }
        }
        Ok(SpecDraft {
            personal_goal: spec.personal_goal.clone(),
            harness: spec.harness.clone(),
            goal: spec.goal.clone(),
            constraints,
            requirements,
            related_artifacts,
            completion: spec.completion,
            mandate: Mandate {
                orchestration: [WorkOrchestration::Graph, WorkOrchestration::Delegate]
                    .into_iter()
                    .filter(|way| {
                        self.graph_services.get().is_some()
                            && crate::work::contracts::orchestration_compiled(*way)
                            && features.contains_feature_id(way.feature())
                    })
                    .collect(),
                resources,
                actions,
                features: features.clone(),
                budget: spec.budget.clone(),
            },
        })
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
