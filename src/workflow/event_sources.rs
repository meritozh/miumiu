//! Event sources that can trigger Rhai workflows.
//!
//! An `EventSource` produces events that map to workflow names. The
//! `EventBus` collects sources and dispatches triggered workflows to the
//! `WorkflowRunner`.
//!
//! Currently implemented:
//! - `TimerEventSource` — fires on a fixed interval (seconds)
//!
//! Planned:
//! - `FileWatchSource` — fires on filesystem changes
//! - `McpEventSource` — fires on MCP server notifications

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::workflow::rhai_runtime::RhaiScriptInfo;
use crate::workflow::WorkflowRunner;

// ── Event types ──────────────────────────────────────────────────────

/// An event that can trigger a workflow.
#[derive(Debug, Clone)]
pub struct WorkflowEvent {
    pub source: String,
    pub workflow_name: String,
    pub payload: serde_json::Value,
    pub triggered_at_ts: i64,
}

// ── EventSource trait ────────────────────────────────────────────────

/// Something that can produce events over time.
#[async_trait::async_trait]
pub trait EventSource: Send + Sync {
    /// Human-readable name for logging.
    fn name(&self) -> &str;

    /// Start producing events. Sends events on `tx`. Runs until `shutdown`
    /// resolves.
    async fn run(
        &self,
        tx: mpsc::Sender<WorkflowEvent>,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()>;
}

// ── TimerEventSource ─────────────────────────────────────────────────

/// Triggers a named workflow on a fixed interval.
pub struct TimerEventSource {
    pub name: String,
    pub workflow_name: String,
    pub interval: Duration,
    pub payload: serde_json::Value,
}

impl TimerEventSource {
    pub fn new(
        name: impl Into<String>,
        workflow_name: impl Into<String>,
        interval_secs: u64,
    ) -> Self {
        Self {
            name: name.into(),
            workflow_name: workflow_name.into(),
            interval: Duration::from_secs(interval_secs),
            payload: serde_json::Value::Null,
        }
    }

    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = payload;
        self
    }
}

#[async_trait::async_trait]
impl EventSource for TimerEventSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn run(
        &self,
        tx: mpsc::Sender<WorkflowEvent>,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let mut interval = tokio::time::interval(self.interval);
        // Skip the immediate first tick.
        interval.tick().await;

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        tracing::info!("[event_source:{}] shutting down", self.name);
                        break;
                    }
                }
                _ = interval.tick() => {
                    let event = WorkflowEvent {
                        source: self.name.clone(),
                        workflow_name: self.workflow_name.clone(),
                        payload: self.payload.clone(),
                        triggered_at_ts: chrono::Utc::now().timestamp_millis(),
                    };
                    if tx.send(event).await.is_err() {
                        break; // receiver dropped
                    }
                }
            }
        }
        Ok(())
    }
}

// ── EventBus ─────────────────────────────────────────────────────────

/// Collects events from sources and dispatches them to the workflow runner.
pub struct EventBus {
    sources: Vec<Arc<dyn EventSource>>,
    handles: Vec<JoinHandle<()>>,
    shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            sources: Vec::new(),
            handles: Vec::new(),
            shutdown_tx: None,
        }
    }

    pub fn add_source(&mut self, source: Arc<dyn EventSource>) {
        self.sources.push(source);
    }

    /// Convenience: add a timer source for a Rhai workflow.
    pub fn add_timer(
        &mut self,
        name: impl Into<String>,
        workflow_name: impl Into<String>,
        interval_secs: u64,
    ) {
        self.add_source(Arc::new(TimerEventSource::new(
            name,
            workflow_name,
            interval_secs,
        )));
    }

    /// Start all sources. Events are dispatched to `runner`. Returns immediately;
    /// sources run in background tasks until `shutdown()` is called.
    pub fn start(&mut self, runner: Arc<WorkflowRunner>) {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        self.shutdown_tx = Some(shutdown_tx);

        let (event_tx, mut event_rx) = mpsc::channel::<WorkflowEvent>(32);

        // Start each source in its own task.
        for source in &self.sources {
            let source = source.clone();
            let tx = event_tx.clone();
            let rx = shutdown_rx.clone();
            let handle = tokio::spawn(async move {
                if let Err(e) = source.run(tx, rx).await {
                    tracing::warn!("[event_bus] source '{}' error: {e}", source.name());
                }
            });
            self.handles.push(handle);
        }
        drop(event_tx);

        // Event dispatcher task.
        let runner_clone = runner.clone();
        let mut shutdown_for_dispatcher = shutdown_rx.clone();
        let dispatcher = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_for_dispatcher.changed() => {
                        if *shutdown_for_dispatcher.borrow() {
                            break;
                        }
                    }
                    Some(event) = event_rx.recv() => {
                        let name = event.workflow_name.clone();
                        tracing::info!(
                            "[event_bus] '{}' triggered workflow '{}'",
                            event.source, name
                        );
                        let runner = runner_clone.clone();
                        tokio::spawn(async move {
                            match runner.run_rhai(&name).await {
                                Ok(_output) => tracing::info!(
                                    "[event_bus] workflow '{}' completed", name
                                ),
                                Err(e) => tracing::warn!(
                                    "[event_bus] workflow '{}' failed: {e}", name
                                ),
                            }
                        });
                    }
                    else => break,
                }
            }
        });
        self.handles.push(dispatcher);
    }

    /// Signal all sources to stop and wait for them to finish.
    pub async fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        for handle in self.handles.drain(..) {
            let _ = handle.await;
        }
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

// ── Auto-discovery from Rhai script headers ───────────────────────────

/// Parse a `// @schedule N` annotation from a Rhai script's leading comments.
/// Returns the interval in seconds if found.
pub fn parse_schedule_annotation(script_content: &str) -> Option<u64> {
    for line in script_content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("//") {
            let rest = rest.trim();
            if let Some(interval_str) = rest.strip_prefix("@schedule") {
                let interval_str = interval_str.trim();
                return interval_str.parse::<u64>().ok();
            }
        }
        if !trimmed.starts_with("//") && !trimmed.is_empty() {
            break; // stop at first non-comment line
        }
    }
    None
}

/// Build timer sources from Rhai scripts that have `// @schedule N` headers.
pub fn auto_discover_timers(
    scripts: &[RhaiScriptInfo],
    bus: &mut EventBus,
) -> HashMap<String, u64> {
    let mut discovered = HashMap::new();
    for script in scripts {
        if let Ok(content) = std::fs::read_to_string(&script.path) {
            if let Some(interval) = parse_schedule_annotation(&content) {
                bus.add_timer(
                    format!("schedule:{}", script.name),
                    script.name.clone(),
                    interval,
                );
                discovered.insert(script.name.clone(), interval);
            }
        }
    }
    discovered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_schedule_annotation() {
        let script = "// @schedule 300\n// some comment\nlet x = 1;";
        assert_eq!(parse_schedule_annotation(script), Some(300));
    }

    #[test]
    fn no_annotation_returns_none() {
        let script = "// just a comment\nlet x = 1;";
        assert_eq!(parse_schedule_annotation(script), None);
    }

    #[test]
    fn annotation_after_code_not_found() {
        let script = "let x = 1;\n// @schedule 60";
        assert_eq!(parse_schedule_annotation(script), None);
    }
}
