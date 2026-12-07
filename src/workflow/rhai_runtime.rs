//! Rhai-based workflow engine.
//!
//! Workflows are Rhai scripts that can call `agent()`, `tool_call()`,
//! `memory_search()`, `memory_write()`, `sleep()`, `trigger()`, `emit()`,
//! `log()`, and run tasks in parallel via `parallel([...]).all() / .any() /
//! .stream(cb)`. Scripts live in `.miumiu/workflows/` and are triggered by
//! timer, chat command, or file-watch events.
//!
//! Rhai scripts run in `spawn_blocking` so the calling tokio thread is never
//! blocked. Async operations (agent calls, tool execution) are bridged via
//! `Handle::current().block_on()`.
//!
//! # Script API
//!
//! ```rhai
//! let reply = agent("what is the capital of France?");
//! let result = tool_call("web_search", #{ query: "rust lang" });
//! let facts = memory_search("rust", 5);
//! let id = memory_write("rust is a systems language", "note");
//!
//! // Parallel — all (ordered results)
//! let results = parallel([|| agent("A"), || agent("B")]).all();
//!
//! // Parallel — any (first success wins)
//! let first = parallel([|| agent("fast"), || agent("slow")]).any();
//!
//! // Parallel — stream (callback per completion)
//! parallel([|| t1(), || t2()]).stream(|r, i| { log("done " + i); });
//!
//! sleep(5);
//! log("step complete");
//! ```

use std::sync::Arc;

use rhai::{Array, Dynamic, Engine, EvalAltResult, FnPtr, Map, NativeCallContext};
use serde_json::{json, Value};

use crate::agent::core::Agent;
use crate::agent::types::{AgentConfig, AgentEvent};
use crate::features::{
    FeatureScopeId, FeatureSnapshot, KNOWLEDGE_MEMORY, WORKSPACE_READ, WORKSPACE_WRITE,
};
use crate::llm::router::LlmRouter;
use crate::memory::system::{MemoryResponse, RuntimeMemoryCommand, RuntimeMemoryHandle};
use crate::runtime::context::ContextCoordinator;
use crate::runtime::run::RunContext;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::ToolInvocationContext;

#[derive(Clone)]
struct ScriptExecution {
    owner: crate::runtime::blocking::Attempt,
    deadline: std::time::Instant,
    runtime: tokio::runtime::Handle,
}
thread_local! {static SCRIPT: std::cell::RefCell<Option<ScriptExecution>> = const { std::cell::RefCell::new(None) };}
impl ScriptExecution {
    fn current() -> Self {
        SCRIPT.with_borrow(|s| s.clone().expect("script execution scope"))
    }
    fn enter<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Restore(Option<ScriptExecution>);
        impl Drop for Restore {
            fn drop(&mut self) {
                SCRIPT.replace(self.0.take());
            }
        }
        let _restore = Restore(SCRIPT.replace(Some(self.clone())));
        let _runtime = self.runtime.enter();
        f()
    }
    fn stopped(&self) -> bool {
        self.owner.stop.is_cancelled() || std::time::Instant::now() >= self.deadline
    }
    fn block_on<T>(
        &self,
        job: impl std::future::Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        anyhow::ensure!(!self.stopped(), "workflow stopped before dispatch");
        self.runtime.block_on(self.owner.scope(job))
    }
}

#[derive(Clone)]
struct ScriptContext {
    context: Arc<ContextCoordinator>,
    run: RunContext,
    sources: Arc<std::sync::Mutex<Vec<mmdb::context::RecordPin>>>,
}

impl ScriptContext {
    fn child_run(&self, features: &FeatureSnapshot) -> RunContext {
        let mut run = self
            .run
            .child(crate::runtime::run::RunKind::Subagent, features);
        run.run_id = format!("{}:rhai:{}", self.run.run_id, run.run_id);
        run
    }
}

// ── ParallelTasks ────────────────────────────────────────────────────

/// Opaque handle returned by `parallel([...])`. Methods `.all()`, `.any()`,
/// and `.stream(cb)` control how results are collected.
#[derive(Clone)]
pub struct ParallelTasks {
    tasks: Vec<FnPtr>,
}

// ── RhaiWorkflowEngine ───────────────────────────────────────────────

/// Holds the Rhai engine and shared dependencies.
pub struct RhaiWorkflowEngine {
    engine: Arc<Engine>,
    #[allow(dead_code)]
    memory: RuntimeMemoryHandle,
    #[allow(dead_code)]
    registry: Arc<ToolRegistry>,
    #[allow(dead_code)]
    router: Arc<LlmRouter>,
    feature_scope: FeatureScopeId,
    feature_snapshot: Arc<FeatureSnapshot>,
    coordinator: Option<Arc<ContextCoordinator>>,
}

impl RhaiWorkflowEngine {
    /// Maximum wall-clock time a Rhai script is allowed to run (seconds).
    const MAX_EXECUTION_SECS: u64 = 300; // 5 minutes
    /// Maximum seconds allowed for a single sleep() call.
    const MAX_SLEEP_SECS: u64 = 60;
    /// Maximum nesting depth for agent() calls from Rhai scripts.
    const MAX_AGENT_RECURSION: u32 = 3;

    pub fn new(
        memory: RuntimeMemoryHandle,
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
        feature_scope: FeatureScopeId,
        feature_snapshot: Arc<FeatureSnapshot>,
    ) -> Self {
        Self::build(
            memory,
            registry,
            router,
            feature_scope,
            feature_snapshot,
            None,
        )
    }

    fn build(
        memory: RuntimeMemoryHandle,
        registry: Arc<ToolRegistry>,
        router: Arc<LlmRouter>,
        feature_scope: FeatureScopeId,
        feature_snapshot: Arc<FeatureSnapshot>,
        context: Option<ScriptContext>,
    ) -> Self {
        let agent_feature_snapshot = Arc::new(
            feature_snapshot
                .attenuate("workflow-worker", &[WORKSPACE_READ, WORKSPACE_WRITE])
                .expect("workflow worker features must attenuate the workflow profile"),
        );
        let mut engine = Engine::new();

        engine.on_progress(|_| {
            ScriptExecution::current()
                .stopped()
                .then(|| Dynamic::from("workflow cancelled or exceeded maximum execution time"))
        });

        // Register ParallelTasks as a custom Rhai type.
        engine.register_type_with_name::<ParallelTasks>("ParallelTasks");

        // ── agent(prompt) ────────────────────────────────────────────
        // Enforces MAX_AGENT_RECURSION to prevent unbounded agent nesting.
        {
            let registry = registry.clone();
            let router = router.clone();
            let feature_snapshot = agent_feature_snapshot;
            let max_depth = Self::MAX_AGENT_RECURSION;
            let context = context.clone();
            engine.register_fn(
                "agent",
                move |prompt: String| -> Result<Dynamic, Box<EvalAltResult>> {
                    // Track recursion depth via thread-local counter.
                    thread_local! {
                        static AGENT_DEPTH: std::cell::Cell<u32> =
                            const { std::cell::Cell::new(0) };
                    }
                    let current_depth = AGENT_DEPTH.with(|c| c.get());
                    if current_depth >= max_depth {
                        let err: Box<EvalAltResult> =
                            format!("agent() recursion depth limit ({max_depth}) reached").into();
                        return Err(err);
                    }
                    AGENT_DEPTH.with(|c| c.set(current_depth + 1));

                    let rt = ScriptExecution::current();
                    let registry = registry.clone();
                    let router = router.clone();
                    let context = context.clone();
                    let feature_snapshot = feature_snapshot.clone();
                    let result = rt.block_on(async move {
                        run_agent_turn(
                            router,
                            registry,
                            &prompt,
                            feature_scope,
                            feature_snapshot,
                            context,
                        )
                        .await
                    });

                    // Restore depth on return.
                    AGENT_DEPTH.with(|c| c.set(current_depth));

                    result.map_err(|e| format!("agent() failed: {e}").into())
                },
            );
        }

        // Rhai reserves call() for FnPtr invocation; use a distinct tool name.
        // ── tool_call(tool, args) ────────────────────────────────────────
        {
            let registry = registry.clone();
            let context = context.clone();
            let feature_snapshot = feature_snapshot.clone();
            engine.register_fn(
                "tool_call",
                move |tool: String, args: Map| -> Result<Dynamic, Box<EvalAltResult>> {
                    let rt = ScriptExecution::current();
                    let registry = registry.clone();
                    let context = context.clone();
                    let feature_snapshot = feature_snapshot.clone();
                    rt.block_on(async move {
                        run_tool_call(
                            registry,
                            &tool,
                            &rhai_map_to_json(&args),
                            feature_scope,
                            feature_snapshot,
                            context,
                        )
                        .await
                    })
                    .map_err(|e| format!("tool_call() failed: {e}").into())
                },
            );
        }

        // ── memory_search(query, limit) ──────────────────────────────
        {
            let memory = memory.clone();
            let context = context.clone();
            let registry = registry.clone();
            let memory_enabled = feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY);
            let feature_snapshot = feature_snapshot.clone();
            engine.register_fn(
                "memory_search",
                move |query: String, limit: i64| -> Result<Dynamic, Box<EvalAltResult>> {
                    if !memory_enabled {
                        return Err(
                            "knowledge/memory is not available in this feature scope".into()
                        );
                    }
                    let rt = ScriptExecution::current();
                    let memory = memory.clone();
                    let context = context.clone();
                    let registry = registry.clone();
                    let feature_snapshot = feature_snapshot.clone();
                    rt.block_on(async move {
                        if context.is_some() {
                            anyhow::ensure!((1..=12).contains(&limit), "context recall limit must be 1..=12");
                            run_tool_call(registry, "context", &json!({"command":"recall", "query": {
                                "text": query, "seeds": [], "valid_at_ms": chrono::Utc::now().timestamp_millis(),
                                "budget": {"max_candidates":4096,"max_edges":512,"max_depth":2,"max_results":limit}
                            }}), feature_scope, feature_snapshot, context).await
                        } else { run_memory_search(memory, &query, limit as usize).await }
                    })
                    .map_err(|e| format!("memory_search() failed: {e}").into())
                },
            );
        }

        // memory_query as alias
        {
            let memory = memory.clone();
            let context = context.clone();
            let registry = registry.clone();
            let memory_enabled = feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY);
            let feature_snapshot = feature_snapshot.clone();
            engine.register_fn(
                "memory_query",
                move |query: String, limit: i64| -> Result<Dynamic, Box<EvalAltResult>> {
                    if !memory_enabled {
                        return Err(
                            "knowledge/memory is not available in this feature scope".into()
                        );
                    }
                    let rt = ScriptExecution::current();
                    let memory = memory.clone();
                    let context = context.clone();
                    let registry = registry.clone();
                    let feature_snapshot = feature_snapshot.clone();
                    rt.block_on(async move {
                        if context.is_some() {
                            anyhow::ensure!((1..=12).contains(&limit), "context recall limit must be 1..=12");
                            run_tool_call(registry, "context", &json!({"command":"recall", "query": {
                                "text": query, "seeds": [], "valid_at_ms": chrono::Utc::now().timestamp_millis(),
                                "budget": {"max_candidates":4096,"max_edges":512,"max_depth":2,"max_results":limit}
                            }}), feature_scope, feature_snapshot, context).await
                        } else { run_memory_search(memory, &query, limit as usize).await }
                    })
                    .map_err(|e| format!("memory_query() failed: {e}").into())
                },
            );
        }

        // ── memory_write(content, kind) ──────────────────────────────
        {
            let memory = memory.clone();
            let memory_enabled = feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY);
            engine.register_fn(
                "memory_write",
                move |content: String, kind: String| -> Result<Dynamic, Box<EvalAltResult>> {
                    if !memory_enabled {
                        return Err(
                            "knowledge/memory is not available in this feature scope".into()
                        );
                    }
                    let rt = ScriptExecution::current();
                    let memory = memory.clone();
                    rt.block_on(async move { run_memory_put(memory, &content, &kind).await })
                        .map_err(|e| format!("memory_write() failed: {e}").into())
                },
            );
        }

        // memory_put as backward-compatible alias
        {
            let memory = memory.clone();
            let memory_enabled = feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY);
            engine.register_fn(
                "memory_put",
                move |content: String, kind: String| -> Result<Dynamic, Box<EvalAltResult>> {
                    if !memory_enabled {
                        return Err(
                            "knowledge/memory is not available in this feature scope".into()
                        );
                    }
                    let rt = ScriptExecution::current();
                    let memory = memory.clone();
                    rt.block_on(async move { run_memory_put(memory, &content, &kind).await })
                        .map_err(|e| format!("memory_put() failed: {e}").into())
                },
            );
        }

        // ── sleep(seconds) ───────────────────────────────────────────
        // Capped at MAX_SLEEP_SECS to prevent scripts from blocking the
        // thread pool for too long.
        engine.register_fn("sleep", |seconds: i64| -> Result<(), Box<EvalAltResult>> {
            let capped = seconds.max(0).min(Self::MAX_SLEEP_SECS as i64);
            if capped != seconds {
                tracing::warn!(
                    "[workflow] sleep({seconds}s) capped at {}s",
                    Self::MAX_SLEEP_SECS
                );
            }
            let scope=ScriptExecution::current();
            scope.block_on(async {
                tokio::select! {
                    biased;
                    _=scope.owner.stop.cancelled()=>anyhow::bail!("workflow cancelled"),
                    _=tokio::time::sleep_until(scope.deadline.into())=>anyhow::bail!("workflow deadline reached"),
                    _=tokio::time::sleep(std::time::Duration::from_secs(capped as u64))=>Ok(()),
                }
            }).map_err(|e|e.to_string())?;
            Ok(())
        });

        // ── trigger(id, data) ───────────────────────────────────────
        engine.register_fn(
            "trigger",
            |id: String, data: Map| -> Result<(), Box<EvalAltResult>> {
                let json_data = rhai_map_to_json(&data);
                tracing::info!("[workflow] trigger {id}: {json_data}");
                Ok(())
            },
        );

        // ── emit(data) ──────────────────────────────────────────────
        engine.register_fn("emit", |_data: Dynamic| -> Result<(), Box<EvalAltResult>> {
            tracing::info!("[workflow] emit event");
            Ok(())
        });

        // ── log(msg) ────────────────────────────────────────────────
        engine.register_fn("log", |msg: String| {
            tracing::info!("[workflow] {msg}");
        });
        engine.register_fn("log", |msg: Dynamic| {
            tracing::info!("[workflow] {msg:?}");
        });

        // ── parallel([closures...]) → ParallelTasks ─────────────────
        engine.register_fn(
            "parallel",
            |tasks: Array| -> Result<ParallelTasks, Box<EvalAltResult>> {
                let mut fnptrs = Vec::with_capacity(tasks.len());
                for (i, d) in tasks.into_iter().enumerate() {
                    let type_name = d.type_name().to_string();
                    let fp: FnPtr = d.try_cast().ok_or_else(|| {
                        let err: Box<EvalAltResult> = format!(
                            "parallel() element {i} must be a closure (|| ...), got {type_name}"
                        )
                        .into();
                        err
                    })?;
                    fnptrs.push(fp);
                }
                Ok(ParallelTasks { tasks: fnptrs })
            },
        );

        // ── ParallelTasks.all() ──────────────────────────────────────
        // Each closure runs on its own OS thread (via std::thread::scope).
        // FnPtr closures call agent()/tool_call() which internally block_on
        // async work, so real threads give genuine parallelism.
        engine.register_fn(
            "all",
            |ctx: NativeCallContext,
             handle: ParallelTasks|
             -> Result<Dynamic, Box<EvalAltResult>> {
                let tasks = handle.tasks;
                let n = tasks.len();

                let results: Vec<Result<Dynamic, Box<EvalAltResult>>> = std::thread::scope(|s| {
                    let mut handles = Vec::with_capacity(n);
                    for fnptr in tasks {
                        let ctx_ref = &ctx;
                        let scope = ScriptExecution::current();
                        handles.push(s.spawn(move || {
                            scope.enter(|| fnptr.call_within_context::<Dynamic>(ctx_ref, ()))
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| h.join().unwrap_or_else(|_| Err("thread panicked".into())))
                        .collect()
                });

                let output: Vec<Dynamic> = results
                    .into_iter()
                    .map(|r| match r {
                        Ok(v) => v,
                        Err(e) => json_to_dynamic(&json!({
                            "__error": true,
                            "message": e.to_string(),
                        })),
                    })
                    .collect();
                Ok(Dynamic::from(output))
            },
        );

        // ── ParallelTasks.any() ──────────────────────────────────────
        engine.register_fn(
            "any",
            |ctx: NativeCallContext,
             handle: ParallelTasks|
             -> Result<Dynamic, Box<EvalAltResult>> {
                let tasks = handle.tasks;

                if tasks.is_empty() {
                    return Ok(Dynamic::UNIT);
                }

                let (tx, rx) =
                    std::sync::mpsc::channel::<(usize, Result<Dynamic, Box<EvalAltResult>>)>();

                std::thread::scope(|s| {
                    for (i, fnptr) in tasks.into_iter().enumerate() {
                        let ctx_ref = &ctx;
                        let tx = tx.clone();
                        let scope = ScriptExecution::current();
                        s.spawn(move || {
                            let r =
                                scope.enter(|| fnptr.call_within_context::<Dynamic>(ctx_ref, ()));
                            let _ = tx.send((i, r));
                        });
                    }
                    drop(tx);

                    let mut last_err: Option<String> = None;
                    while let Ok((_i, result)) = rx.recv() {
                        match result {
                            Ok(v) => return Ok(v),
                            Err(e) => last_err = Some(e.to_string()),
                        }
                    }
                    Ok(json_to_dynamic(&json!({
                        "__error": true,
                        "message": last_err.unwrap_or_else(|| "all tasks failed".into()),
                    })))
                })
            },
        );

        // ── ParallelTasks.stream(callback) ───────────────────────────
        engine.register_fn(
            "stream",
            |ctx: NativeCallContext,
             handle: ParallelTasks,
             callback: FnPtr|
             -> Result<(), Box<EvalAltResult>> {
                let tasks = handle.tasks;

                let (tx, rx) =
                    std::sync::mpsc::channel::<(usize, Result<Dynamic, Box<EvalAltResult>>)>();

                std::thread::scope(|s| {
                    for (i, fnptr) in tasks.into_iter().enumerate() {
                        let ctx_ref = &ctx;
                        let tx = tx.clone();
                        let scope = ScriptExecution::current();
                        s.spawn(move || {
                            let r =
                                scope.enter(|| fnptr.call_within_context::<Dynamic>(ctx_ref, ()));
                            let _ = tx.send((i, r));
                        });
                    }
                    drop(tx);

                    while let Ok((i, result)) = rx.recv() {
                        let val = match result {
                            Ok(v) => v,
                            Err(e) => json_to_dynamic(&json!({
                                "__error": true,
                                "message": e.to_string(),
                            })),
                        };
                        callback
                            .call_within_context::<()>(&ctx, (val, i as i64))
                            .map_err(|e| {
                                let err: Box<EvalAltResult> =
                                    format!("stream callback error at {i}: {e}").into();
                                err
                            })?;
                    }
                    Ok(())
                })
            },
        );

        Self {
            engine: Arc::new(engine),
            memory,
            registry,
            router,
            feature_scope,
            feature_snapshot,
            coordinator: None,
        }
    }

    /// Attach the process-owned context store for direct script execution.
    pub fn with_context(mut self, context: Arc<ContextCoordinator>) -> Self {
        self.coordinator = Some(context);
        self
    }

    /// A per-execution engine captures trusted identity in every nested call,
    /// including parallel closures. No mutable global session is shared.
    #[cfg(test)]
    pub(crate) async fn execute_script_with_context(
        &self,
        script: &str,
        name: &str,
        context: Arc<ContextCoordinator>,
        run: RunContext,
    ) -> anyhow::Result<Value> {
        Ok(self
            .execute_script_output(script, name, context, run)
            .await?
            .value)
    }

    pub(crate) async fn execute_script_output(
        &self,
        script: &str,
        name: &str,
        context: Arc<ContextCoordinator>,
        run: RunContext,
    ) -> anyhow::Result<crate::tools::types::DerivedToolOutput> {
        let sources = Arc::new(std::sync::Mutex::new(Vec::new()));
        let value = Self::build(
            self.memory.clone(),
            self.registry.clone(),
            self.router.clone(),
            self.feature_scope,
            self.feature_snapshot.clone(),
            Some(ScriptContext {
                context,
                run,
                sources: sources.clone(),
            }),
        )
        .execute_script_unbound(script, name)
        .await?;
        let sources = sources
            .lock()
            .map_err(|_| anyhow::anyhow!("script source collector failed"))?
            .clone();
        Ok(crate::tools::types::DerivedToolOutput { value, sources })
    }

    /// Execute a Rhai workflow script in a blocking thread.
    pub async fn execute_script(&self, script: &str, script_name: &str) -> anyhow::Result<Value> {
        if let Some(context) = &self.coordinator {
            let run = RunContext::root(
                format!("workflow:rhai:{script_name}"),
                crate::runtime::run::RunKind::Workflow,
                &self.feature_snapshot,
            );
            return Ok(self
                .execute_script_output(script, script_name, context.clone(), run)
                .await?
                .value);
        }
        self.execute_script_unbound(script, script_name).await
    }

    async fn execute_script_unbound(
        &self,
        script: &str,
        script_name: &str,
    ) -> anyhow::Result<Value> {
        let script = script.to_string();
        let name = script_name.to_string();
        let engine = self.engine.clone();

        let parent = crate::runtime::blocking::Attempt::current().unwrap_or_default();
        let scope = ScriptExecution {
            owner: crate::runtime::blocking::Attempt {
                stop: parent.stop.child_token(),
                jobs: parent.jobs.clone(),
            },
            runtime: tokio::runtime::Handle::current(),
            deadline: std::time::Instant::now()
                + std::time::Duration::from_secs(Self::MAX_EXECUTION_SECS),
        };
        let _stop_on_drop = scope.owner.stop.clone().drop_guard();
        let result = parent
            .jobs
            .run(move || {
                let eval_result = scope.enter(|| engine.eval::<Dynamic>(&script));
                // Detect timeout: if on_progress terminated the script, the result
                // will be a string containing the timeout message.
                match eval_result {
                    Ok(dynamic) => {
                        // Check if the dynamic is a timeout string.
                        let is_timeout = if dynamic.type_name() == "string" {
                            format!("{dynamic:?}").contains("exceeded maximum execution time")
                        } else {
                            false
                        };
                        if is_timeout {
                            Err(anyhow::anyhow!(
                                "workflow '{name}' timed out: exceeded maximum execution time"
                            ))
                        } else {
                            Ok(dynamic)
                        }
                    }
                    Err(e) => Err(anyhow::anyhow!("workflow '{name}' error: {e}")),
                }
            })
            .await??;

        Ok(dynamic_to_json(result))
    }

    /// Execute a named workflow from the scripts directory.
    pub async fn execute_named(
        &self,
        scripts_dir: &std::path::Path,
        name: &str,
    ) -> anyhow::Result<Value> {
        let script_path = scripts_dir.join(format!("{name}.rhai"));
        if !script_path.exists() {
            anyhow::bail!("workflow script not found: {script_path:?}");
        }
        let script = tokio::fs::read_to_string(&script_path).await?;
        self.execute_script(&script, name).await
    }

    /// List available Rhai workflow scripts.
    pub fn list_scripts(paths: &[String]) -> Vec<RhaiScriptInfo> {
        let mut scripts = Vec::new();
        for path in paths {
            let dir = std::path::PathBuf::from(path);
            if !dir.is_dir() {
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("rhai") {
                        let name = path
                            .file_stem()
                            .and_then(|n| n.to_str())
                            .unwrap_or("unknown")
                            .to_string();
                        scripts.push(RhaiScriptInfo {
                            name,
                            path: path.to_string_lossy().to_string(),
                        });
                    }
                }
            }
        }
        scripts
    }
}

/// Metadata about a discovered Rhai workflow script.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RhaiScriptInfo {
    pub name: String,
    pub path: String,
}

// ── Action execution helpers ────────────────────────────────────────────

async fn run_agent_turn(
    router: Arc<LlmRouter>,
    registry: Arc<ToolRegistry>,
    prompt: &str,
    feature_scope: FeatureScopeId,
    feature_snapshot: Arc<FeatureSnapshot>,
    context: Option<ScriptContext>,
) -> anyhow::Result<Dynamic> {
    let agent = Agent::new(
        router,
        registry,
        AgentConfig {
            feature_scope,
            feature_snapshot: feature_snapshot.clone(),
            ..Default::default()
        },
    );
    let mut rx = agent.subscribe();
    if let Some(context) = context {
        use crate::llm::types::ChatContentPart;
        use crate::runtime::conversation::ConversationTurnRecord;
        let run = context.child_run(&feature_snapshot);
        let parts = vec![ChatContentPart::text(prompt)];
        let turn = context
            .context
            .begin_turn(
                run.clone(),
                parts.clone(),
                ConversationTurnRecord::new(
                    &run.thread_id,
                    &run.run_id,
                    crate::runtime::run::RunKind::Subagent,
                    prompt,
                ),
                None,
            )
            .await?;
        turn.add_context_sources(vec![turn.user.pin.clone()])
            .await?;
        let mut prefixes = Vec::new();
        if feature_snapshot.contains_feature_id(KNOWLEDGE_MEMORY) {
            let (prefix, sources) = context
                .context
                .recall_prefix_with_sources(&run, prompt.to_owned(), Some(turn.user.pin.clone()))
                .await?;
            turn.add_context_sources(sources).await?;
            prefixes.push(ChatContentPart::text(prefix));
        }
        agent
            .prompt_parts_durable(parts.clone(), parts, prefixes, run, turn.clone())
            .await?;
        let sources = turn.context_sources().await;
        {
            let mut collected = context
                .sources
                .lock()
                .map_err(|_| anyhow::anyhow!("script source collector failed"))?;
            crate::tools::types::merge_context_sources(&mut collected, sources)?;
        }
        let (completed, _) = turn.projected_turn().await;
        context
            .context
            .runtime
            .cache_conversation_turn(&completed)?;
    } else {
        agent.prompt(prompt).await?;
    }

    let mut text = String::new();
    let mut usage = json!({});
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::TextDelta { delta } => text.push_str(&delta),
            AgentEvent::Done { usage: u, .. } => {
                usage = u
                    .map(|u| {
                        json!({
                            "input_tokens": u.input_tokens,
                            "output_tokens": u.output_tokens,
                            "total_tokens": u.total_tokens,
                        })
                    })
                    .unwrap_or(serde_json::Value::Null);
                break;
            }
            AgentEvent::Error { message } => {
                return Ok(json_to_dynamic(&json!({
                    "__error": true,
                    "message": message,
                })));
            }
            _ => {}
        }
    }

    if let Some(message) = agent
        .messages()
        .await
        .into_iter()
        .rev()
        .find(|message| message.role() == "assistant")
    {
        text = message.text_for_storage();
    }
    Ok(json_to_dynamic(&json!({ "text": text, "usage": usage })))
}

async fn run_tool_call(
    registry: Arc<ToolRegistry>,
    tool: &str,
    args: &Value,
    feature_scope: FeatureScopeId,
    feature_snapshot: Arc<FeatureSnapshot>,
    context: Option<ScriptContext>,
) -> anyhow::Result<Dynamic> {
    let snapshot = registry.snapshot(feature_scope, &feature_snapshot);
    let result = if let Some(context) = context {
        use crate::tools::types::{MemoryExposureContract, ToolEffectContract, ToolOutcome};
        use mmdb::context::{HistoryKind, ToolOutcome as SavedOutcome};
        let run = context.child_run(&feature_snapshot);
        let call_id = format!("{}:tool", run.run_id);
        let definition = snapshot.get(tool);
        let effect = definition
            .as_ref()
            .map_or_else(ToolEffectContract::pure, |tool| tool.effect);
        let exposure = definition
            .as_ref()
            .map_or_else(MemoryExposureContract::none, |tool| {
                tool.memory_exposure.clone()
            });
        let start = AgentEvent::ToolStart {
            tool_name: tool.into(),
            tool_call_id: call_id.clone(),
            arguments: args.clone(),
            effect_contract: effect,
            memory_exposure: exposure.clone(),
        };
        context
            .context
            .append(
                &run,
                format!("{}:tool:{call_id}:call", run.run_id),
                HistoryKind::ToolCall {
                    message_id: None,
                    call_id: call_id.clone(),
                    tool_name: tool.into(),
                },
                serde_json::to_value(start)?,
            )
            .await?;
        context
            .context
            .runtime
            .record_tool_call_start_with_memory_exposure(
                &run.thread_id,
                &run.run_id,
                &call_id,
                tool,
                args,
                effect,
                exposure,
            )
            .await?;
        let invocation = ToolInvocationContext::new(feature_scope, &feature_snapshot)
            .with_run(run.clone())
            .with_invocation_id(call_id.clone());
        let dispatched = snapshot.execute(tool, args, &invocation).await;
        let (output, success, outcome, error) = match &dispatched {
            Ok(result) => (
                result.output.to_string(),
                result.success,
                result.outcome,
                result.error.clone(),
            ),
            Err(error) => (
                String::new(),
                false,
                ToolOutcome::EffectUnknown,
                Some(error.to_string()),
            ),
        };
        let saved = match outcome {
            ToolOutcome::Succeeded => SavedOutcome::Succeeded,
            ToolOutcome::RejectedBeforeDispatch => SavedOutcome::RejectedBeforeDispatch,
            ToolOutcome::FailedNoEffect => SavedOutcome::FailedNoEffect,
            ToolOutcome::EffectUnknown => SavedOutcome::EffectUnknown,
        };
        let end = AgentEvent::ToolEnd {
            tool_name: tool.into(),
            tool_call_id: call_id.clone(),
            result: output.clone(),
            success,
            outcome,
            error: error.clone(),
        };
        context
            .context
            .append_with_sources(
                &run,
                format!("{}:tool:{call_id}:result", run.run_id),
                HistoryKind::ToolResult {
                    call_id: call_id.clone(),
                    outcome: saved,
                },
                serde_json::to_value(end)?,
                dispatched
                    .as_ref()
                    .map(|result| result.context_sources.clone())
                    .unwrap_or_default(),
            )
            .await?;
        if let Ok(result) = &dispatched {
            let mut sources = context
                .sources
                .lock()
                .map_err(|_| anyhow::anyhow!("script source collector failed"))?;
            crate::tools::types::merge_context_sources(
                &mut sources,
                result.context_sources.iter().cloned(),
            )?;
        }
        context
            .context
            .runtime
            .record_tool_call_end(&call_id, &output, outcome, error.as_deref())
            .await?;
        dispatched?
    } else {
        snapshot
            .execute(
                tool,
                args,
                &ToolInvocationContext::new(feature_scope, &feature_snapshot),
            )
            .await?
    };

    if result.success {
        Ok(json_to_dynamic(&result.output))
    } else {
        let msg = result.error.unwrap_or_else(|| "tool failed".to_string());
        Ok(json_to_dynamic(&json!({
            "__error": true,
            "message": msg,
        })))
    }
}

async fn run_memory_search(
    memory: RuntimeMemoryHandle,
    query: &str,
    limit: usize,
) -> anyhow::Result<Dynamic> {
    match memory
        .execute(RuntimeMemoryCommand::Recall {
            query: query.to_string(),
            limit,
        })
        .await?
    {
        MemoryResponse::Recall { batch } => Ok(json_to_dynamic(&json!(batch
            .citations
            .into_iter()
            .map(rhai_memory_search_result_json)
            .collect::<Vec<_>>()))),
        _ => anyhow::bail!("native memory recall returned an unexpected response"),
    }
}

fn rhai_memory_search_result_json(record: crate::memory::system::MemoryCitation) -> Value {
    json!({
        "id": crate::runtime::memory_record::record_ref_label(record.record),
        "record": record.record,
        "revision": record.revision,
        "text": record.text,
        "scope": record.scope,
        "temporal": record.temporal,
        "evidenceIds": record.evidence_ids,
        "evidence": record.evidence,
        "exactMatch": record.exact_match,
        "matchedTermCount": record.matched_term_count,
    })
}

async fn run_memory_put(
    memory: RuntimeMemoryHandle,
    content: &str,
    kind: &str,
) -> anyhow::Result<Dynamic> {
    match memory
        .execute(RuntimeMemoryCommand::RecordExternalEvidence {
            source_id: format!("workflow:rhai:{kind}"),
            content: content.to_string(),
            observed_at_ms: mmdb::now_ms(),
        })
        .await?
    {
        MemoryResponse::Unsupported { operation, reason } => {
            anyhow::bail!("{operation} is not available: {reason}")
        }
        _ => anyhow::bail!("native memory write returned an unexpected response"),
    }
}

// ── Conversion helpers ──────────────────────────────────────────────────

fn rhai_map_to_json(map: &Map) -> Value {
    let mut obj = serde_json::Map::new();
    for (k, v) in map {
        obj.insert(k.to_string(), dynamic_to_json(v.clone()));
    }
    Value::Object(obj)
}

fn json_to_dynamic(value: &Value) -> Dynamic {
    match value {
        Value::Null => Dynamic::UNIT,
        Value::Bool(b) => Dynamic::from(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Dynamic::from(i)
            } else if let Some(f) = n.as_f64() {
                Dynamic::from(f)
            } else {
                Dynamic::from(n.to_string())
            }
        }
        Value::String(s) => Dynamic::from(s.clone()),
        Value::Array(arr) => {
            let items: Vec<Dynamic> = arr.iter().map(json_to_dynamic).collect();
            Dynamic::from(items)
        }
        Value::Object(obj) => {
            let mut map = Map::new();
            for (k, v) in obj {
                map.insert(k.as_str().into(), json_to_dynamic(v));
            }
            Dynamic::from(map)
        }
    }
}

fn dynamic_to_json(d: Dynamic) -> Value {
    if d.is_unit() {
        return Value::Null;
    }
    if let Ok(b) = d.as_bool() {
        return Value::Bool(b);
    }
    if let Ok(i) = d.as_int() {
        return json!(i);
    }
    if let Ok(f) = d.as_float() {
        return json!(f);
    }
    if let Ok(s) = d.clone().into_string() {
        return Value::String(s);
    }
    if let Some(arr) = d.read_lock::<Array>() {
        let items: Vec<Value> = arr.iter().map(|d| dynamic_to_json(d.clone())).collect();
        return Value::Array(items);
    }
    if let Some(map) = d.read_lock::<Map>() {
        return rhai_map_to_json(&map);
    }
    Value::String(d.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::registry::Registry;
    use crate::llm::types::LlmConfig;
    use crate::memory::system::AssistantMemory;
    use crate::runtime::store::RuntimeStore;
    use mmdb::context::{ContextError, HistoryKind, InformationKind, ObjectInput, TypeDefinition};
    use mmdb::native_memory::{
        Actor, ClaimId, EvidenceId, MemoryDatabase, OperationId, RecordRef, Scope, TemporalFacts,
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sleeping_script_cannot_dispatch_after_its_graph_attempt_stops() {
        let temp = tempfile::tempdir().unwrap();
        let database =
            Arc::new(MemoryDatabase::create_context(temp.path().join("context")).unwrap());
        let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let memory = AssistantMemory::bootstrap(database.clone(), runtime.shared_state()).runtime;

        let registry = Arc::new(ToolRegistry::new());
        let features = Arc::new(crate::features::standard_snapshot());
        let root = temp.path().join("checkout");
        std::fs::create_dir(&root).unwrap();
        let sandbox =
            crate::tools::sandbox::Sandbox::new(root.clone(), Default::default()).unwrap();
        let _registrations: Vec<_> = crate::tools::implementations::file_tools::file_tools(sandbox)
            .into_iter()
            .map(|tool| registry.register_scoped(FeatureScopeId::GLOBAL, tool).unwrap())
            .collect();
        let config = LlmConfig {
            providers: Default::default(),
            routing: Default::default(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        let router = Arc::new(LlmRouter::new(Arc::new(
            Registry::build(Vec::new(), &config).unwrap(),
        )));
        let engine = RhaiWorkflowEngine::new(
            memory,
            registry,
            router,
            FeatureScopeId::GLOBAL,
            features.clone(),
        );
        let owner = crate::runtime::blocking::Attempt::default();
        let task_owner = owner.clone();
        let task = tokio::spawn(async move {
            task_owner.scope(engine.execute_script(
            r#"tool_call("write", #{path:"entered",content:"yes"}); sleep(30); tool_call("write", #{path:"late",content:"no"})"#,"cancel-probe")).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !root.join("entered").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        owner.stop.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(2), owner.jobs.drain())
            .await
            .unwrap();
        assert!(task.await.unwrap().is_err());
        assert!(!root.join("late").exists());
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn context_inspect_tool_call_original_and_script_output_follow_source_purge() {
        let temp = tempfile::tempdir().unwrap();
        let database =
            Arc::new(MemoryDatabase::create_context(temp.path().join("context")).unwrap());
        let runtime = Arc::new(RuntimeStore::open(temp.path().join("runtime")).unwrap());
        let memory = AssistantMemory::bootstrap(database.clone(), runtime.shared_state()).runtime;
        let context = ContextCoordinator::new(database, runtime).unwrap();
        let registry = Arc::new(ToolRegistry::new());
        let features = Arc::new(crate::features::standard_snapshot());
        let _context_registration = registry
            .register_scoped(FeatureScopeId::GLOBAL, context.tool())
            .unwrap();
        let config = LlmConfig {
            providers: Default::default(),
            routing: Default::default(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: Default::default(),
        };
        let router = Arc::new(LlmRouter::new(Arc::new(
            Registry::build(Vec::new(), &config).unwrap(),
        )));
        let engine = RhaiWorkflowEngine::new(
            memory,
            registry,
            router,
            FeatureScopeId::GLOBAL,
            features.clone(),
        );
        let run = RunContext::chat("rhai-inspect-purge", &features);
        let seed_payload = json!({"task": "copy an existing note from a script"});
        let seed = context
            .append(
                &run,
                "seed".into(),
                HistoryKind::Notice,
                seed_payload.clone(),
            )
            .await
            .unwrap();
        let store = context
            .database
            .context(context.access(Some(&run), Actor::System))
            .unwrap();
        let type_pin = store
            .define_type(OperationId::new(), TypeDefinition::note(Scope::Personal))
            .unwrap()
            .pin;
        let text = "private-script-copy-完整原文;".repeat(2048);
        let source = store
            .save_object(
                OperationId::new(),
                ObjectInput {
                    type_pin,
                    scope: Scope::Personal,
                    properties: std::collections::BTreeMap::from([("text".into(), json!(text))]),
                    sources: vec![seed.pin.clone()],
                    information: InformationKind::Inference,
                    temporal: TemporalFacts::observed_at(1),
                },
            )
            .unwrap()
            .pin;
        let inspected = serde_json::to_value(store.read(&source).unwrap()).unwrap();
        let args = json!({"command": "inspect", "pin": source})
            .to_string()
            .replace('{', "#{");
        let script = format!(
            r#"let inspected = tool_call("context", {args}); #{{copied: inspected.body.value.text}}"#
        );
        let output = engine
            .execute_script_output(&script, "inspect-note", context.clone(), run.clone())
            .await
            .unwrap();
        let expected = json!({"copied": text});
        assert_eq!(output.value, expected);

        let originals = context.history(&run.thread_id, 0, 100).await.unwrap();
        assert!(originals.next_sequence.is_none());
        let results = originals
            .entries
            .iter()
            .filter(|header| {
                matches!(
                    header.history.as_ref().map(|entry| &entry.kind),
                    Some(HistoryKind::ToolResult { .. })
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        let original = results[0];
        let event: AgentEvent =
            serde_json::from_value(context.read_json(original).await.unwrap()).unwrap();
        let AgentEvent::ToolEnd {
            tool_name,
            result,
            success,
            outcome,
            error,
            ..
        } = event
        else {
            panic!("expected the complete tool_call result original");
        };
        assert_eq!(tool_name, "context");
        assert!(success);
        assert_eq!(outcome, crate::tools::types::ToolOutcome::Succeeded);
        assert!(error.is_none());
        assert_eq!(serde_json::from_str::<Value>(&result).unwrap(), inspected);

        // The script returns a copy without a pin in its value. Its real source
        // collector must still make the coordinator's durable copy purge-aware.
        let returned = context
            .append_with_sources(
                &run,
                "script-output".into(),
                HistoryKind::Notice,
                output.value,
                output.sources,
            )
            .await
            .unwrap();
        let returned_header = store.inspect_header(&returned.pin).unwrap();
        assert_eq!(context.read_json(&returned_header).await.unwrap(), expected);
        context
            .database
            .context(context.access(None, Actor::User))
            .unwrap()
            .purge(OperationId::new(), source.clone())
            .unwrap();
        for pin in [source, original.pin.clone(), returned.pin] {
            let error = context.read_payload(pin, 0, 4096).await.unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<ContextError>(),
                    Some(ContextError::Unavailable(_))
                ),
                "{error:#}"
            );
        }
        let seed_page = context.read_payload(seed.pin, 0, 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&seed_page.bytes).unwrap(),
            seed_payload
        );
    }

    #[test]
    fn memory_search_output_preserves_native_identity_and_evidence() {
        let claim_id = ClaimId::new();
        let evidence_id = EvidenceId::new();
        let result = dynamic_to_json(json_to_dynamic(&rhai_memory_search_result_json(
            crate::memory::system::MemoryCitation {
                record: RecordRef::Claim(claim_id),
                revision: 4,
                scope: Scope::Personal,
                temporal: TemporalFacts::observed_at(20),
                evidence_ids: vec![evidence_id],
                evidence: Vec::new(),
                text: "Alice".to_string(),
                exact_match: false,
                matched_term_count: 1,
            },
        )));

        assert_eq!(result["id"], format!("claim:{claim_id}"));
        assert_eq!(result["revision"], 4);
        assert_eq!(result["evidenceIds"], json!([evidence_id]));
        assert_eq!(result["text"], "Alice");
    }

    #[test]
    fn json_dynamic_roundtrip() {
        let original = json!({
            "name": "test",
            "count": 42,
            "ratio": 3.125,
            "active": true,
            "tags": ["a", "b"],
            "nested": { "key": "value" },
            "nothing": null,
        });
        let d = json_to_dynamic(&original);
        let back = dynamic_to_json(d);
        assert_eq!(original, back);
    }

    #[test]
    fn rhai_map_conversion() {
        let mut map = Map::new();
        map.insert("hello".into(), Dynamic::from("world"));
        map.insert("num".into(), Dynamic::from(42_i64));
        let v = rhai_map_to_json(&map);
        assert_eq!(v["hello"], "world");
        assert_eq!(v["num"], 42);
    }
}
