//! The transport-facing work interface and execution engine. Adapters provide text and intent;
//! trusted authority, durable originals and domain commands are coordinated here.
use super::environment::resolve_coding_project;
use super::{
    context::{SaveContent, WorkContext},
    execution::WorkControl,
    model::*,
    store::*,
    transition,
    *,
};
use crate::{runtime::store::RuntimeStore, tools::sandbox::Sandbox};
use miumiu_core::{FeatureSnapshot, WorkId};
use mmdb::{
    context::{ContextAccess, HistoryKind, InformationKind, RecordPin, MAX_CONTEXT_SOURCES},
    Actor, Database, OperationId,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
};

pub use miumiu_contracts::work::{
    AttentionVersion, BudgetAmendment, ResearchSpec, SpecAmendment, TextAmendment,
    WorkCommandRequest, WorkCreateRequest, WorkUserAction,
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

pub struct WorkRuntime {
    pub(super) graph_services: std::sync::OnceLock<super::graphs::GraphServices>,
    pub(crate) store: WorkStore,
    pub(crate) runtime: Arc<RuntimeStore>,
    pub(crate) database: Arc<Database>,
    pub(crate) access: ContextAccess,
    pub(super) control: Mutex<HashMap<WorkId, Arc<Mutex<WorkControl>>>>,
    prepare_gates: Mutex<HashMap<WorkId, std::sync::Weak<Mutex<()>>>>,
    pub(super) barrier: RwLock<()>,
    pub(super) defaults: WorkBudget,
    pub(super) activity: Arc<crate::runtime::blocking::BlockingTasks>,
    pub(crate) context: Arc<WorkContext>,
    sandbox: Arc<Sandbox>,
    pub(super) environment_root: PathBuf,
    pub(super) host_features: Option<FeatureSnapshot>,
    accepting: AtomicBool,
    pub(crate) wake: tokio::sync::Notify,
}

impl WorkRuntime {
    pub fn with_options(
        runtime: Arc<RuntimeStore>,
        database: Arc<Database>,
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
            prepare_gates: Mutex::new(Default::default()),
            barrier: RwLock::new(()),
            defaults,
            activity: Arc::default(),
            context,
            sandbox,
            environment_root,
            host_features,
            accepting: AtomicBool::new(false),
            wake: tokio::sync::Notify::new(),
        }))
    }

    pub(super) fn prepare_gate(&self, work: WorkId) -> Arc<Mutex<()>> {
        let mut gates = self.prepare_gates.lock().unwrap_or_else(|e| e.into_inner());
        gates.retain(|_, weak| weak.strong_count() > 0);
        if let Some(g) = gates.get(&work).and_then(std::sync::Weak::upgrade) {
            return g;
        }
        let g = Arc::new(Mutex::new(()));
        gates.insert(work, Arc::downgrade(&g));
        g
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
        let _settled = self.barrier.write().unwrap_or_else(|e| e.into_inner());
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
        if !features.contains_feature_id(crate::features::ORCHESTRATION_WORK) {
            return Err(WorkError::FeatureUnavailable);
        }
        Ok(())
    }

    fn save_original(
        &self,
        op: OperationId,
        work_id: Option<WorkId>,
        raw: &impl Serialize,
    ) -> WorkResult<ContentRecord> {
        self.context.save(SaveContent {
            identity: format!("intake/{op}/original"),
            work_id,
            binding: None,
            run_id: None,
            kind: ContentKind::Input,
            body: serde_json::to_string(raw)?,
            sources: vec![],
        })
    }

    fn check_payload_size(value: &impl Serialize) -> WorkResult<()> {
        if serde_json::to_vec(value)?.len() > MAX_COMMAND_BYTES {
            return Err(WorkError::LimitExceeded);
        }
        Ok(())
    }

    fn create_with_origin(
        &self,
        features: FeatureSnapshot,
        mut request: WorkCreateRequest,
        origin: Option<FrontInput>,
    ) -> WorkResult<WorkReceipt> {
        let _exclusive = self.barrier.write().unwrap_or_else(|e| e.into_inner());
        self.ensure_admitting(&features)?;
        match &origin {
            Some(source) => Self::check_payload_size(&(&request, source))?,
            None => Self::check_payload_size(&request)?,
        }
        let op = request.operation_id;
        let (original_pin, saved_original) = match &origin {
            Some(o) => (o.source.clone(), None),
            None => {
                let record = self.save_original(op, None, &request)?;
                (record.pin.clone(), Some(record))
            }
        };
        let digest = digest(&("create", &original_pin, &request))?;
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
        let related_records =
            self.validate_related_artifacts(request.related_work, &request.related_artifacts)?;
        if origin.is_none() {
            request.spec = self.normalize_spec(request.spec, &user.features)?;
        }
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
        let _shared = self.barrier.read().unwrap_or_else(|e| e.into_inner());
        self.ensure_admitting(&features)?;
        match &origin {
            Some(source) => Self::check_payload_size(&(&work, &request, source))?,
            None => Self::check_payload_size(&(&work, &request))?,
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
                self.save_original(op, Some(work), &request)?.pin
            }
        };
        let digest = digest(&("user_command", &original_pin, work, &request))?;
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
            WorkUserAction::Revise { spec }
            | WorkUserAction::Reopen { spec: Some(spec) } => {
                let normalized = if origin.is_some() {
                    spec.clone()
                } else {
                    self.normalize_spec(spec.clone(), &user.features)?
                };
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

    fn validate_related_artifacts(
        &self,
        related_work: Option<WorkId>,
        artifacts: &[RecordPin],
    ) -> WorkResult<Vec<ContentRecord>> {
        if artifacts.len() > MAX_DELIVERABLES {
            return Err(WorkError::LimitExceeded);
        }
        let Some(related) = related_work else {
            if !artifacts.is_empty() {
                return Err(WorkError::Invalid("related artifacts need related work"));
            }
            return Ok(Vec::new());
        };
        self.store.work(related)?;
        artifacts
            .iter()
            .map(|pin| {
                let record = self.context.owned(related, pin)?;
                if !matches!(record.kind, ContentKind::Artifact { .. }) {
                    return Err(WorkError::Invalid(
                        "related material must name an exact prior artifact",
                    ));
                }
                Ok(record)
            })
            .collect()
    }

    pub(super) fn normalize(
        &self,
        request: IntakeRequest,
        features: &FeatureSnapshot,
    ) -> WorkResult<IntakeRequest> {
        Ok(match request {
            IntakeRequest::Create(mut v) => {
                self.validate_related_artifacts(v.related_work, &v.related_artifacts)?;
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

    fn validate_personal_goal(&self, plan: &GoalPlan) -> WorkResult<()> {
        plan.validate()?;
        self.runtime
            .assert_chat_session(&plan.session)
            .map_err(|_| WorkError::Invalid("a personal goal requires a chat session"))
    }

    fn jail_directory(&self, path: &Path) -> WorkResult<PathBuf> {
        let jailed = self
            .sandbox
            .jail(path.to_str().ok_or(WorkError::Invalid("directory is not UTF-8"))?)
            .map_err(|_| WorkError::Invalid("directory is outside daemon sandbox"))?;
        if !jailed.is_dir() {
            return Err(WorkError::Invalid("source directory does not exist"));
        }
        Ok(jailed)
    }

    fn normalize_spec(
        &self,
        mut spec: ResearchSpec,
        features: &FeatureSnapshot,
    ) -> WorkResult<ResearchSpec> {
        if let Some(plan) = &spec.personal_goal {
            self.validate_personal_goal(plan)?;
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
        if spec.coding.is_some() && spec.harness.asks_plan() {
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
            resolve_coding_project(project, &self.sandbox)
                .map_err(|e| WorkError::Rejected(e.to_string()))?;
        }
        for directory in &mut spec.directories {
            *directory = self.jail_directory(directory)?;
        }
        spec.directories.sort();
        spec.directories.dedup();
        if let Some(root) = &mut spec.harness.workspace {
            let path = self
                .sandbox
                .jail(root.to_str().ok_or(WorkError::Invalid("checkout is not UTF-8"))?)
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
        if spec.harness.disclose_history || spec.harness.disclose_standing_orders {
            return Err(WorkError::Invalid(
                "Work cannot disclose personal chat history or standing orders",
            ));
        }
        for origin in &mut spec.web_origins {
            *origin = exact_origin(origin)?;
        }
        spec.web_origins.sort();
        spec.web_origins.dedup();
        Ok(spec)
    }

    fn apply_amendment(
        &self,
        work: WorkId,
        mut patch: SpecAmendment,
        features: &FeatureSnapshot,
    ) -> WorkResult<SpecDraft> {
        let mut spec = self.store.spec(work, patch.base_spec_revision)?.definition;
        let state = self.store.work(work)?;
        if state.spec_revision != patch.base_spec_revision {
            return Err(WorkError::RevisionConflict {
                expected: patch.base_spec_revision,
                actual: state.spec_revision,
            });
        }
        if let Some(plan) = &patch.personal_goal {
            self.validate_personal_goal(plan)?;
        }
        if patch
            .goal
            .as_ref()
            .is_some_and(|s| s.trim().is_empty() || s.len() > 32 * 1024)
            || patch.requirements.len() > 32
            || patch.constraints.len() > 64
        {
            return Err(WorkError::Invalid("empty goal or too many text amendments"));
        }
        if patch.add_directories.len()
            + patch.remove_directories.len()
            + patch.add_web_origins.len()
            + patch.remove_web_origins.len()
            > 64
        {
            return Err(WorkError::LimitExceeded);
        }
        for path in &mut patch.add_directories {
            if !features.contains_feature_id(crate::features::WORKSPACE_READ)
                || !spec
                    .mandate
                    .features
                    .contains_feature_id(crate::features::WORKSPACE_READ)
            {
                return Err(WorkError::Unauthorized);
            }
            *path = self.jail_directory(path)?;
        }
        for origin in &mut patch.add_web_origins {
            if !features.contains_feature_id(crate::features::NETWORK_WEB)
                || !spec
                    .mandate
                    .features
                    .contains_feature_id(crate::features::NETWORK_WEB)
            {
                return Err(WorkError::Unauthorized);
            }
            *origin = exact_origin(origin)?;
        }
        for origin in &mut patch.remove_web_origins {
            *origin = exact_origin(origin)?;
        }
        for path in &patch.remove_directories {
            if !spec
                .mandate
                .resources
                .iter()
                .any(|r| matches!(r, WorkResource::Directory { path: p, .. } if p == path))
            {
                return Err(WorkError::Invalid(
                    "removed directory does not name an existing grant",
                ));
            }
        }
        for origin in &patch.remove_web_origins {
            if !spec
                .mandate
                .resources
                .iter()
                .any(|r| matches!(r, WorkResource::WebOrigin { origin: o } if o == origin))
            {
                return Err(WorkError::Invalid(
                    "removed origin does not name an existing grant",
                ));
            }
        }
        if let Some(plan) = patch.personal_goal {
            spec.personal_goal = Some(plan);
        }
        if let Some(goal) = patch.goal {
            spec.goal = goal;
        }
        let mut next_requirement_id = spec.requirements.len() + 1;
        apply_text_amendments(
            patch.requirements,
            &mut spec.requirements,
            |r, target| r.key == target || r.description == target,
            |reqs, description| {
                while reqs
                    .iter()
                    .any(|r| r.key == format!("requirement-{next_requirement_id}"))
                {
                    next_requirement_id += 1;
                }
                let key = format!("requirement-{next_requirement_id}");
                next_requirement_id += 1;
                DeliveryRequirement { key, description }
            },
            |item, text| item.description = text,
        )?;
        if spec.requirements.is_empty() || spec.requirements.len() > MAX_DELIVERABLES {
            return Err(WorkError::Invalid(
                "a bounded delivery agreement must remain",
            ));
        }
        apply_text_amendments(
            patch.constraints,
            &mut spec.constraints,
            |c, target| c == target,
            |_, text| text,
            |item, text| *item = text,
        )?;
        if spec.constraints.len() > 64 {
            return Err(WorkError::Invalid("too many constraints"));
        }
        spec.mandate.resources.retain(|r| match r {
            WorkResource::Directory { path, .. } => !patch.remove_directories.contains(path),
            WorkResource::WebOrigin { origin } => !patch.remove_web_origins.contains(origin),
            _ => true,
        });
        for resource in patch
            .add_directories
            .into_iter()
            .map(|p| WorkResource::Directory {
                path: p,
                writable: false,
            })
            .chain(
                patch
                    .add_web_origins
                    .into_iter()
                    .map(|o| WorkResource::WebOrigin { origin: o }),
            )
        {
            if !spec.mandate.resources.contains(&resource) {
                spec.mandate.resources.push(resource);
            }
        }
        if !spec.mandate.resources.iter().any(|r| {
            matches!(
                r,
                WorkResource::Directory { .. }
                    | WorkResource::WebOrigin { .. }
                    | WorkResource::CodingProject(_)
            )
        }) {
            return Err(WorkError::Invalid("bounded research sources must remain"));
        }
        if let Some(shell) = patch.shell {
            let project = spec
                .mandate
                .resources
                .iter_mut()
                .find_map(|r| match r {
                    WorkResource::CodingProject(p) => Some(p),
                    _ => None,
                })
                .ok_or(WorkError::Invalid("no coding environment"))?;
            if shell
                && (!features.contains_feature_id(crate::features::PROCESS_SHELL)
                    || !spec
                        .mandate
                        .features
                        .contains_feature_id(crate::features::PROCESS_SHELL))
            {
                return Err(WorkError::Unauthorized);
            }
            project.shell = shell;
            if shell {
                spec.mandate.actions.insert(WorkAction::ExecuteShell);
            } else {
                spec.mandate.actions.remove(&WorkAction::ExecuteShell);
            }
        }
        if let Some(policy) = patch.completion {
            spec.completion = policy;
        }
        patch
            .max_model_calls
            .apply(&mut spec.mandate.budget.max_model_calls);
        patch.max_tokens.apply(&mut spec.mandate.budget.max_tokens);
        patch
            .max_active_ms
            .apply(&mut spec.mandate.budget.max_active_ms);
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
                            && orchestration_compiled(*way)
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

    pub(super) fn create_work_with_digest(
        &self,
        user: &UserAuthority,
        operation_id: OperationId,
        mut spec: SpecDraft,
        related_work: Option<WorkId>,
        digest: &str,
    ) -> WorkResult<WorkReceipt> {
        if let Some(receipt) = self.store.replay(operation_id, digest)? {
            return Ok(receipt);
        }
        self.verify_user(user)?;
        if let Some(related) = related_work {
            self.store.work(related)?;
        }
        spec.mandate.budget.inherit(&self.defaults);
        let change = transition::create(&spec, related_work, user, now_ms())?;
        self.commit(None, &change, operation_id, digest)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn command_work_locked(
        &self,
        user: &UserAuthority,
        work_id: WorkId,
        expected_revision: u64,
        operation_id: OperationId,
        action: &WorkUserAction,
        spec: Option<&SpecDraft>,
        digest: &str,
    ) -> WorkResult<WorkReceipt> {
        if let Some(receipt) = self.store.replay(operation_id, digest)? {
            return Ok(receipt);
        }
        self.verify_user(user)?;
        let snapshot = self.snapshot(work_id, expected_revision)?;
        let mut change = transition::user(&snapshot, action, spec, user, now_ms())?;
        let mut reconciliation = None;
        for record in &mut change.records {
            if let RecordChange::Attention(attention) = record {
                if let (Some(child), AttentionStatus::Answered { source, .. }) =
                    (&attention.child, &attention.status)
                {
                    let answer = super::graphs::read_decision(self, source, child)?;
                    attention.child_answer = Some(answer);
                    if child.reason
                        == crate::runtime::graph::model::GraphSuspensionReason::EffectUnknown
                    {
                        reconciliation = Some((
                            child.clone(),
                            if answer {
                                ChildEffectObservation::Occurred
                            } else {
                                ChildEffectObservation::Absent
                            },
                        ));
                    }
                }
            }
        }
        if change.state.spec_revision != snapshot.state.spec_revision
            || matches!(action, WorkUserAction::Cancel)
        {
            self.retire_withdrawn_children(&mut change)?;
        }
        if let Some((child, observation)) = reconciliation {
            change.child_checkpoint = crate::runtime::graph::engine::reconcile_work_child(
                &crate::runtime::graph::GraphStore::new(self.runtime.clone()),
                snapshot.state.work_id,
                snapshot.state.cycle_no,
                &child,
                &observation,
                &user.source,
            )
            .map_err(|_| {
                WorkError::Invalid("child no longer matches the unresolved work attempt")
            })?;
            if change
                .state
                .recovery
                .contains(&RecoveryReason::UnknownEffects)
                && self.child_explains_unknown(&snapshot.state, &child)?
            {
                change
                    .state
                    .recovery
                    .remove(&RecoveryReason::UnknownEffects);
            }
        }
        if matches!(action, WorkUserAction::Accept { .. })
            && super::CodingProject::from_resources(&snapshot.spec.definition.mandate.resources)
                .is_some()
        {
            let delivery = snapshot.delivery.as_ref().ok_or(WorkError::NotFound)?;
            super::coding_tools::check_delivery(&self.store, &self.sandbox, work_id, &delivery.artifacts)?;
        }
        if matches!(action, WorkUserAction::Resume) {
            // Resuming accepts the worst case for model calls whose usage stayed unknown
            // after their round ended (a crash or a stop mid-response), which is the only
            // way such a Work can leave UsageUncertain. Charging the upper bound never
            // under-counts the budget; a retry after a failed commit finds nothing left.
            self.store.bound_uncertain_calls(work_id, snapshot.state.active_run.as_deref())?;
        }
        self.commit(Some(&snapshot.state), &change, operation_id, digest)
    }

    pub(crate) fn internal(
        &self,
        work_id: WorkId,
        expected_revision: u64,
        operation_id: OperationId,
        action: InternalAction,
    ) -> WorkResult<WorkReceipt> {
        let gate = self.gate(work_id);
        let mut control = gate.lock().unwrap_or_else(|e| e.into_inner());
        let result = self.internal_locked(work_id, expected_revision, operation_id, action);
        self.refresh_control(&mut control, operation_id, &result);
        result
    }

    pub(super) fn internal_locked(
        &self,
        work_id: WorkId,
        expected_revision: u64,
        operation_id: OperationId,
        action: InternalAction,
    ) -> WorkResult<WorkReceipt> {
        let digest = if matches!(action, InternalAction::Report { .. }) {
            digest(&("runtime_report", operation_id, work_id, &action))?
        } else {
            digest(&(
                "runtime_fact",
                work_id,
                expected_revision,
                operation_id,
                &action,
            ))?
        };
        if let Some(receipt) = self.store.replay(operation_id, &digest)? {
            return Ok(receipt);
        }
        let mut snapshot = self.snapshot(work_id, expected_revision)?;
        self.load_execution(&mut snapshot, &action)?;
        self.verify_execution_sources(&snapshot, &action)?;
        if matches!(&action, InternalAction::Report { proposal, .. } if !matches!(proposal.next, ReportNext::NeedDecision { child: Some(_), .. }))
        {
            self.check_child_settlement(&snapshot.state)?;
        }
        let mut current = true;
        if super::CodingProject::from_resources(&snapshot.spec.definition.mandate.resources)
            .is_some()
        {
            if let InternalAction::Report { proposal, .. } = &action {
                if matches!(proposal.next, ReportNext::Deliver) {
                    super::coding_tools::check_delivery(
                        &self.store,
                        &self.sandbox,
                        work_id,
                        &proposal.artifacts,
                    )?;
                }
            }
            if matches!(&action, InternalAction::FinishRound { .. }) {
                if let Some(report) = &snapshot.report {
                    if matches!(report.draft.next, ReportNext::Deliver) {
                        current = super::coding_tools::check_delivery(
                            &self.store,
                            &self.sandbox,
                            work_id,
                            &report.draft.artifacts,
                        )
                        .is_ok();
                    }
                }
            }
        }
        let mut change = transition::internal(&snapshot, &action, now_ms(), current)?;
        if matches!(action, InternalAction::FinishRound { .. }) {
            self.retire_withdrawn_children(&mut change)?;
        }
        if !current
            && change
                .state
                .recovery
                .remove(&RecoveryReason::SourceUnavailable)
        {
            change
                .state
                .recovery
                .insert(RecoveryReason::EnvironmentChanged);
        }
        let result = self.commit(Some(&snapshot.state), &change, operation_id, &digest);
        if matches!(action, InternalAction::FinishRound { .. })
            && matches!(
                result,
                Err(WorkError::SourceUnavailable(_) | WorkError::LimitExceeded)
            )
        {
            let change = transition::internal(&snapshot, &action, now_ms(), false)?;
            return self.commit(Some(&snapshot.state), &change, operation_id, &digest);
        }
        result
    }

    /// Unfinished Works a chat session authorized: the original that created
    /// one, or its current spec's authorization, is a record in that session.
    /// Purging the session waits until they end.
    pub fn unfinished_authorized_by(&self, session: &str) -> WorkResult<Vec<WorkId>> {
        let store = self.database.context(self.access.clone()).map_err(WorkError::SourceUnavailable)?;
        let in_session = |pin: &RecordPin| -> WorkResult<bool> {
            let header = store.inspect_header(pin).map_err(WorkError::SourceUnavailable)?;
            Ok(header.history.is_some_and(|history| history.session == session))
        };
        let mut works = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let page = self.store.list(after.as_deref(), 100)?;
            for state in page.items.into_iter().filter(|state| state.outcome.is_none()) {
                let spec = self.store.spec(state.work_id, state.spec_revision)?;
                if in_session(&state.origin)? || in_session(&spec.authorization_source)? {
                    works.push(state.work_id);
                }
            }
            match page.next {
                Some(next) => after = Some(next),
                None => return Ok(works),
            }
        }
    }

    pub fn query(&self, query: WorkQuery) -> WorkResult<WorkQueryResult> {
        match query {
            WorkQuery::PendingAttention { after, limit } => {
                let page = self.store.list(after.as_deref(), limit)?;
                let items = page
                    .items
                    .into_iter()
                    .filter(|s| s.attention.is_some() && s.outcome.is_none())
                    .map(|s| self.view(s))
                    .collect::<WorkResult<Vec<_>>>()?;
                Ok(WorkQueryResult::List(Page {
                    items,
                    next: page.next,
                }))
            }
            WorkQuery::Get(id) => Ok(WorkQueryResult::Work(self.view(self.store.work(id)?)?)),
            WorkQuery::List {
                phase,
                after,
                limit,
            } => {
                let tag = phase_tag(phase);
                let after = after
                    .map(|token| {
                        if token.len() > 1024 {
                            return Err(WorkError::LimitExceeded);
                        }
                        token
                            .strip_prefix(&tag)
                            .map(str::to_owned)
                            .ok_or(WorkError::Invalid("cursor belongs to another query"))
                    })
                    .transpose()?;
                let page = self.store.list(after.as_deref(), limit)?;
                let mut items = Vec::new();
                for state in page.items {
                    let view = self.view(state)?;
                    if phase.is_none_or(|p| p == view.phase) {
                        items.push(view);
                    }
                }
                let next = page.next.map(|key| format!("{tag}{key}"));
                Ok(WorkQueryResult::List(Page { items, next }))
            }
            WorkQuery::Changes { after, limit } => Ok(WorkQueryResult::Events(sequence_page(
                self.store
                    .page("change/", Some(&format!("change/{after:020}")), limit)?,
            )?)),
            WorkQuery::Events {
                work_id,
                after,
                limit,
            } => Ok(WorkQueryResult::Events(
                self.numbered_page(work_id, "event", after, limit)?,
            )),
            WorkQuery::Inputs {
                work_id,
                after,
                limit,
            } => Ok(WorkQueryResult::Inputs(
                self.numbered_page(work_id, "input", after, limit)?,
            )),
            WorkQuery::Deliveries {
                work_id,
                after,
                limit,
            } => Ok(WorkQueryResult::Deliveries(
                self.numbered_page(work_id, "delivery", after, limit)?,
            )),
            WorkQuery::Cycles {
                work_id,
                after,
                limit,
            } => Ok(WorkQueryResult::Cycles(
                self.numbered_page(work_id, "cycle", after, limit)?,
            )),
            WorkQuery::Attention {
                work_id,
                after,
                limit,
            } => Ok(WorkQueryResult::Attention(
                self.numbered_page(work_id, "attention", after, limit)?,
            )),
        }
    }

    fn numbered_page<T: serde::de::DeserializeOwned>(
        &self,
        id: WorkId,
        kind: &str,
        after: u64,
        limit: usize,
    ) -> WorkResult<Page<T, u64>> {
        self.store.work(id)?;
        let prefix = format!("work/{id}/{kind}/");
        sequence_page(
            self.store
                .page(&prefix, Some(&numbered(id, kind, after)), limit)?,
        )
    }

    pub(super) fn snapshot(&self, id: WorkId, expected_revision: u64) -> WorkResult<Snapshot> {
        let state = self.store.work(id)?;
        if state.revision != expected_revision {
            return Err(WorkError::RevisionConflict {
                expected: expected_revision,
                actual: state.revision,
            });
        }
        let spec = self.store.spec(id, state.spec_revision)?;
        let cycle: WorkCycle = self.store.require(&numbered(id, "cycle", state.cycle_no))?;
        let attention = state
            .attention
            .map(|number| self.store.require(&numbered(id, "attention", number)))
            .transpose()?;
        let delivery = state
            .current_delivery
            .map(|number| self.store.require(&numbered(id, "delivery", number)))
            .transpose()?;
        Ok(Snapshot {
            state,
            spec,
            cycle,
            attention,
            delivery,
            round: None,
            report: None,
            inputs: Vec::new(),
            seen_evidence: BTreeSet::new(),
        })
    }

    pub(super) fn load_execution(
        &self,
        snapshot: &mut Snapshot,
        action: &InternalAction,
    ) -> WorkResult<()> {
        let id = snapshot.state.work_id;
        let (run, requested_inputs) = match action {
            InternalAction::ReserveRound { run_id, inputs, .. } => (run_id, Some(inputs)),
            InternalAction::DeliverInputs { run_id, .. }
            | InternalAction::Report { run_id, .. }
            | InternalAction::FinishRound { run_id, .. } => (run_id, None),
            _ => return Ok(()),
        };
        transition::valid_identity(run)?;
        snapshot.round = self.store.get(&round_key(id, run))?;
        snapshot.report = self.store.get(&report_key(id, run))?;
        let inputs = requested_inputs.or_else(|| snapshot.round.as_ref().map(|r| &r.inputs));
        if let Some(inputs) = inputs {
            transition::bounded_unique(inputs, MAX_ROUND_INPUTS)?;
            snapshot.inputs = inputs
                .iter()
                .map(|n| self.store.require(&numbered(id, "input", *n)))
                .collect::<WorkResult<_>>()?;
        }
        if let (Some(round), Some(report)) = (&snapshot.round, &snapshot.report) {
            if round.binding != report.binding
                || round.spec_revision != report.spec_revision
                || round.run_id != report.run_id
            {
                return Err(WorkError::Corrupt(
                    "report does not belong to its round".into(),
                ));
            }
            let mut candidates = report
                .draft
                .new_sources
                .iter()
                .cloned()
                .collect::<BTreeSet<_>>();
            candidates.extend(report.draft.artifacts.iter().map(|a| a.artifact.clone()));
            if candidates.len() > MAX_CONTEXT_SOURCES {
                return Err(WorkError::LimitExceeded);
            }
            for pin in candidates {
                if self
                    .store
                    .get::<ProgressEvidence>(&evidence_key(id, round.binding.cycle_no, &pin)?)?
                    .is_some()
                {
                    snapshot.seen_evidence.insert(pin);
                }
            }
        }
        Ok(())
    }

    pub(super) fn verify_user(&self, user: &UserAuthority) -> WorkResult<()> {
        let context = self
            .database
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        let header = context
            .inspect_header(&user.source)
            .map_err(WorkError::SourceUnavailable)?;
        let is_user_message = header
            .history
            .as_ref()
            .is_some_and(|h| h.kind == HistoryKind::UserMessage)
            && matches!(
                header.provenance.actor,
                Actor::System | Actor::User | Actor::Operator
            );
        let is_user_instruction = header.information == InformationKind::Instruction
            && matches!(header.provenance.actor, Actor::User | Actor::Operator);
        if !is_user_message && !is_user_instruction {
            return Err(WorkError::Unauthorized);
        }
        Ok(())
    }

    /// The tool calls a round's run made, from its turn in the session the round
    /// was assigned to, each with its outcome once it has one.
    pub(super) fn round_receipts(
        &self,
        round: &ExecutionRound,
    ) -> WorkResult<Vec<crate::runtime::context::CallReceipt>> {
        self.read_round_turn(round, |context, session| {
            crate::runtime::context::turn_receipts(context, session, &round.run_id)
        })
    }

    /// The arguments a round's run made its tool call `call_id` with, from
    /// its turn; none when the turn records no such call or cannot give
    /// them whole.
    pub(super) fn round_call_arguments(
        &self,
        round: &ExecutionRound,
        call_id: &str,
    ) -> WorkResult<Option<serde_json::Value>> {
        self.read_round_turn(round, |context, session| {
            crate::runtime::context::turn_call_arguments(context, session, &round.run_id, call_id)
        })
    }

    /// Reads with `read` the turn of a round's run, in the session the
    /// round was assigned to.
    fn read_round_turn<T>(
        &self,
        round: &ExecutionRound,
        read: impl FnOnce(&mmdb::context::ContextStore<'_>, &str) -> anyhow::Result<T>,
    ) -> WorkResult<T> {
        let binding = round.binding;
        let assignment: Assignment = self.store.require(&format!(
            "work/{}/assignment/{}",
            binding.work_id, binding.assignment_id
        ))?;
        let context = self
            .database
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        read(&context, &assignment.session_id).map_err(|e| WorkError::Corrupt(e.to_string()))
    }

    pub(super) fn verify_execution_sources(
        &self,
        snapshot: &Snapshot,
        action: &InternalAction,
    ) -> WorkResult<()> {
        let context = self
            .database
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        match action {
            InternalAction::ReserveRound { binding, .. } => {
                let assignment: Assignment = self.store.require(&format!(
                    "work/{}/assignment/{}",
                    binding.work_id, binding.assignment_id
                ))?;
                if assignment.binding != *binding
                    || assignment.feature_digest != snapshot.spec.definition.mandate.features.digest
                {
                    return Err(WorkError::StaleExecution);
                }
            }
            InternalAction::DeliverInputs {
                binding,
                run_id,
                history,
            } => {
                let header = context
                    .inspect_header(history)
                    .map_err(WorkError::SourceUnavailable)?;
                let assignment: Assignment = self.store.require(&format!(
                    "work/{}/assignment/{}",
                    binding.work_id, binding.assignment_id
                ))?;
                if assignment.binding != *binding
                    || header.provenance.run.as_deref() != Some(run_id)
                    || !header.history.as_ref().is_some_and(|h| {
                        h.kind == HistoryKind::Notice && h.session == assignment.session_id
                    })
                    || snapshot
                        .inputs
                        .iter()
                        .any(|input| !header.sources.contains(&input.source))
                {
                    return Err(WorkError::Invalid(
                        "input history does not match this execution manifest",
                    ));
                }
            }
            InternalAction::Report {
                run_id, proposal, ..
            } => {
                let header = context
                    .inspect_header(&proposal.report)
                    .map_err(WorkError::SourceUnavailable)?;
                if header.provenance.run.as_deref() != Some(run_id) {
                    return Err(WorkError::Invalid("report was not saved by this execution"));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn commit(
        &self,
        previous: Option<&WorkState>,
        change: &Change,
        operation: OperationId,
        digest: &str,
    ) -> WorkResult<WorkReceipt> {
        self.commit_reserved(previous, change, operation, digest, None)
    }

    pub(super) fn commit_reserved(
        &self,
        previous: Option<&WorkState>,
        change: &Change,
        operation: OperationId,
        digest: &str,
        reservation: Option<&crate::runtime::run::ReservedRunCommit>,
    ) -> WorkResult<WorkReceipt> {
        if change.required_sources.len() > MAX_CONTEXT_SOURCES {
            return Err(WorkError::LimitExceeded);
        }
        let sources = change.required_sources.iter().cloned().collect::<Vec<_>>();
        for _ in 0..8 {
            let context = self
                .database
                .context(self.access.clone())
                .map_err(WorkError::SourceUnavailable)?;
            let guard = context
                .validate_current_guard(&sources, None, None)
                .map_err(WorkError::SourceUnavailable)?;
            let result = self
                .store
                .commit(previous, change, operation, digest, reservation)?;
            drop(guard);
            match result {
                CommitResult::Committed(receipt) => return Ok(receipt),
                CommitResult::CursorConflict => continue,
                CommitResult::OperationConflict => {
                    return self.store.replay(operation, digest)?.ok_or_else(|| {
                        WorkError::Corrupt("committed operation receipt disappeared".into())
                    });
                }
            }
        }
        Err(WorkError::Busy)
    }

    pub(super) fn view(&self, state: WorkState) -> WorkResult<WorkView> {
        let spec = self.store.spec(state.work_id, state.spec_revision)?;
        let mut sources: BTreeSet<RecordPin> = spec.sources();
        sources.extend(
            state
                .personal_goal
                .iter()
                .filter_map(|g| g.review_source.clone()),
        );
        if let Some(version) = state.current_delivery {
            let delivery: Delivery = self
                .store
                .require(&numbered(state.work_id, "delivery", version))?;
            sources.extend(delivery.sources());
        }
        let mut view = state.view(spec);
        view.usage = self.store.usage(state.work_id)?;
        let mut usage = view.usage.clone();
        if state.active_run.is_some() {
            usage.open_segments = 0;
        }
        if state.outcome.is_none()
            && state.active_run.is_none()
            && state.current_delivery.is_none()
            && state.attention.is_none()
        {
            if let Some(reason) = usage.blocked(&view.spec.definition.mandate.budget) {
                view.recovery.insert(reason);
                if view.pause.is_none() {
                    view.phase = WorkPhase::NeedsRecovery;
                }
            }
        }
        let context = self
            .database
            .context(self.access.clone())
            .map_err(WorkError::SourceUnavailable)?;
        match context.validate_current(&sources.into_iter().collect::<Vec<_>>(), None) {
            Ok(()) => {}
            Err(
                mmdb::context::ContextError::Unavailable(_)
                | mmdb::context::ContextError::NotFound(_)
                | mmdb::context::ContextError::AccessDenied,
            ) => {
                view.sources_available = false;
                if view.outcome.is_none() {
                    view.recovery.insert(RecoveryReason::SourceUnavailable);
                    if view.pause.is_none() {
                        view.phase = WorkPhase::NeedsRecovery;
                    }
                }
            }
            Err(error) => return Err(WorkError::SourceUnavailable(error)),
        }
        Ok(view)
    }
}

fn apply_text_amendments<T>(
    changes: Vec<TextAmendment>,
    items: &mut Vec<T>,
    matches: impl Fn(&T, &str) -> bool,
    mut make_added: impl FnMut(&Vec<T>, String) -> T,
    set_text: impl Fn(&mut T, String),
) -> WorkResult<()> {
    enum Step {
        Add(String),
        Replace(usize, String),
        Remove(usize),
    }
    let mut edited = BTreeSet::new();
    let mut steps = Vec::with_capacity(changes.len());
    for change in changes {
        let (target, text) = match &change {
            TextAmendment::Add { text } => (None, Some(text)),
            TextAmendment::Replace { target, text } => (Some(target.as_str()), Some(text)),
            TextAmendment::Remove { target } => (Some(target.as_str()), None),
        };
        if text.is_some_and(|s| s.trim().is_empty() || s.len() > 32 * 1024) {
            return Err(WorkError::Invalid("invalid amendment text"));
        }
        let idx = target
            .map(|t| {
                let idx = items
                    .iter()
                    .position(|item| matches(item, t))
                    .ok_or(WorkError::Invalid(
                        "amendment needs a unique exact prior reference",
                    ))?;
                if !edited.insert(idx) {
                    return Err(WorkError::Invalid(
                        "amendment needs a unique exact prior reference",
                    ));
                }
                Ok(idx)
            })
            .transpose()?;
        steps.push(match change {
            TextAmendment::Add { text } => Step::Add(text),
            TextAmendment::Replace { text, .. } => Step::Replace(idx.unwrap(), text),
            TextAmendment::Remove { .. } => Step::Remove(idx.unwrap()),
        });
    }
    let mut removed = Vec::new();
    for step in steps {
        match step {
            Step::Add(text) => items.push(make_added(items, text)),
            Step::Replace(idx, text) => set_text(&mut items[idx], text),
            Step::Remove(idx) => removed.push(idx),
        }
    }
    let mut idx = 0usize;
    items.retain(|_| {
        let keep = !removed.contains(&idx);
        idx += 1;
        keep
    });
    Ok(())
}

fn phase_tag(phase: Option<WorkPhase>) -> String {
    match phase {
        Some(p) => format!("{p:?}|"),
        None => "*|".into(),
    }
}

pub(super) fn digest<T: Serialize>(value: &T) -> WorkResult<String> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > MAX_COMMAND_BYTES {
        return Err(WorkError::LimitExceeded);
    }
    let mut hash = blake3::Hasher::new();
    hash.update(b"miumiu.work.command.v1\0");
    hash.update(&bytes);
    Ok(hash.finalize().to_hex().to_string())
}

pub(super) fn now_ms() -> u64 {
    mmdb::now_ms().max(0) as u64
}

fn sequence_page<T>(page: Page<T>) -> WorkResult<Page<T, u64>> {
    let next = page
        .next
        .map(|key| {
            key.rsplit('/')
                .next()
                .unwrap_or("")
                .parse::<u64>()
                .map_err(|_| WorkError::Corrupt("invalid sequence cursor".into()))
        })
        .transpose()?;
    Ok(Page {
        items: page.items,
        next,
    })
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
