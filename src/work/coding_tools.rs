//! The code worker receives tools backed by this work's actual checkout.
//! Each effect has a durable dispatch intent before crossing into the host.
use super::{
    context::{put, SaveContent},
    environment::{git, EnvironmentRecord},
    environment_files,
    store::NAMESPACE,
    *,
};
use crate::{
    features::*,
    runtime::execution::{ExecutionInput, ExecutionOperation, ExecutionTool},
    tools::types::*,
};
use miumiu_core::WorkId;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};

#[derive(Clone, Copy)]
enum Kind {
    List,
    Read,
    Write,
    Edit,
    Shell,
    Evidence,
}
impl Kind {
    fn spec(
        self,
    ) -> (
        &'static str,
        &'static str,
        &'static str,
        ExecutionOperation,
        Value,
        ToolEffectContract,
    ) {
        use ExecutionOperation as O;
        let path = json!({"type":"string"});
        let ro = ToolEffectContract::read_only().with_concurrent_reads();
        let wr = ToolEffectContract::idempotent_write();
        match self {
            Self::List=>("project_list","List checkout paths matching an optional Git path pattern.",WORKSPACE_READ,O::ProjectRead,json!({"type":"object","properties":{"pattern":path}}),ro),
            Self::Read=>("project_read","Read one relative text file in this checkout.",WORKSPACE_READ,O::ProjectRead,json!({"type":"object","properties":{"path":path},"required":["path"]}),ro),
            Self::Write=>("project_write","Atomically write a file in an existing directory of this checkout.",WORKSPACE_WRITE,O::ProjectWrite,json!({"type":"object","properties":{"path":path,"content":path},"required":["path","content"]}),wr),
            Self::Edit=>("project_edit","Replace a unique literal occurrence in a checkout file.",WORKSPACE_WRITE,O::ProjectWrite,json!({"type":"object","properties":{"path":path,"old_text":path,"new_text":path},"required":["path","old_text","new_text"]}),wr),
            Self::Shell=>("shell","Run an authorized host shell command in this worktree. Use verify=true for validation against an exact tree version.",PROCESS_SHELL,O::ProjectShell,json!({"type":"object","properties":{"command":path,"verify":{"type":"boolean"},"validationInputs":{"type":"array","maxItems":128,"items":{"type":"string"},"description":"Additional relative input files, including Git-ignored inputs; only fingerprints are saved."},"timeoutSecs":{"type":"integer","minimum":1,"maximum":120}},"required":["command"]}),ToolEffectContract::non_idempotent_write().with_cooperative_timeout(120_000)),
            Self::Evidence=>("code_evidence","Freeze the current change and verification receipt as an artifact. Use its pin in work_report artifacts.",ORCHESTRATION_WORK,O::CodeEvidence,json!({"type":"object","properties":{}}),wr)
        }
    }
}
#[derive(Clone)]
struct Bound {
    approved_file: Option<Arc<crate::rooted_file::PinnedTarget>>,
    runtime: Arc<WorkRuntime>,
    input: ExecutionInput,
    env: EnvironmentRecord,
    kind: Kind,
}
pub(super) fn assemble(
    runtime: &Arc<WorkRuntime>,
    input: &ExecutionInput,
    project: &CodingProject,
) -> anyhow::Result<Vec<ExecutionTool>> {
    let id = input
        .run
        .work
        .ok_or_else(|| anyhow::anyhow!("work binding required"))?
        .work_id;
    let env = runtime
        .environment(id)?
        .ok_or_else(|| anyhow::anyhow!("environment missing"))?;
    anyhow::ensure!(
        input.environment_id.as_deref() == Some(&env.id),
        "assignment bound to a different environment"
    );
    env.ensure_ready()?;
    let mut kinds = vec![
        Kind::List,
        Kind::Read,
        Kind::Write,
        Kind::Edit,
        Kind::Evidence,
    ];
    if project.shell {
        kinds.push(Kind::Shell);
    }
    Ok(kinds
        .into_iter()
        .map(|kind| {
            let (name, description, feature, op, input_schema, effect) = kind.spec();
            ExecutionTool::work(
                Tool {
                    name: name.into(),
                    description: description.into(),
                    input_schema,
                    output_schema: json!({}),
                    feature: FeatureId::new(feature).unwrap(),
                    effect,
                    memory_exposure: MemoryExposureContract::none(),
                    handler: Arc::new(Bound {
                        approved_file: None,
                        runtime: runtime.clone(),
                        input: input.clone(),
                        env: env.clone(),
                        kind,
                    }),
                },
                op,
            )
        })
        .collect())
}

#[derive(Serialize, Deserialize)]
struct Call {
    digest: String,
    environment: String,
    run: String,
    invocation: String,
    tool: String,
    input: Value,
    output: Option<Value>,
    #[serde(default)]
    error: Option<String>,
}
impl Bound {
    fn apply(&self, writes: Vec<mmdb::StateMutation>) -> anyhow::Result<()> {
        self.runtime.engine.store.state.apply(NAMESPACE, writes)?;
        Ok(())
    }
    fn save_validation(&self, result: &Value) -> anyhow::Result<()> {
        let key = format!("validation/{}", self.env.work);
        let rev = self
            .runtime
            .engine
            .store
            .get::<Value>(&key)?
            .map_or(0, |s| s.revision);
        self.apply(vec![put(key, result, rev)?])
    }
}
#[async_trait::async_trait]
impl ToolHandler for Bound {
    fn prepare_approval(
        &self,
        input: &Value,
    ) -> anyhow::Result<Option<miumiu_contracts::tool::PreparedEffect<Arc<dyn ToolHandler>>>> {
        if !matches!(self.kind, Kind::Write | Kind::Edit) {
            return Ok(None);
        }
        let path = Path::new(field(input, "path")?);
        environment_files::validate(path)?;
        let target = crate::rooted_file::PinnedTarget::capture(&self.env.root_handle()?, path)?;
        let (args, description) = if matches!(self.kind, Kind::Write) {
            let content = field(input, "content")?;
            anyhow::ensure!(
                content.len() <= environment_files::FILE_LIMIT,
                "write exceeds limit"
            );
            (
                json!({"content":content}),
                format!(
                    "Write {} ({} → {} bytes)",
                    path.display(),
                    target.prior_bytes().unwrap_or(0),
                    content.len()
                ),
            )
        } else {
            let old = field(input, "old_text")?;
            let new = field(input, "new_text")?;
            anyhow::ensure!(
                !old.is_empty() && target.prior_bytes().is_some(),
                "invalid edit target"
            );
            (
                json!({"old_text":old,"new_text":new}),
                format!(
                    "Edit {}: replace one {}-byte match with {} bytes",
                    path.display(),
                    old.len(),
                    new.len()
                ),
            )
        };
        let effective_input = json!({"environment":self.env.id,"path":target.path(),"target":target.witness(),"args":args});
        let mut bound = self.clone();
        bound.approved_file = Some(Arc::new(target));
        Ok(Some(miumiu_contracts::tool::PreparedEffect {
            effective_input,
            description,
            handler: Arc::new(bound),
        }))
    }
    fn effect_input(&self, input: &Value) -> anyhow::Result<Value> {
        Ok(json!({"environment":self.env.id,"input":input}))
    }
    async fn execute(&self, input: &Value, ctx: &ToolInvocationContext) -> anyhow::Result<Value> {
        let handle = ctx
            .execution
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing work authority"))?
            .clone();
        handle.validate_root(&self.input.run)?;
        let invocation = ctx
            .invocation_id
            .clone()
            .ok_or_else(|| anyhow::anyhow!("missing invocation"))?;
        let cancel = tokio_util::sync::CancellationToken::new();
        let _stop_on_drop = cancel.clone().drop_guard();
        let owner = self.clone();
        let abort = ctx.attempt_abort.clone();
        let input = input.clone();
        let executor = tokio::runtime::Handle::current();
        // The tracked job outlives a cancelled model future, until process
        // reaping and durable effect settlement have both completed.
        self.runtime
            .blocking(move || {
                owner.dispatch(input, invocation, &executor, || {
                    handle.stopped().is_some()
                        || cancel.is_cancelled()
                        || abort
                            .as_ref()
                            .is_some_and(|v| v.load(std::sync::atomic::Ordering::SeqCst))
                })
            })
            .await
    }
}
fn field<'a>(input: &'a Value, key: &str) -> anyhow::Result<&'a str> {
    input[key]
        .as_str()
        .ok_or_else(|| NoToolEffect::new(anyhow::anyhow!("missing {key}")).into())
}
impl Bound {
    fn dispatch(
        &self,
        input: Value,
        invocation: String,
        executor: &tokio::runtime::Handle,
        stopped: impl Fn() -> bool,
    ) -> anyhow::Result<Value> {
        let root = self.env.root_handle().map_err(NoToolEffect::new)?;
        let name = self.kind.spec().0;
        if matches!(self.kind, Kind::List) {
            let pattern = input["pattern"].as_str().unwrap_or(".");
            let bytes = git(
                &self.env.directory,
                &[
                    "ls-files",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "-z",
                    "--",
                    pattern,
                ],
            )?;
            let names = std::str::from_utf8(&bytes)?
                .split_terminator('\0')
                .take(1001)
                .collect::<Vec<_>>();
            return Ok(
                json!({"paths":names.iter().take(1000).collect::<Vec<_>>(),"truncated":names.len()>1000}),
            );
        }
        if matches!(self.kind, Kind::Read) {
            return Ok(
                json!({"text":String::from_utf8(environment_files::read(&root,Path::new(field(&input,"path")?))?)?}),
            );
        }
        let op = super::context::operation(&format!("{}:{invocation}", self.input.run.run_id));
        let key = format!("environment-call/{}/{op}", self.env.work);
        let digest = super::engine::digest(&(name, &self.env.id, &input))?;
        if let Some(old) = self.runtime.engine.store.get::<Call>(&key)? {
            anyhow::ensure!(
                old.value.digest == digest,
                "invocation reused with different inputs"
            );
            if let Some(error) = old.value.error {
                return Err(anyhow::anyhow!(error));
            }
            return old
                .value
                .output
                .ok_or_else(|| anyhow::anyhow!("prior dispatch result unknown; inspect effects"));
        }
        let mut call = Call {
            digest,
            environment: self.env.id.clone(),
            run: self.input.run.run_id.clone(),
            invocation,
            tool: name.into(),
            input,
            output: None,
            error: None,
        };
        let env_key = format!("environment/{}", self.env.work);
        let mut stored = self
            .runtime
            .engine
            .store
            .require::<EnvironmentRecord>(&env_key)?;
        stored.value.check_confirmed().map_err(NoToolEffect::new)?;
        let mut declare = |path: &str| -> anyhow::Result<()> {
            environment_files::validate(Path::new(path))?;
            anyhow::ensure!(
                path.len() <= 4096 && !path.contains(char::is_control),
                "invalid validation input"
            );
            stored.value.validation_inputs.insert(path.to_owned());
            anyhow::ensure!(
                stored.value.validation_inputs.len() <= 8192,
                "too many validation inputs"
            );
            Ok(())
        };
        if matches!(self.kind, Kind::Write | Kind::Edit) {
            declare(field(&call.input, "path")?).map_err(NoToolEffect::new)?;
        }
        if matches!(self.kind, Kind::Shell) && !call.input["validationInputs"].is_null() {
            let paths = call.input["validationInputs"].as_array().ok_or_else(|| {
                NoToolEffect::new(anyhow::anyhow!("expected validationInputs array"))
            })?;
            anyhow::ensure!(
                call.input["verify"] == true && paths.len() <= 128,
                "validationInputs requires verify=true and at most 128 paths"
            );
            for path in paths {
                declare(
                    path.as_str()
                        .ok_or_else(|| NoToolEffect::new(anyhow::anyhow!("expected input path")))?,
                )
                .map_err(NoToolEffect::new)?;
            }
        }
        self.apply(vec![put(key.clone(), &call, 0)?])?;
        let result = (|| -> anyhow::Result<Value> {
            if stopped() {
                return Err(NoToolEffect::new(anyhow::anyhow!(
                    "work stopped before physical dispatch"
                ))
                .into());
            }
            let args = &call.input;
            match self.kind {
                Kind::Edit | Kind::Write => {
                    let path = Path::new(field(args, "path")?);
                    let content = if matches!(self.kind, Kind::Edit) {
                        let bytes = match &self.approved_file {
                            Some(target) => {
                                target.open_regular().and_then(environment_files::read_file)
                            }
                            None => environment_files::read(&root, path),
                        }
                        .map_err(NoToolEffect::new)?;
                        let text = String::from_utf8(bytes).map_err(NoToolEffect::new)?;
                        let old = field(args, "old_text")?;
                        if old.is_empty() || text.matches(old).count() != 1 {
                            return Err(NoToolEffect::new(anyhow::anyhow!(
                                "old text must match exactly once"
                            ))
                            .into());
                        }
                        text.replacen(old, field(args, "new_text")?, 1)
                    } else {
                        field(args, "content")?.to_owned()
                    };
                    if let Some(target) = &self.approved_file {
                        anyhow::ensure!(
                            content.len() <= environment_files::FILE_LIMIT,
                            "write exceeds limit"
                        );
                        target.replace(content.as_bytes())?;
                    } else {
                        environment_files::write(&root, path, content.as_bytes())?;
                    }
                    Ok(
                        json!({"environment":self.env.id,"path":path,"blake3":blake3::hash(content.as_bytes()).to_hex().to_string()}),
                    )
                }
                Kind::Shell => self.shell(&stored.value, &key, args, executor, stopped),
                Kind::Evidence => self.freeze(&stored.value, &key),
                _ => unreachable!("reads have no effect intent"),
            }
        })();
        match &result {
            Ok(value) => call.output = Some(value.clone()),
            Err(error) => call.error = Some(error.to_string()),
        }
        let mut writes = vec![put(key, &call, 1)?];
        if result.is_ok() && matches!(self.kind, Kind::Write | Kind::Edit | Kind::Shell) {
            stored.value.confirm_effect()?;
            writes.push(put(env_key, &stored.value, stored.revision)?);
        }
        self.apply(writes)?;
        result
    }
    fn shell(
        &self,
        env: &EnvironmentRecord,
        key: &str,
        args: &Value,
        executor: &tokio::runtime::Handle,
        stopped: impl Fn() -> bool,
    ) -> anyhow::Result<Value> {
        let command = field(args, "command")?.trim();
        if command.is_empty() {
            return Err(NoToolEffect::new(anyhow::anyhow!("empty command")).into());
        }
        let before = args["verify"]
            .as_bool()
            .unwrap_or(false)
            .then(|| env.version())
            .transpose()
            .map_err(NoToolEffect::new)?
            .map(|v| v.digest);
        let timeout = std::time::Duration::from_secs(
            args["timeoutSecs"].as_u64().unwrap_or(30).clamp(1, 120),
        );
        let mut output=executor.block_on(crate::tools::process::run_observed(command,&self.env.directory,timeout,stopped,|pid|
            self.apply(vec![put(format!("{key}/started"),&json!({"pid":pid,"group":pid,"cwd":self.env.directory,"run":self.input.run.run_id}),0)?])))?;
        if let Some(before) = before {
            let after = env.version()?.digest;
            output["validationInputs"] = json!(env.validation_inputs);
            output["validationScopeVersion"] = json!(2);
            output["verified"] = json!(output["success"] == true && before == after);
            output["before"] = json!(before);
            output["after"] = json!(after);
            output["call"] = json!(key);
            output["spec_revision"] = json!(self.input.spec_revision);
            self.save_validation(&output)?;
        }
        self.apply(vec![put(format!("{key}/exit"), &output, 0)?])?;
        anyhow::ensure!(
            output["stop_reason"].is_null(),
            "shell terminated: {}; actual status saved",
            output["stop_reason"]
        );
        Ok(output)
    }
}

impl Bound {
    fn freeze(&self, env: &EnvironmentRecord, key: &str) -> anyhow::Result<Value> {
        let version = env.version().map_err(NoToolEffect::new)?;
        let spec = self
            .runtime
            .engine
            .store
            .spec(self.env.work, self.input.spec_revision)?;
        let validation = current_validation(
            &self.runtime.engine.store,
            self.env.work,
            &spec.definition.mandate.actions,
            self.input.spec_revision,
            &version.digest,
        )
        .map_err(|e| NoToolEffect::new(anyhow::anyhow!(e)))?;
        let pin = self
            .runtime
            .context
            .save(SaveContent {
                identity: format!("{key}/evidence"),
                work_id: Some(self.env.work),
                binding: self.input.run.work,
                run_id: Some(self.input.run.run_id.clone()),
                kind: ContentKind::Artifact {
                    artifact_id: format!("code-{}", super::context::operation(key)),
                    version: 1,
                    title: "代码改动与验证".into(),
                },
                sources: vec![self.input.goal.clone()],
                body: serde_json::to_string_pretty(
                    &json!({"version":version,"validation":validation}),
                )?,
            })?
            .pin;
        self.apply(vec![put(
            evidence_key(self.env.work, &pin)?,
            &evidence_binding(
                self.input.spec_revision,
                &version.digest,
                validation.as_ref(),
            ),
            0,
        )?])?;
        let artifacts=self.input.requirements.keys().map(|requirement|json!({"requirement":requirement,"artifact":pin,"evidence":[self.input.goal]})).collect::<Vec<_>>();
        Ok(
            json!({"artifact":pin,"digest":version.digest,"sources":[self.input.goal],"report_artifacts":artifacts}),
        )
    }
}
fn evidence_key(work: WorkId, pin: &mmdb::context::RecordPin) -> WorkResult<String> {
    Ok(format!(
        "code-evidence/{work}/{}",
        super::engine::digest(pin)?
    ))
}
fn evidence_binding(spec: u64, digest: &str, validation: Option<&Value>) -> Value {
    json!({"spec_revision":spec,"digest":digest,"validation":validation.map(|v| &v["call"])})
}
fn current_validation(
    store: &super::store::WorkStore,
    work: WorkId,
    actions: &std::collections::BTreeSet<WorkAction>,
    spec_revision: u64,
    version: &str,
) -> WorkResult<Option<Value>> {
    if !actions.contains(&WorkAction::ExecuteShell) {
        return Ok(None);
    }
    let receipt = store
        .get::<Value>(&format!("validation/{work}"))?
        .map(|record| record.value)
        .filter(|v| {
            v["validationScopeVersion"] == 2
                && v["verified"] == true
                && v["after"] == version
                && v["spec_revision"] == spec_revision
        });
    receipt.map(Some).ok_or(WorkError::Invalid(
        "run shell with verify=true for this specification and checkout version",
    ))
}
pub(super) fn check_delivery(
    store: &super::store::WorkStore,
    work: WorkId,
    artifacts: &[ArtifactEvidence],
) -> WorkResult<()> {
    let env: EnvironmentRecord = store.require(&format!("environment/{work}"))?.value;
    let current = env
        .version()
        .map_err(|e| WorkError::Rejected(e.to_string()))?
        .digest;
    let revision = store.work(work)?.spec_revision;
    let spec = store.spec(work, revision)?;
    let validation = current_validation(
        store,
        work,
        &spec.definition.mandate.actions,
        revision,
        &current,
    )?;
    let binding = evidence_binding(revision, &current, validation.as_ref());
    for a in artifacts {
        if store
            .get::<Value>(&evidence_key(work, &a.artifact)?)?
            .is_some_and(|s| s.value == binding)
        {
            return Ok(());
        }
    }
    Err(WorkError::Invalid(
        "delivery needs frozen code evidence for the current checkout version",
    ))
}
