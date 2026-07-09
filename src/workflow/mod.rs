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

#[derive(Debug, Clone, Serialize)]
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
        let _lock_guard = WorkflowLockGuard::acquire(
            self.locks.clone(),
            definition.id.clone(),
        )?;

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
                let event_id = uuid::Uuid::new_v4().to_string();
                let now = chrono::Utc::now();
                self.store
                    .connection()
                    .execute(
                        r#"INSERT INTO memory_events (
                            event_id, session_id, task_id, agent_id, event_type,
                            source_type, content, raw_payload_json, created_at_ts,
                            created_at_iso, event_date, importance_hint, confidence_hint
                        ) VALUES (?, ?, NULL, 'workflow', 'workflow_write', ?, ?, NULL, ?, ?, ?, NULL, NULL)"#,
                        (
                            event_id.as_str(),
                            format!("workflow:{}", definition.id),
                            memory_kind.as_str(),
                            content.as_str(),
                            now.timestamp_millis(),
                            now.to_rfc3339(),
                            now.date_naive().to_string(),
                        ),
                    )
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
    store
        .connection()
        .execute(
            r#"INSERT INTO workflows (
                workflow_id, enabled, definition_json, source_path, updated_at_ts
            ) VALUES (?, ?, ?, ?, ?)
            ON CONFLICT(workflow_id) DO UPDATE SET
                enabled = excluded.enabled,
                definition_json = excluded.definition_json,
                source_path = excluded.source_path,
                updated_at_ts = excluded.updated_at_ts"#,
            (
                definition.id.as_str(),
                if definition.enabled { 1_i64 } else { 0_i64 },
                serde_json::to_string(definition)?,
                definition
                    .source_path
                    .clone()
                    .map(turso::Value::from)
                    .unwrap_or(turso::Value::Null),
                chrono::Utc::now().timestamp_millis(),
            ),
        )
        .await?;
    Ok(())
}

async fn insert_workflow_run(
    store: &MemoryStore,
    run_id: &str,
    workflow_id: &str,
    started_at_ts: i64,
) -> anyhow::Result<()> {
    store
        .connection()
        .execute(
            r#"INSERT INTO workflow_runs (
                run_id, workflow_id, status, started_at_ts, completed_at_ts, output_json, error
            ) VALUES (?, ?, 'running', ?, NULL, NULL, NULL)"#,
            (run_id, workflow_id, started_at_ts),
        )
        .await?;
    Ok(())
}

async fn complete_workflow_run(
    store: &MemoryStore,
    run_id: &str,
    status: &str,
    output: Option<&Value>,
    error: Option<&str>,
) -> anyhow::Result<()> {
    store
        .connection()
        .execute(
            r#"UPDATE workflow_runs
               SET status = ?, completed_at_ts = ?, output_json = ?, error = ?
               WHERE run_id = ?"#,
            (
                status,
                chrono::Utc::now().timestamp_millis(),
                output
                    .map(serde_json::to_string)
                    .transpose()?
                    .map(turso::Value::from)
                    .unwrap_or(turso::Value::Null),
                error.map(turso::Value::from).unwrap_or(turso::Value::Null),
                run_id,
            ),
        )
        .await?;
    Ok(())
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
    record
        .store
        .connection()
        .execute(
            r#"INSERT INTO workflow_step_runs (
                step_run_id, run_id, workflow_id, step_id, step_index, step_kind,
                status, started_at_ts, completed_at_ts, output_json, error
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
            (
                format!("{}:{}", record.run_id, record.idx),
                record.run_id,
                record.definition.id.as_str(),
                record.step.id(record.idx),
                record.idx as i64,
                record.step.kind(),
                record.status,
                now,
                now,
                record
                    .output
                    .map(serde_json::to_string)
                    .transpose()?
                    .map(turso::Value::from)
                    .unwrap_or(turso::Value::Null),
                record
                    .error
                    .map(turso::Value::from)
                    .unwrap_or(turso::Value::Null),
            ),
        )
        .await?;
    Ok(())
}

async fn persist_datasource_cursors(
    store: &MemoryStore,
    definition: &WorkflowDefinition,
    run_id: &str,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp_millis();
    for datasource in &definition.datasources {
        store
            .connection()
            .execute(
                r#"INSERT INTO datasource_cursors (
                    workflow_id, datasource_id, cursor_json, updated_at_ts
                ) VALUES (?, ?, ?, ?)
                ON CONFLICT(workflow_id, datasource_id) DO UPDATE SET
                    cursor_json = excluded.cursor_json,
                    updated_at_ts = excluded.updated_at_ts"#,
                (
                    definition.id.as_str(),
                    datasource.id.as_str(),
                    json!({ "lastRunId": run_id, "lastRunAtTs": now }).to_string(),
                    now,
                ),
            )
            .await?;
    }
    Ok(())
}

async fn last_workflow_run_started(
    store: &MemoryStore,
    workflow_id: &str,
) -> anyhow::Result<Option<i64>> {
    let mut rows = store
        .connection()
        .query(
            "SELECT MAX(started_at_ts) FROM workflow_runs WHERE workflow_id = ?",
            [workflow_id],
        )
        .await?;
    match rows.next().await? {
        Some(row) => Ok(row.get(0)?),
        None => Ok(None),
    }
}

async fn list_workflow_runs(
    store: &MemoryStore,
    workflow_id: &str,
    limit: usize,
) -> anyhow::Result<Vec<WorkflowRunSummary>> {
    let mut rows = store
        .connection()
        .query(
            r#"SELECT run_id, workflow_id, status, started_at_ts, completed_at_ts,
                      output_json, error
               FROM workflow_runs
               WHERE workflow_id = ?
               ORDER BY started_at_ts DESC
               LIMIT ?"#,
            (workflow_id, limit as i64),
        )
        .await?;
    let mut runs = Vec::new();
    while let Some(row) = rows.next().await? {
        let output_json: Option<String> = row.get(5)?;
        runs.push(WorkflowRunSummary {
            run_id: row.get(0)?,
            workflow_id: row.get(1)?,
            status: row.get(2)?,
            started_at_ts: row.get(3)?,
            completed_at_ts: row.get(4)?,
            output: output_json
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            error: row.get(6)?,
        });
    }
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
    fn acquire(
        locks: Arc<std::sync::Mutex<HashSet<String>>>,
        id: String,
    ) -> anyhow::Result<Self> {
        {
            let mut set = locks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !set.insert(id.clone()) {
                anyhow::bail!("workflow {id} is already running");
            }
        }
        Ok(Self { locks, id })
    }
}

impl Drop for WorkflowLockGuard {
    fn drop(&mut self) {
        let mut set = self
            .locks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
