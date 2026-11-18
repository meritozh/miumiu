//! Actual tool instances, bound to one execution's identity and source scope.
use super::{
    context::{operation, SaveContent},
    model::ExecutionRound,
    store::round_key,
    *,
};
use crate::{
    features::*,
    runtime::execution::{ExecutionInput, ExecutionOperation, ExecutionTool},
    tools::{
        sandbox::{Sandbox, SandboxLimits},
        types::*,
    },
};
use mmdb::context::RecordPin;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, sync::Arc};

struct WorkTools {
    runtime: Arc<WorkRuntime>,
    input: ExecutionInput,
}
impl WorkTools {
    fn identity(&self, invocation: &ToolInvocationContext) -> anyhow::Result<String> {
        let handle = invocation
            .execution
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("work execution authority is required"))?;
        handle.validate_root(&self.input.run)?;
        handle.validate_identity(
            invocation
                .run
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("work invocation identity is missing"))?,
        )?;
        let id = invocation
            .invocation_id
            .as_deref()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow::anyhow!("stable invocation identity is required"))?;
        Ok(format!("tool/{}/{id}", self.input.run.run_id))
    }
    fn work(&self) -> miumiu_core::WorkId {
        self.input.run.work.expect("assembled work input").work_id
    }
    fn owned(&self, pin: &RecordPin) -> WorkResult<ContentRecord> {
        self.runtime.context.owned(self.work(), pin)
    }
    /// Single-write tools can prove a bad source had no effect up to the
    /// first write. Errors from the save itself retain their normal outcome.
    fn save_derived(
        &self,
        identity: String,
        kind: ContentKind,
        body: String,
        sources: Vec<RecordPin>,
    ) -> anyhow::Result<ContentRecord> {
        for pin in &sources {
            self.owned(pin).map_err(|error| {
                NoToolEffect::new(anyhow::Error::new(error).context(
                    "sources must name original source or artifact pins owned by this work; the tool-envelope source is only a transcript record",
                ))
            })?;
        }
        Ok(self.save(identity, kind, body, sources)?)
    }
    fn save(
        &self,
        identity: String,
        kind: ContentKind,
        body: String,
        sources: Vec<RecordPin>,
    ) -> WorkResult<ContentRecord> {
        for pin in &sources {
            self.owned(pin)?;
        }
        self.runtime.context.save(SaveContent {
            identity,
            work_id: Some(self.work()),
            binding: self.input.run.work,
            run_id: Some(self.input.run.run_id.clone()),
            kind,
            body,
            sources,
        })
    }
}

pub(crate) fn assemble(
    runtime: &Arc<WorkRuntime>,
    input: &ExecutionInput,
    spec: &SpecDraft,
) -> anyhow::Result<Vec<ExecutionTool>> {
    let owner = Arc::new(WorkTools {
        runtime: runtime.clone(),
        input: input.clone(),
    });
    let mut tools = Vec::new();
    let features = &spec.mandate.features;
    let mut sandboxes = Vec::new();
    let mut origins = BTreeSet::new();
    let fixed_checkout = spec
        .harness
        .workspace
        .as_ref()
        .filter(|_| spec.harness.read_only);
    for resource in &spec.mandate.resources {
        if let Some(root) = fixed_checkout {
            match resource {
                WorkResource::Directory { path, .. } if path != root => continue,
                WorkResource::WebOrigin { .. } => continue,
                WorkResource::CodingProject(_) => {
                    anyhow::bail!("a coding Work requires a mutation-capable profile")
                }
                _ => {}
            }
        }
        match resource {
            WorkResource::Directory {
                path,
                writable: false,
            } => {
                let jailed = runtime.sandbox().jail(
                    path.to_str()
                        .ok_or_else(|| anyhow::anyhow!("non UTF-8 source directory"))?,
                )?;
                anyhow::ensure!(&jailed == path, "source directory identity changed");
                sandboxes.push(Sandbox::new(
                    jailed,
                    SandboxLimits {
                        max_read_bytes: 512 * 1024,
                        ..runtime.sandbox().limits()
                    },
                )?);
            }
            WorkResource::WebOrigin { origin } => {
                origins.insert(super::runtime::exact_origin(origin)?);
            }
            WorkResource::CodingProject(project) => {
                tools.extend(super::coding_tools::assemble(runtime, input, project)?)
            }
            WorkResource::WorkArtifacts => {}
            _ => anyhow::bail!("unsupported research resource"),
        }
    }
    if features.contains_feature_id(WORKSPACE_READ) && !sandboxes.is_empty() {
        tools.push(ExecutionTool::source(tool("read_file", "Read an authorized absolute file path. Returns a saved source pin and bounded UTF-8 text.", WORKSPACE_READ,
            json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}), ToolEffectContract::read_only(),
            Arc::new(ReadSource { owner: owner.clone(), sandboxes })))?);
    }
    if features.contains_feature_id(NETWORK_WEB) && !origins.is_empty() {
        for mut source in crate::tools::implementations::search_tools::scoped_search_tools(origins)
        {
            let inner = source.handler.clone();
            let search = source.name == "web_search";
            source.handler = Arc::new(WebSource {
                owner: owner.clone(),
                inner,
                search,
            });
            source.output_schema = json!({});
            source.description.push_str(" The exact returned material is saved; cite source.pin. Fetches and every redirect require an authorized origin.");
            tools.push(ExecutionTool::source(source)?);
        }
    }
    if features.contains_feature_id(KNOWLEDGE_MEMORY) {
        let mut variants = Vec::new();
        for (command, fields, required) in [
            (
                "read",
                json!({"pin":pin_schema(),"offset":{"type":"integer"},"limit":{"type":"integer"}}),
                vec!["pin", "offset", "limit"],
            ),
            ("inspect", json!({"pin":pin_schema()}), vec!["pin"]),
            (
                "recall",
                json!({"after":{"type":["string","null"]},"limit":{"type":"integer"}}),
                vec!["after", "limit"],
            ),
            (
                "save_note",
                json!({"text":{"type":"string"},"sources":{"type":"array","items":pin_schema()}}),
                vec!["text", "sources"],
            ),
            (
                "relate",
                json!({"from":pin_schema(),"to":pin_schema(),"name":{"type":"string"},"text":{"type":"string"},"sources":{"type":"array","items":pin_schema()}}),
                vec!["from", "to", "name", "text", "sources"],
            ),
            (
                "relations",
                json!({"pin":pin_schema(),"after":{"type":["string","null"]},"limit":{"type":"integer"}}),
                vec!["pin", "after", "limit"],
            ),
        ] {
            let mut properties = fields.as_object().unwrap().clone();
            properties.insert("command".into(), json!({"type":"string","enum":[command]}));
            let mut required = required;
            required.push("command");
            variants.push(json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}));
        }
        let context = tool("context", "Read only this work's saved inputs, sources, notes and artifacts. recall lists a bounded page with a continuation cursor. Save sourced inferences with save_note; relate connects two saved note objects. Read returns exact paged payload bytes as UTF-8 text. Use original pins returned inside work results. The outer tool-envelope source identifies only the transcript.", KNOWLEDGE_MEMORY,
            json!({"type":"object","properties":{"request":{"anyOf":variants}},"required":["request"],"additionalProperties":false}),
            ToolEffectContract::idempotent_write().with_idempotency_key_support(), Arc::new(ContextTools(owner.clone())));
        tools.push(ExecutionTool::context(
            context,
            [
                "read",
                "inspect",
                "recall",
                "save_note",
                "relate",
                "relations",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        )?);
    }
    anyhow::ensure!(
        features.contains_feature_id(ORCHESTRATION_WORK),
        "work feature is not authorized"
    );
    tools.push(ExecutionTool::work(tool("work_save_artifact", "Save an immutable artifact version before reporting. Supply an artifact_id, increasing version, title, full body and exact original source or artifact pins from inside tool results. Do not cite the outer tool-envelope transcript source.", ORCHESTRATION_WORK,
        json!({"type":"object","properties":{"artifact_id":{"type":"string"},"version":{"type":"integer"},"title":{"type":"string"},"body":{"type":"string"},"sources":{"type":"array","items":pin_schema()}},"required":["artifact_id","version","title","body","sources"],"additionalProperties":false}),
        ToolEffectContract::idempotent_write().with_idempotency_key_support(), Arc::new(ArtifactTool(owner.clone()))), ExecutionOperation::SaveArtifact));
    tools.extend(super::graphs::tools(runtime, input, &spec.mandate, &tools));
    let report_schema = json!({"type":"object","properties":{
        "body":{"type":"string"}, "processed_inputs":{"type":"array","items":{"type":"integer"}},
        "artifacts":{"type":"array","items":{"type":"object","properties":{"requirement":{"type":"string"},"artifact":pin_schema(),"evidence":{"type":"array","items":pin_schema()}},"required":["requirement","artifact","evidence"],"additionalProperties":false}},
        "new_sources":{"type":"array","items":pin_schema()}, "next":{"type":"string","enum":["deliver","continue"]}, "next_action":{"type":["string","null"]}
    },"required":["body","processed_inputs","artifacts","new_sources","next","next_action"],"additionalProperties":false});
    tools.push(ExecutionTool::work(tool("work_report", "Durably report this round and end execution. Deliver only with saved artifact pins satisfying every requirement. Sources must be original pins returned inside tool results, not the outer tool-envelope transcript source. Use next=deliver when the result is ready, including under human_review: delivery makes it available for human acceptance. Continue needs concrete new progress and a next action. No tools or final summary follow a successful report.", ORCHESTRATION_WORK,
        report_schema, ToolEffectContract::idempotent_write().with_idempotency_key_support(), Arc::new(ReportTool { owner: owner.clone(), decision: false })), ExecutionOperation::Report));
    tools.push(ExecutionTool::work(tool("work_request_input", "Ask the human a concrete unresolved question needed to proceed, with candidate answers, save progress, and end this round while waiting. For acceptance of a finished result, use work_report with next=deliver; human_review already provides the acceptance step. No tools follow a successful request.", ORCHESTRATION_WORK,
        json!({"type":"object","properties":{"body":{"type":"string"},"question":{"type":"string"},"choices":{"type":"array","items":{"type":"string"}},"processed_inputs":{"type":"array","items":{"type":"integer"}},"artifacts":{"type":"array","items":artifact_schema()},"new_sources":{"type":"array","items":pin_schema()}},"required":["body","question","choices","processed_inputs","artifacts","new_sources"],"additionalProperties":false}),
        ToolEffectContract::idempotent_write().with_idempotency_key_support(), Arc::new(ReportTool { owner, decision: true })), ExecutionOperation::RequestInput));
    Ok(tools)
}

pub(super) fn tool(
    name: &str,
    description: &str,
    feature: &str,
    input_schema: Value,
    effect: ToolEffectContract,
    handler: Arc<dyn ToolHandler>,
) -> Tool {
    Tool {
        name: name.into(),
        description: description.into(),
        input_schema,
        output_schema: json!({}),
        feature: FeatureId::new(feature).expect("static feature"),
        effect,
        memory_exposure: MemoryExposureContract::none(),
        handler,
    }
}

pub(super) fn pinned_read(
    runtime: Arc<WorkRuntime>,
    input: ExecutionInput,
    checkout: crate::harness::drivers::checkout::Checkout,
) -> Tool {
    tool("read_file","Read a tracked UTF-8 file from the fixed Git revision. Use a relative or checkout-absolute path. Use path '.' to list files, optionally with a prefix and an after cursor. Use offset to continue a file. Cite the Work source.pin returned with each page.",WORKSPACE_READ,
        json!({"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":0},"prefix":{"type":"string"},"after":{"type":"string"}},"required":["path"],"additionalProperties":false}),
        ToolEffectContract::read_only(),Arc::new(PinnedRead{owner:Arc::new(WorkTools{runtime,input}),checkout}))
}

struct PinnedRead {
    owner: Arc<WorkTools>,
    checkout: crate::harness::drivers::checkout::Checkout,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GitPage {
    path: std::path::PathBuf,
    #[serde(default)]
    offset: u64,
    after: Option<String>,
    prefix: Option<String>,
}
#[async_trait::async_trait]
impl ToolHandler for PinnedRead {
    async fn execute(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let identity = self.owner.identity(invocation)?;
        let page: GitPage = serde_json::from_value(input.clone())?;
        let path = if page.path.is_absolute() {
            page.path
                .strip_prefix(&self.checkout.root)
                .map_err(|_| anyhow::anyhow!("path outside the pinned checkout"))?
        } else {
            page.path.as_path()
        };
        let path = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF-8 path"))?;
        let (mut value, location, body, truncated) = if path == "." || path.is_empty() {
            anyhow::ensure!(page.offset == 0, "use an after cursor for a listing");
            let result = self
                .checkout
                .tool(
                    "list_files",
                    &json!({"after":page.after,"prefix":page.prefix}),
                )
                .await?;
            let body = serde_json::to_string(&result)?;
            let truncated = result["more"].as_bool() == Some(true);
            (
                result,
                format!("git:{}:tree", self.checkout.commit),
                body,
                truncated,
            )
        } else {
            anyhow::ensure!(
                page.after.is_none() && page.prefix.is_none(),
                "listing filters apply only to a directory listing"
            );
            let result = self
                .checkout
                .tool("read_file", &json!({"path":path,"offset":page.offset}))
                .await?;
            let text = result["text"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Git broker returned no text"))?
                .to_owned();
            let blob = result["blob"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Git broker returned no blob id"))?;
            let end = page.offset.saturating_add(text.len() as u64);
            let location = format!(
                "git:{}:{path}#{blob}@{}..{end}",
                self.checkout.commit, page.offset
            );
            let truncated = page.offset != 0 || !result["next_offset"].is_null();
            (result, location, text, truncated)
        };
        let owner = self.owner.clone();
        let runtime = owner.runtime.clone();
        let record = runtime
            .blocking(move || {
                Ok(owner.save(
                    identity,
                    ContentKind::Source {
                        location,
                        truncated,
                    },
                    body,
                    vec![],
                )?)
            })
            .await?;
        value["source"] = serde_json::to_value(record)?;
        Ok(value)
    }
    async fn execute_with_sources(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        source_derived(self.execute(input, invocation).await?)
    }
}

struct ReadSource {
    owner: Arc<WorkTools>,
    sandboxes: Vec<Arc<Sandbox>>,
}
#[async_trait::async_trait]
impl ToolHandler for ReadSource {
    async fn execute(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let identity = self.owner.identity(invocation)?;
        let path = input["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("path is required"))?;
        anyhow::ensure!(
            std::path::Path::new(path).is_absolute(),
            "use an absolute path inside an authorized source directory"
        );
        let resolved = self
            .sandboxes
            .iter()
            .find_map(|s| s.jail(path).ok())
            .ok_or_else(|| anyhow::anyhow!("file is outside authorized source directories"))?;
        let owner = self.owner.clone();
        let runtime = owner.runtime.clone();
        runtime
            .blocking(move || {
                use std::io::Read;
                let file = open_source(&resolved)?;
                anyhow::ensure!(file.metadata()?.is_file(), "source is not a regular file");
                let mut bytes = Vec::new();
                file.take(512 * 1024 + 1).read_to_end(&mut bytes)?;
                let truncated = bytes.len() > 512 * 1024;
                bytes.truncate(512 * 1024);
                if truncated {
                    if let Err(error) = std::str::from_utf8(&bytes) {
                        if error.error_len().is_none() {
                            bytes.truncate(error.valid_up_to());
                        }
                    }
                }
                let text = String::from_utf8(bytes)
                    .map_err(|_| anyhow::anyhow!("source file is not valid UTF-8"))?;
                let record = owner.save(
                    identity,
                    ContentKind::Source {
                        location: resolved.to_string_lossy().into_owned(),
                        truncated,
                    },
                    text.clone(),
                    vec![],
                )?;
                Ok::<_, anyhow::Error>(source_output(record, &text))
            })
            .await
    }
    async fn execute_with_sources(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        source_derived(self.execute(input, invocation).await?)
    }
}

struct WebSource {
    owner: Arc<WorkTools>,
    inner: Arc<dyn ToolHandler>,
    search: bool,
}
#[async_trait::async_trait]
impl ToolHandler for WebSource {
    async fn execute(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let identity = self.owner.identity(invocation)?;
        let mut bounded = input.clone();
        bounded["maxBytes"] = json!(512 * 1024);
        let result = self.inner.execute(&bounded, invocation).await?;
        let body = if self.search {
            serde_json::to_string(&result)?
        } else {
            result["content"].as_str().unwrap_or("").to_owned()
        };
        let kind = ContentKind::Source {
            location: result["url"]
                .as_str()
                .unwrap_or("https://html.duckduckgo.com")
                .into(),
            truncated: result["truncated"].as_bool().unwrap_or(false),
        };
        let owner = self.owner.clone();
        let runtime = owner.runtime.clone();
        runtime
            .blocking(move || {
                let record = owner.save(identity, kind, body.clone(), vec![])?;
                Ok::<_, anyhow::Error>(source_output(record, &body))
            })
            .await
    }
    async fn execute_with_sources(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        source_derived(self.execute(input, invocation).await?)
    }
}
fn source_output(record: ContentRecord, body: &str) -> Value {
    let mut end = body.len().min(24 * 1024);
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    json!({"source":record,"text":&body[..end],"presentation_truncated":end < body.len(),"next_offset":(end < body.len()).then_some(end)})
}
fn source_derived(value: Value) -> anyhow::Result<DerivedToolOutput> {
    let pin = serde_json::from_value(value["source"]["pin"].clone())?;
    Ok(DerivedToolOutput {
        value,
        sources: vec![pin],
    })
}

struct ArtifactTool(Arc<WorkTools>);
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactInput {
    artifact_id: String,
    version: u64,
    title: String,
    body: String,
    sources: Vec<RecordPin>,
}
#[async_trait::async_trait]
impl ToolHandler for ArtifactTool {
    async fn execute(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let identity = self.0.identity(invocation)?;
        let input: ArtifactInput =
            serde_json::from_value(input.clone()).map_err(NoToolEffect::new)?;
        anyhow::ensure!(
            !input.sources.is_empty() && input.title.len() <= 512,
            "artifact needs sources and a bounded title"
        );
        let owner = self.0.clone();
        let runtime = owner.runtime.clone();
        runtime
            .blocking(move || {
                let body = input.body;
                let record = owner.save_derived(
                    identity,
                    ContentKind::Artifact {
                        artifact_id: input.artifact_id,
                        version: input.version,
                        title: input.title,
                    },
                    body.clone(),
                    input.sources,
                )?;
                let mut value = serde_json::to_value(&record)?;
                if owner.input.environment_id.is_none() {
                    match owner
                        .runtime
                        .local_artifact(owner.work(), &record, body.as_bytes())
                    {
                        Ok(path) => value["local_artifact"] = json!(path),
                        Err(e) => value["local_copy_error"] = json!(e.to_string()),
                    }
                }
                Ok::<_, anyhow::Error>(value)
            })
            .await
    }
}

struct ReportTool {
    owner: Arc<WorkTools>,
    decision: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportInput {
    body: String,
    processed_inputs: Vec<u64>,
    artifacts: Vec<ArtifactEvidence>,
    new_sources: Vec<RecordPin>,
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    next_action: Option<String>,
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    choices: Vec<String>,
}
#[async_trait::async_trait]
impl ToolHandler for ReportTool {
    async fn execute(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        let identity = self.owner.identity(invocation)?;
        let input: ReportInput =
            serde_json::from_value(input.clone()).map_err(NoToolEffect::new)?;
        // Saving the report text is a durable effect. Reject contradictory
        // artifact mappings before writing the first record for this invocation.
        super::transition::report_requirement_keys(&input.artifacts).map_err(NoToolEffect::new)?;
        let owner = self.owner.clone();
        let decision = self.decision;
        let runtime = owner.runtime.clone();
        runtime
            .blocking(move || {
                let binding = owner.input.run.work.expect("work binding");
                let sources = (|| -> anyhow::Result<BTreeSet<RecordPin>> {
                    let mut sources = input.new_sources.iter().cloned().collect::<BTreeSet<_>>();
                    for artifact in &input.artifacts {
                        let record = owner.owned(&artifact.artifact)?;
                        anyhow::ensure!(
                            matches!(record.kind, ContentKind::Artifact { .. })
                                && record
                                    .binding
                                    .is_some_and(|b| b.cycle_no == binding.cycle_no),
                            "artifact belongs to another work cycle or is not a saved artifact"
                        );
                        for evidence in &artifact.evidence {
                            owner.owned(evidence).map_err(|_|anyhow::anyhow!("evidence must use a pin from the artifact's own sources; for code_evidence copy its report_artifacts entry including evidence exactly"))?;
                            anyhow::ensure!(
                                record.sources.contains(evidence),
                                "report evidence was not used by this artifact version"
                            );
                        }
                        sources.insert(record.pin);
                        sources.extend(artifact.evidence.iter().cloned());
                    }
                    for source in &input.new_sources {
                        owner.owned(source)?;
                    }
                    Ok(sources)
                })()
                .map_err(NoToolEffect::new)?;
                let next = if decision {
                    anyhow::ensure!(
                        input.next.is_none() && input.choices.len() <= 8,
                        "invalid decision report"
                    );
                    let question = owner
                        .save(
                            format!("{identity}/question"),
                            ContentKind::Report,
                            input
                                .question
                                .ok_or_else(|| anyhow::anyhow!("question is required"))?,
                            sources.iter().cloned().collect(),
                        )?
                        .pin;
                    let mut choices = Vec::new();
                    for (i, choice) in input.choices.into_iter().enumerate() {
                        choices.push(
                            owner
                                .save(
                                    format!("{identity}/choice/{i}"),
                                    ContentKind::Report,
                                    choice,
                                    vec![question.clone()],
                                )?
                                .pin,
                        );
                    }
                    ReportNext::NeedDecision { question, choices, child:None }
                } else {
                    anyhow::ensure!(
                        input.question.is_none() && input.choices.is_empty(),
                        "use work_request_input for a question"
                    );
                    match input.next.as_deref() {
                        Some("deliver") => ReportNext::Deliver,
                        Some("continue") => ReportNext::Continue {
                            next_action: owner
                                .save(
                                    format!("{identity}/next"),
                                    ContentKind::Report,
                                    input.next_action.ok_or_else(|| {
                                        anyhow::anyhow!("next_action is required")
                                    })?,
                                    sources.iter().cloned().collect(),
                                )?
                                .pin,
                        },
                        _ => anyhow::bail!("next must be deliver or continue"),
                    }
                };
                let report = owner
                    .save(
                        format!("{identity}/body"),
                        ContentKind::Report,
                        input.body,
                        sources.into_iter().collect(),
                    )?
                    .pin;
                let run_id = owner.input.run.run_id.clone();
                let round: ExecutionRound = owner
                    .runtime
                    .engine
                    .store
                    .require::<ExecutionRound>(&round_key(binding.work_id, &run_id))?
                    .value;
                // The report is tied to the original round; a concurrent user
                // update may only make it historical, never silently rebind it.
                anyhow::ensure!(round.binding == binding, "report round identity changed");
                let state = owner.runtime.engine.store.work(binding.work_id)?;
                let receipt = owner.runtime.engine.internal(InternalCommand {
                    operation_id: operation(&identity),
                    work_id: binding.work_id,
                    expected_revision: state.revision,
                    action: InternalAction::Report {
                        binding,
                        run_id,
                        proposal: ReportDraft {
                            report,
                            processed_inputs: input.processed_inputs,
                            artifacts: input.artifacts,
                            new_sources: input.new_sources,
                            next,
                        },
                    },
                })?;
                owner.runtime.wake.notify_one();
                Ok::<_, anyhow::Error>(json!({"receipt":receipt,"execution_ended":true}))
            })
            .await
    }
}

struct ContextTools(Arc<WorkTools>);
#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum ContextCommand {
    Read {
        pin: RecordPin,
        offset: u64,
        limit: usize,
    },
    Inspect {
        pin: RecordPin,
    },
    Recall {
        after: Option<String>,
        limit: usize,
    },
    SaveNote {
        text: String,
        sources: Vec<RecordPin>,
    },
    Relate {
        from: RecordPin,
        to: RecordPin,
        name: String,
        text: String,
        sources: Vec<RecordPin>,
    },
    Relations {
        pin: RecordPin,
        after: Option<String>,
        limit: usize,
    },
}
#[async_trait::async_trait]
impl ToolHandler for ContextTools {
    async fn execute(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<Value> {
        Ok(self.execute_with_sources(input, invocation).await?.value)
    }
    async fn execute_with_sources(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        let identity = self.0.identity(invocation)?;
        let command: ContextCommand = serde_json::from_value(input["request"].clone())?;
        let owner = self.0.clone();
        let runtime = owner.runtime.clone();
        runtime.blocking(move || {
            let mut dependencies = Vec::new();
            let value = match command {
                ContextCommand::Read { pin, offset, limit } => {
                    let page = owner.runtime.context.read(owner.work(), &pin, offset, limit)?;
                    dependencies.push(pin);
                    json!({"text":String::from_utf8_lossy(&page.bytes),"next_offset":page.next_offset,"total_bytes":page.total_bytes,"offset":offset})
                },
                ContextCommand::Inspect { pin } => { let record = owner.owned(&pin)?; dependencies.push(pin); serde_json::to_value(record)? },
                ContextCommand::Recall { after, limit } => {
                    let page = owner.runtime.context.list(owner.work(), after.as_deref(), limit)?;
                    dependencies.extend(page.items.iter().map(|r| r.pin.clone())); serde_json::to_value(page)?
                },
                ContextCommand::SaveNote { text, sources } => {
                    anyhow::ensure!(!sources.is_empty() && text.len() <= 60 * 1024, "a bounded note needs exact sources");
                    let record = owner.save_derived(identity, ContentKind::Note, text, sources)?;
                    dependencies.push(record.pin.clone()); serde_json::to_value(record)?
                },
                ContextCommand::Relate { from, to, name, text, mut sources } => {
                    anyhow::ensure!(name.len() <= 128 && text.len() <= 60 * 1024, "relation exceeds bound");
                    sources.push(from.clone()); sources.push(to.clone()); sources.sort(); sources.dedup();
                    let record = owner.save_derived(identity, ContentKind::Relation { from, to, name }, text, sources)?;
                    dependencies.push(record.pin.clone()); serde_json::to_value(record)?
                },
                ContextCommand::Relations { pin, after, limit } => {
                    owner.owned(&pin)?;
                    let mut page = owner.runtime.context.list(owner.work(), after.as_deref(), limit)?;
                    page.items.retain(|r| matches!(&r.kind, ContentKind::Relation { from, to, .. } if from == &pin || to == &pin));
                    dependencies.extend(page.items.iter().map(|r| r.pin.clone())); serde_json::to_value(page)?
                },
            };
            Ok::<_, anyhow::Error>(DerivedToolOutput { value, sources: dependencies })
        }).await
    }
}

pub(super) fn pin_schema() -> Value {
    json!({"type":"object","properties":{"record":{"type":"object","properties":{"era":{"type":"string"},"owner":{"type":"string"},"kind":{"type":"string","enum":["type","object","relation","history","checkpoint","action","action_execution"]},"id":{"type":"string"}},"required":["era","owner","kind","id"],"additionalProperties":false},"revision":{"type":"integer","minimum":1}},"required":["record","revision"],"additionalProperties":false})
}
fn artifact_schema() -> Value {
    json!({"type":"object","properties":{"requirement":{"type":"string"},"artifact":pin_schema(),"evidence":{"type":"array","items":pin_schema()}},"required":["requirement","artifact","evidence"],"additionalProperties":false})
}

/// Open the canonical authorized path one component at a time. Keeping each
/// directory descriptor prevents a symlink swap between jail and open from
/// redirecting the read outside the granted source tree.
fn open_source(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::{
        fd::{AsRawFd, FromRawFd},
        unix::ffi::OsStrExt,
    };
    if !path.is_absolute() {
        return Err(std::io::Error::other("source path must be absolute"));
    }
    let components = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(v) => Some(v),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut handle = std::fs::File::open("/")?;
    for (index, component) in components.iter().enumerate() {
        let name = std::ffi::CString::new(component.as_bytes()).map_err(std::io::Error::other)?;
        let flags = libc::O_RDONLY
            | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | if index + 1 < components.len() {
                libc::O_DIRECTORY
            } else {
                0
            };
        // SAFETY: both descriptors and the nul-terminated name stay alive for
        // openat. Each successful descriptor has exactly one File owner.
        let fd = unsafe { libc::openat(handle.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        handle = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    Ok(handle)
}

#[cfg(test)]
mod source_boundary_tests {
    use super::*;
    #[test]
    fn changed_ancestor_cannot_redirect_a_source_read() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let inside = root.path().join("docs");
        std::fs::create_dir(&inside).unwrap();
        std::fs::write(inside.join("source.txt"), "allowed").unwrap();
        std::fs::write(outside.path().join("source.txt"), "outside").unwrap();
        let sandbox = Sandbox::new(root.path().to_path_buf(), SandboxLimits::default()).unwrap();
        let resolved = sandbox.jail("docs/source.txt").unwrap();
        assert!(open_source(&resolved).is_ok());
        std::fs::rename(&inside, root.path().join("previous")).unwrap();
        std::os::unix::fs::symlink(outside.path(), &inside).unwrap();
        assert!(open_source(&resolved).is_err());
    }
}
