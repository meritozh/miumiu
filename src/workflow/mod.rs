use crate::agent::core::Agent;
use crate::agent::types::{AgentConfig, AgentEvent};
use crate::llm::router::LlmRouter;
use crate::memory::store::MemoryStore;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{AgentKind, ToolInvocationContext};
use crate::workflow::rhai_runtime::RhaiWorkflowEngine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub mod event_sources;
pub mod rhai_runtime;

const NS_WORKFLOWS: &str = "runtime.workflows";
const NS_WORKFLOW_RUNS: &str = "runtime.workflow_runs";
const NS_WORKFLOW_STEPS: &str = "runtime.workflow_steps";
const NS_DATASOURCE_CURSORS: &str = "runtime.datasource_cursors";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDefinition {
    pub id: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<WorkflowSchedule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Value>,
    #[serde(default)]
    pub datasources: Vec<WorkflowDatasource>,
    #[serde(default)]
    pub steps: Vec<WorkflowStep>,
    #[serde(default)]
    pub retry: RetryPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    #[serde(default)]
    pub permissions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowSchedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowDatasource {
    pub id: String,
    #[serde(flatten)]
    pub config: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryPolicy {
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WorkflowStep {
    Tool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        tool: String,
        #[serde(default)]
        input: Value,
    },
    Agent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        prompt: String,
    },
    McpTool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        tool: String,
        #[serde(default)]
        input: Value,
    },
    HttpFetch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        url: String,
        #[serde(default = "default_http_method")]
        method: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<Value>,
    },
    MemorySearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        query: String,
        #[serde(default)]
        limit: Option<usize>,
    },
    WriteMemory {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        content: String,
        #[serde(
            default = "default_memory_kind",
            rename = "memoryKind",
            alias = "recordKind"
        )]
        memory_kind: String,
    },
}

impl WorkflowStep {
    fn id(&self, idx: usize) -> String {
        let explicit = match self {
            WorkflowStep::Tool { id, .. }
            | WorkflowStep::Agent { id, .. }
            | WorkflowStep::McpTool { id, .. }
            | WorkflowStep::HttpFetch { id, .. }
            | WorkflowStep::MemorySearch { id, .. }
            | WorkflowStep::WriteMemory { id, .. } => id,
        };
        explicit.clone().unwrap_or_else(|| format!("step-{idx}"))
    }

    fn kind(&self) -> &'static str {
        match self {
            WorkflowStep::Tool { .. } => "tool",
            WorkflowStep::Agent { .. } => "agent",
            WorkflowStep::McpTool { .. } => "mcpTool",
            WorkflowStep::HttpFetch { .. } => "httpFetch",
            WorkflowStep::MemorySearch { .. } => "memorySearch",
            WorkflowStep::WriteMemory { .. } => "writeMemory",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunSummary {
    pub run_id: String,
    pub workflow_id: String,
    pub status: String,
    pub started_at_ts: i64,
    pub completed_at_ts: Option<i64>,
    pub output: Option<Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowLoadReport {
    pub definitions: Vec<WorkflowDefinition>,
    pub diagnostics: Vec<String>,
}

#[derive(Clone)]
pub struct WorkflowRunner {
    definitions: Arc<Vec<WorkflowDefinition>>,
    diagnostics: Arc<Vec<String>>,
    store: Arc<MemoryStore>,
    registry: Arc<ToolRegistry>,
    router: Arc<LlmRouter>,
    locks: Arc<std::sync::Mutex<HashSet<String>>>,
    rhai: Arc<RhaiWorkflowEngine>,
    rhai_scripts: Arc<Vec<rhai_runtime::RhaiScriptInfo>>,
    rhai_paths: Arc<Vec<String>>,
}

impl WorkflowRunner {
    pub async fn load(
        paths: &[String],
        store: Arc<MemoryStore>,
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
    ) -> anyhow::Result<Self> {
        let report = load_workflows(paths);
        for definition in &report.definitions {
            persist_workflow_definition(store.as_ref(), definition).await?;
        }

        let rhai = Arc::new(RhaiWorkflowEngine::new(
            store.clone(),
            registry.clone(),
            router.clone(),
        ));
        let rhai_scripts = Arc::new(RhaiWorkflowEngine::list_scripts(paths));

        Ok(Self {
            definitions: Arc::new(report.definitions),
            diagnostics: Arc::new(report.diagnostics),
            store,
            registry,
            router,
            locks: Arc::new(std::sync::Mutex::new(HashSet::new())),
            rhai,
            rhai_scripts,
            rhai_paths: Arc::new(paths.to_vec()),
        })
    }

    pub fn definitions(&self) -> &[WorkflowDefinition] {
        &self.definitions
    }

    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// List discovered Rhai workflow scripts.
    pub fn rhai_scripts(&self) -> &[rhai_runtime::RhaiScriptInfo] {
        &self.rhai_scripts
    }

    /// Execute a named Rhai workflow script.
    pub async fn run_rhai(&self, name: &str) -> anyhow::Result<serde_json::Value> {
        for path in self.rhai_paths.iter() {
            let dir = PathBuf::from(path);
            let script_path = dir.join(format!("{name}.rhai"));
            if script_path.exists() {
                let script = tokio::fs::read_to_string(&script_path).await?;
                return self.rhai.execute_script(&script, name).await;
            }
        }
        anyhow::bail!("rhai workflow not found: {name}")
    }

    /// Execute an inline Rhai script string.
    pub async fn run_rhai_inline(&self, script: &str) -> anyhow::Result<serde_json::Value> {
        self.rhai.execute_script(script, "inline").await
    }

    /// Access the underlying Rhai engine (for advanced use / testing).
    pub fn rhai_engine(&self) -> &Arc<RhaiWorkflowEngine> {
        &self.rhai
    }

    pub async fn run_due(&self) -> Vec<anyhow::Result<WorkflowRunSummary>> {
        let mut results = Vec::new();
        for definition in self
            .definitions
            .iter()
            .filter(|definition| definition.enabled)
        {
            match self.is_due(definition).await {
                Ok(true) => results.push(self.run_workflow(definition).await),
                Ok(false) => {}
                Err(error) => results.push(Err(error)),
            }
        }
        results
    }

    pub async fn run_once(&self, id: &str) -> anyhow::Result<WorkflowRunSummary> {
        let definition = self
            .definitions
            .iter()
            .find(|definition| definition.id == id)
            .ok_or_else(|| anyhow::anyhow!("unknown workflow: {id}"))?;
        self.run_workflow(definition).await
    }

    pub async fn list_runs(
        &self,
        workflow_id: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<WorkflowRunSummary>> {
        list_workflow_runs(self.store.as_ref(), workflow_id, limit).await
    }

    async fn is_due(&self, definition: &WorkflowDefinition) -> anyhow::Result<bool> {
        let Some(schedule) = &definition.schedule else {
            return Ok(false);
        };
        let Some(interval_seconds) = schedule.interval_seconds else {
            return Ok(false);
        };
        let Some(last_started) =
            last_workflow_run_started(self.store.as_ref(), &definition.id).await?
        else {
            return Ok(true);
        };
        let elapsed = chrono::Utc::now().timestamp_millis() - last_started;
        Ok(elapsed >= (interval_seconds as i64 * 1000))
    }

    async fn run_workflow(
        &self,
        definition: &WorkflowDefinition,
    ) -> anyhow::Result<WorkflowRunSummary> {
        // RAII guard: inserts the workflow ID into the lock set on creation
        // and removes it on drop — even if the future is cancelled or panics.
        let _lock_guard = WorkflowLockGuard::acquire(self.locks.clone(), definition.id.clone())?;

        self.run_workflow_locked(definition).await
    }

    async fn run_workflow_locked(
        &self,
        definition: &WorkflowDefinition,
    ) -> anyhow::Result<WorkflowRunSummary> {
        let run_id = uuid::Uuid::new_v4().to_string();
        let started_at_ts = chrono::Utc::now().timestamp_millis();
        insert_workflow_run(self.store.as_ref(), &run_id, &definition.id, started_at_ts).await?;

        let mut outputs = Vec::new();
        for (idx, step) in definition.steps.iter().enumerate() {
            let mut last_error = None;
            let attempts = definition.retry.max_attempts.max(1);
            for _attempt in 0..attempts {
                let attempt_result = if let Some(timeout) = definition.timeout {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(timeout),
                        self.execute_step(definition, step),
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(anyhow::anyhow!(
                            "workflow step {} timed out after {}s",
                            step.id(idx),
                            timeout
                        )),
                    }
                } else {
                    self.execute_step(definition, step).await
                };

                match attempt_result {
                    Ok(output) => {
                        persist_workflow_step(WorkflowStepRunRecord {
                            store: self.store.as_ref(),
                            run_id: &run_id,
                            definition,
                            step,
                            idx,
                            status: "completed",
                            output: Some(&output),
                            error: None,
                        })
                        .await?;
                        outputs.push(json!({
                            "stepId": step.id(idx),
                            "kind": step.kind(),
                            "output": output,
                        }));
                        last_error = None;
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error.to_string());
                    }
                }
            }

            if let Some(error) = last_error {
                persist_workflow_step(WorkflowStepRunRecord {
                    store: self.store.as_ref(),
                    run_id: &run_id,
                    definition,
                    step,
                    idx,
                    status: "failed",
                    output: None,
                    error: Some(&error),
                })
                .await?;
                complete_workflow_run(
                    self.store.as_ref(),
                    &run_id,
                    "failed",
                    Some(&json!({ "steps": outputs })),
                    Some(&error),
                )
                .await?;
                anyhow::bail!(error);
            }
        }

        let output = json!({ "steps": outputs });
        complete_workflow_run(
            self.store.as_ref(),
            &run_id,
            "completed",
            Some(&output),
            None,
        )
        .await?;
        persist_datasource_cursors(self.store.as_ref(), definition, &run_id).await?;

        Ok(WorkflowRunSummary {
            run_id,
            workflow_id: definition.id.clone(),
            status: "completed".to_string(),
            started_at_ts,
            completed_at_ts: Some(chrono::Utc::now().timestamp_millis()),
            output: Some(output),
            error: None,
        })
    }

    async fn execute_step(
        &self,
        definition: &WorkflowDefinition,
        step: &WorkflowStep,
    ) -> anyhow::Result<Value> {
        match step {
            WorkflowStep::Tool { tool, input, .. } | WorkflowStep::McpTool { tool, input, .. } => {
                self.ensure_tool_permissions(definition, tool)?;
                let result = self
                    .registry
                    .execute(
                        tool,
                        input,
                        &ToolInvocationContext {
                            agent_type: AgentKind::Main,
                            turn_id: None,
                        },
                    )
                    .await?;
                if result.success {
                    Ok(result.output)
                } else {
                    anyhow::bail!(result.error.unwrap_or_else(|| "tool failed".to_string()))
                }
            }
            WorkflowStep::Agent { prompt, .. } => {
                let agent = Agent::new(
                    self.router.clone(),
                    self.registry.clone(),
                    AgentConfig::default(),
                );
                let mut rx = agent.subscribe();
                agent.prompt(prompt).await?;
                let mut text = String::new();
                while let Ok(event) = rx.try_recv() {
                    match event {
                        AgentEvent::TextDelta { delta } => text.push_str(&delta),
                        AgentEvent::Done { .. } | AgentEvent::Error { .. } => break,
                        AgentEvent::ToolStart { .. }
                        | AgentEvent::ToolEnd { .. }
                        | AgentEvent::Reasoning { .. }
                        | AgentEvent::TurnStart { .. } => {}
                    }
                }
                Ok(json!({ "text": text }))
            }
            WorkflowStep::HttpFetch {
                url, method, body, ..
            } => {
                ensure_permission(definition, "carrier")?;
                let client = reqwest::Client::new();
                let request = if method.eq_ignore_ascii_case("POST") {
                    client.post(url)
                } else {
                    client.get(url)
                };
                let request = if let Some(body) = body {
                    request.json(body)
                } else {
                    request
                };
                let response = request.send().await?;
                let status = response.status().as_u16();
                let text = response.text().await?;
                Ok(json!({
                    "status": status,
                    "body": text.chars().take(65536).collect::<String>(),
                }))
            }
            WorkflowStep::MemorySearch { query, limit, .. } => {
                ensure_permission(definition, "query")?;
                let records = self
                    .store
                    .fts_search(query, Some(limit.unwrap_or(10)))
                    .await?;
                Ok(json!(records
                    .into_iter()
                    .map(|record| json!({
                        "memoryId": record.memory_id,
                        "content": record.content,
                        "summary": record.summary,
                        "tier": record.tier.to_string(),
                    }))
                    .collect::<Vec<_>>()))
            }
            WorkflowStep::WriteMemory {
                content,
                memory_kind,
                ..
            } => {
                ensure_permission(definition, "write")?;
                let event_id = self
                    .store
                    .write_memory(content, format!("workflow:{memory_kind}"))
                    .await?;
                Ok(json!({ "eventId": event_id }))
            }
        }
    }

    fn ensure_tool_permissions(
        &self,
        definition: &WorkflowDefinition,
        tool: &str,
    ) -> anyhow::Result<()> {
        let Some(tool_def) = self.registry.get(tool) else {
            return Ok(());
        };
        for domain in &tool_def.required_tickets {
            ensure_permission(definition, domain)?;
        }
        Ok(())
    }
}

fn load_workflows(paths: &[String]) -> WorkflowLoadReport {
    let mut report = WorkflowLoadReport::default();
    for path in paths {
        let path = PathBuf::from(path);
        if path.is_dir() {
            load_workflow_dir(&path, &mut report);
        } else if path.exists() {
            load_workflow_file(&path, &mut report);
        }
    }
    report
}

fn load_workflow_dir(path: &Path, report: &mut WorkflowLoadReport) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        if matches!(ext, "json" | "yaml" | "yml") {
            load_workflow_file(&path, report);
        }
    }
}

fn load_workflow_file(path: &Path, report: &mut WorkflowLoadReport) {
    let source = path.to_string_lossy().to_string();
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) => {
            report.diagnostics.push(format!("{source}: {error}"));
            return;
        }
    };

    let parsed = match path.extension().and_then(|ext| ext.to_str()) {
        Some("yaml") | Some("yml") => {
            serde_yaml::from_str::<WorkflowDefinition>(&raw).map_err(|error| error.to_string())
        }
        _ => serde_json::from_str::<WorkflowDefinition>(&raw).map_err(|error| error.to_string()),
    };

    match parsed {
        Ok(mut definition) => {
            definition.source_path = Some(source);
            report.definitions.push(definition);
        }
        Err(error) => report.diagnostics.push(format!("{source}: {error}")),
    }
}

fn ensure_permission(definition: &WorkflowDefinition, domain: &str) -> anyhow::Result<()> {
    if definition
        .permissions
        .iter()
        .any(|permission| permission == domain)
    {
        Ok(())
    } else {
        anyhow::bail!(
            "workflow {} does not grant standing-order permission '{domain}'",
            definition.id
        )
    }
}

async fn persist_workflow_definition(
    store: &MemoryStore,
    definition: &WorkflowDefinition,
) -> anyhow::Result<()> {
    store.put_state(NS_WORKFLOWS, definition.id.as_bytes(), definition)
}

async fn insert_workflow_run(
    store: &MemoryStore,
    run_id: &str,
    workflow_id: &str,
    started_at_ts: i64,
) -> anyhow::Result<()> {
    store.put_state(
        NS_WORKFLOW_RUNS,
        run_id.as_bytes(),
        &WorkflowRunSummary {
            run_id: run_id.to_string(),
            workflow_id: workflow_id.to_string(),
            status: "running".to_string(),
            started_at_ts,
            completed_at_ts: None,
            output: None,
            error: None,
        },
    )
}

async fn complete_workflow_run(
    store: &MemoryStore,
    run_id: &str,
    status: &str,
    output: Option<&Value>,
    error: Option<&str>,
) -> anyhow::Result<()> {
    let Some(mut run): Option<WorkflowRunSummary> =
        store.get_state(NS_WORKFLOW_RUNS, run_id.as_bytes())?
    else {
        return Ok(());
    };
    run.status = status.to_string();
    run.completed_at_ts = Some(chrono::Utc::now().timestamp_millis());
    run.output = output.cloned();
    run.error = error.map(str::to_string);
    store.put_state(NS_WORKFLOW_RUNS, run_id.as_bytes(), &run)
}

struct WorkflowStepRunRecord<'a> {
    store: &'a MemoryStore,
    run_id: &'a str,
    definition: &'a WorkflowDefinition,
    step: &'a WorkflowStep,
    idx: usize,
    status: &'a str,
    output: Option<&'a Value>,
    error: Option<&'a str>,
}

async fn persist_workflow_step(record: WorkflowStepRunRecord<'_>) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp_millis();
    let key = format!("{}:{}", record.run_id, record.idx);
    record.store.put_state(
        NS_WORKFLOW_STEPS,
        key.as_bytes(),
        &json!({
            "stepRunId": key,
            "runId": record.run_id,
            "workflowId": record.definition.id,
            "stepId": record.step.id(record.idx),
            "stepIndex": record.idx,
            "stepKind": record.step.kind(),
            "status": record.status,
            "startedAtTs": now,
            "completedAtTs": now,
            "output": record.output,
            "error": record.error,
        }),
    )
}

async fn persist_datasource_cursors(
    store: &MemoryStore,
    definition: &WorkflowDefinition,
    run_id: &str,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp_millis();
    for datasource in &definition.datasources {
        let key = format!("{}\0{}", definition.id, datasource.id);
        store.put_state(
            NS_DATASOURCE_CURSORS,
            key.as_bytes(),
            &json!({ "lastRunId": run_id, "lastRunAtTs": now }),
        )?;
    }
    Ok(())
}

async fn last_workflow_run_started(
    store: &MemoryStore,
    workflow_id: &str,
) -> anyhow::Result<Option<i64>> {
    Ok(store
        .scan_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS)?
        .into_iter()
        .filter(|run| run.workflow_id == workflow_id)
        .map(|run| run.started_at_ts)
        .max())
}

async fn list_workflow_runs(
    store: &MemoryStore,
    workflow_id: &str,
    limit: usize,
) -> anyhow::Result<Vec<WorkflowRunSummary>> {
    let mut runs = store
        .scan_state::<WorkflowRunSummary>(NS_WORKFLOW_RUNS)?
        .into_iter()
        .filter(|run| run.workflow_id == workflow_id)
        .collect::<Vec<_>>();
    runs.sort_by_key(|run| std::cmp::Reverse(run.started_at_ts));
    runs.truncate(limit);
    Ok(runs)
}

fn default_enabled() -> bool {
    true
}

fn default_max_attempts() -> u32 {
    1
}

fn default_http_method() -> String {
    "GET".to_string()
}

fn default_memory_kind() -> String {
    "workflow".to_string()
}

/// RAII guard for workflow execution locks. Acquires the lock in `acquire`
/// and releases it on `Drop`, ensuring the lock is always freed even if the
/// surrounding future is cancelled or panics.
///
/// Uses `std::sync::Mutex` (not tokio) so the lock can be released
/// synchronously in `Drop` — avoiding a race condition where a deferred
/// `tokio::spawn` removal task runs *after* a new `acquire()` for the same
/// ID, causing a false "already running" rejection. The lock is held only
/// briefly for HashSet insert/remove, so a std Mutex is appropriate.
struct WorkflowLockGuard {
    locks: Arc<std::sync::Mutex<HashSet<String>>>,
    id: String,
}

impl WorkflowLockGuard {
    fn acquire(locks: Arc<std::sync::Mutex<HashSet<String>>>, id: String) -> anyhow::Result<Self> {
        {
            let mut set = locks.lock().unwrap_or_else(|e| e.into_inner());
            if !set.insert(id.clone()) {
                anyhow::bail!("workflow {id} is already running");
            }
        }
        Ok(Self { locks, id })
    }
}

impl Drop for WorkflowLockGuard {
    fn drop(&mut self) {
        let mut set = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_workflow_definition() {
        let raw = r#"{
            "id": "daily",
            "enabled": true,
            "schedule": { "intervalSeconds": 60 },
            "permissions": ["query"],
            "steps": [
                { "kind": "memorySearch", "id": "search", "query": "rust", "limit": 3 }
            ]
        }"#;
        let definition: WorkflowDefinition = serde_json::from_str(raw).unwrap();
        assert_eq!(definition.id, "daily");
        assert_eq!(definition.steps[0].kind(), "memorySearch");
        assert_eq!(definition.permissions, vec!["query"]);
    }

    #[test]
    fn missing_permission_blocks_step() {
        let definition: WorkflowDefinition = serde_json::from_str(
            r#"{
                "id": "blocked",
                "steps": [{ "kind": "memorySearch", "query": "rust" }]
            }"#,
        )
        .unwrap();
        let err = ensure_permission(&definition, "query").unwrap_err();
        assert!(err.to_string().contains("standing-order permission"));
    }
}
