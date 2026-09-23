//! Pluggable, releasable log sinks for the MiuMiu runtime.
//!
//! The global `tracing` subscriber is installed exactly once in
//! `src/main.rs` and is intentionally **not** owned by this crate — swapping
//! the global subscriber at runtime is unsound. Instead, `plugin-log` owns a
//! registry of [`LogSink`]s that downstream features (TUI panels, HTTP
//! streaming logs, on-disk ring buffers, etc.) can attach to and detach from
//! at runtime.
//!
//! Wiring note (Phase 5): this crate ships the trait, the registry, and the
//! nucleus [`LogPlugin`] that installs the registry. The actual bridging
//! between `tracing` spans/events and [`LogSink::write`] lands in a later
//! phase once the TUI log view moves off `tracing_subscriber`'s default
//! writer. For now the registry is empty and inert; installing the plugin
//! has no observable effect on behavior.

use std::sync::{Arc, RwLock};

use nucleus_core::{Context, Plugin, ServiceKey};

/// Service key under which the shared [`LogRouter`] is registered.
pub const LOGS: ServiceKey<LogRouter> = ServiceKey::new("miumiu/logs");

/// A single, pluggable log consumer.
///
/// Implementations must be cheap to call from the tracing dispatcher — do
/// blocking I/O on the calling thread. Sinks that need to do I/O should
/// spawn their own worker and forward records over an unbounded channel.
pub trait LogSink: Send + Sync + 'static {
    /// Human-readable sink name (for diagnostics / unsubscription).
    fn name(&self) -> &str;

    /// Deliver a single formatted log line to this sink.
    fn write(&self, line: &str);
}

/// In-memory registry of active [`LogSink`]s.
///
/// Sinks are added / removed at runtime through [`LogRouter::attach`] /
/// [`LogRouter::detach`]. The router itself does **not** install itself as a
/// `tracing::Layer` yet; that wiring is a later phase.
#[derive(Default)]
pub struct LogRouter {
    sinks: RwLock<Vec<Arc<dyn LogSink>>>,
}

impl LogRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new sink. Returns the same `Arc` back so the caller can
    /// hold it for [`LogRouter::detach`].
    pub fn attach(&self, sink: Arc<dyn LogSink>) -> Arc<dyn LogSink> {
        let mut guard = self.sinks.write().expect("log router poisoned");
        guard.push(Arc::clone(&sink));
        sink
    }

    /// Remove a previously-attached sink by identity (`Arc::ptr_eq`).
    pub fn detach(&self, sink: &Arc<dyn LogSink>) {
        let mut guard = self.sinks.write().expect("log router poisoned");
        guard.retain(|existing| !Arc::ptr_eq(existing, sink));
    }

    /// Number of currently-attached sinks.
    pub fn len(&self) -> usize {
        self.sinks.read().expect("log router poisoned").len()
    }

    /// Whether the router has no sinks attached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Nucleus plugin that installs a fresh, empty [`LogRouter`] under [`LOGS`].
pub struct LogPlugin;

#[async_trait::async_trait]
impl Plugin for LogPlugin {
    fn name(&self) -> &str {
        "miumiu.logs"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(LOGS, Arc::new(LogRouter::new())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingSink {
        writes: AtomicUsize,
    }

    impl LogSink for CountingSink {
        fn name(&self) -> &str {
            "counting"
        }

        fn write(&self, _line: &str) {
            self.writes.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn attach_and_detach_updates_len() {
        let router = LogRouter::new();
        assert!(router.is_empty());

        let sink: Arc<dyn LogSink> = Arc::new(CountingSink::default());
        router.attach(Arc::clone(&sink));
        assert_eq!(router.len(), 1);

        router.detach(&sink);
        assert_eq!(router.len(), 0);
    }
}
