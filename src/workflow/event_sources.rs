//! Event sources that can trigger Rhai workflows.
//!
//! `EventBus` collects scheduled Rhai workflow triggers and dispatches them
//! to [`WorkflowRunner::run_rhai`].

use std::collections::HashMap;
use std::time::Duration;

use tokio::task::JoinHandle;

use crate::workflow::rhai_runtime::RhaiScriptInfo;
use crate::workflow::WorkflowRunner;

/// Triggers registered Rhai workflows on scheduled intervals.
pub struct EventBus {
    timers: Vec<(String, String, Duration)>,
    handles: Vec<JoinHandle<()>>,
    shutdown_tx: Option<tokio::sync::watch::Sender<bool>>,
}

impl EventBus {
    pub fn new() -> Self {
        Self {
            timers: Vec::new(),
            handles: Vec::new(),
            shutdown_tx: None,
        }
    }

    pub fn add_timer(
        &mut self,
        name: impl Into<String>,
        workflow_name: impl Into<String>,
        interval_secs: u64,
    ) {
        self.timers
            .push((name.into(), workflow_name.into(), Duration::from_secs(interval_secs)));
    }

    /// Start all scheduled timer loops, dispatching triggered scripts to `runner`.
    pub fn start(&mut self, runner: std::sync::Arc<WorkflowRunner>) {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        self.shutdown_tx = Some(shutdown_tx);

        for (source_name, workflow_name, interval) in &self.timers {
            let source_name = source_name.clone();
            let workflow_name = workflow_name.clone();
            let interval = *interval;
            let runner = runner.clone();
            let mut shutdown = shutdown_rx.clone();

            self.handles.push(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.tick().await; // skip the immediate first tick
                loop {
                    tokio::select! {
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                tracing::info!("[event_source:{source_name}] shutting down");
                                break;
                            }
                        }
                        _ = ticker.tick() => {
                            tracing::info!("[event_bus] '{source_name}' triggered workflow '{workflow_name}'");
                            let runner = runner.clone();
                            let name = workflow_name.clone();
                            tokio::spawn(async move {
                                match runner.run_rhai(&name).await {
                                    Ok(_) => tracing::info!("[event_bus] workflow '{name}' completed"),
                                    Err(e) => tracing::warn!("[event_bus] workflow '{name}' failed: {e}"),
                                }
                            });
                        }
                    }
                }
            }));
        }
    }

    /// Signal all timers to stop and wait for them to finish.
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

/// Parse a `// @schedule N` annotation from a Rhai script's leading comments.
/// Returns the interval in seconds if found.
pub fn parse_schedule_annotation(script_content: &str) -> Option<u64> {
    for line in script_content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("//") {
            let rest = rest.trim();
            if let Some(interval_str) = rest.strip_prefix("@schedule") {
                return interval_str.trim().parse::<u64>().ok();
            }
        }
        if !trimmed.starts_with("//") && !trimmed.is_empty() {
            break;
        }
    }
    None
}

/// Discover timer triggers from Rhai scripts that have `// @schedule N` headers.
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
