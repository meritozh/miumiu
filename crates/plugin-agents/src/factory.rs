use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use miumiu_contracts::llm::AgentRunBudget;
use miumiu_core::{FeatureScopeId, FeatureSnapshot};
use plugin_llm::LlmRouter;
use plugin_llm::ShadowIterationSink;
use plugin_prompts::{PromptRequest, PromptRuntime};
use plugin_tools::ToolRegistry;

use crate::core::Agent;
use crate::types::AgentConfig;

/// A late-binding [`ShadowIterationSink`] cell.
///
/// The nucleus mount order is not a contract: the shadow sink service may be
/// mounted *after* the agents plugin has already applied. Rather than resolving
/// the sink once at apply time (which would silently lose every dispatch until
/// a rebuild), the factory hands agents a clone of this shared cell. When the
/// sink registers later, [`LateBoundShadowSink::attach_sink`] fills the cell and
/// the very next dispatch records through it. Until then, calls degrade to a safe
/// no-op (the production request is never altered).
///
/// Identity handling: the late-binding watcher re-resolves `SHADOW_SINK` every
/// poll. [`attach_sink`][Self::attach_sink] compares the freshly resolved `Arc`
/// against the currently bound one with [`Arc::ptr_eq`] — so a *re-registered*
/// sink (A -> B, with no observed `None` in between) replaces the old one
/// instead of silently keeping it. [`terminate`][Self::terminate] marks the
/// cell permanently inert when the agents fiber unloads: even if an external
/// `Arc` to this cell survives, later `record_iteration` calls are no-ops and a
/// stale watcher poll cannot resurrect a dead sink.
pub struct LateBoundShadowSink {
    inner: RwLock<LateBoundInner>,
}

#[derive(Default)]
struct LateBoundInner {
    current: Option<Arc<dyn ShadowIterationSink>>,
    /// Permanently inert once the owning agents fiber unloaded.
    terminated: bool,
}

impl LateBoundShadowSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(LateBoundInner::default()),
        })
    }

    /// Unconditionally bind the concrete sink. Used only at construction when
    /// a sink is already present at apply time. For the watcher's live
    /// reconciliation path use [`attach_sink`][Self::attach_sink], which is
    /// identity-aware and respects termination.
    pub fn bind(&self, sink: Arc<dyn ShadowIterationSink>) {
        let mut guard = self.inner.write().unwrap();
        guard.current = Some(sink);
    }

    /// Identity-aware bind/replace. If the freshly resolved sink is the same
    /// allocation as the one already bound (`Arc::ptr_eq`) this is a no-op; if
    /// it differs (service re-registered as a new instance) the old sink is
    /// replaced. A terminated cell ignores every attach, so a late watcher poll
    /// after the agents fiber has gone cannot revive it.
    pub fn attach_sink(&self, sink: Arc<dyn ShadowIterationSink>) {
        let mut guard = self.inner.write().unwrap();
        if guard.terminated {
            return;
        }
        let same = guard
            .current
            .as_ref()
            .map(|existing| Arc::ptr_eq(existing, &sink))
            .unwrap_or(false);
        if same {
            return;
        }
        guard.current = Some(sink);
    }

    pub fn is_bound(&self) -> bool {
        let guard = self.inner.read().unwrap();
        guard.current.is_some() && !guard.terminated
    }

    /// Clear the cell: already-built agents stop holding a sink that has been
    /// unloaded. Safe to call when already empty; a terminated cell stays
    /// terminated.
    pub fn detach(&self) {
        let mut guard = self.inner.write().unwrap();
        if guard.terminated {
            return;
        }
        guard.current = None;
    }

    /// Permanently mark this cell inert and drop the bound sink. Invoked from
    /// the agents fiber's unload effect. After this, `attach_sink`/`detach` are
    /// ignored and `record_iteration` is always a no-op, even when an external
    /// `Arc` to the cell outlives the fiber.
    pub fn terminate(&self) {
        let mut guard = self.inner.write().unwrap();
        guard.terminated = true;
        guard.current = None;
    }

    /// Test-only: true iff the currently bound sink is this exact allocation
    /// (identity check via [`Arc::ptr_eq`]). Lets lifecycle tests wait for a
    /// service *re-registration* (A -> B) rather than merely for "bound".
    #[cfg(test)]
    pub(crate) fn current_ptr_is(&self, other: &Arc<dyn ShadowIterationSink>) -> bool {
        let guard = self.inner.read().unwrap();
        guard
            .current
            .as_ref()
            .map(|c| Arc::ptr_eq(c, other))
            .unwrap_or(false)
    }
}

impl ShadowIterationSink for LateBoundShadowSink {
    fn record_iteration(
        &self,
        record: miumiu_storage_contracts::ShadowIterationRecord,
    ) -> anyhow::Result<()> {
        let guard = self.inner.read().unwrap();
        if guard.terminated {
            return Ok(());
        }
        match &guard.current {
            Some(sink) => sink.record_iteration(record),
            None => Ok(()),
        }
    }

    fn observe_metric(&self, name: &str, value: f64, labels: &[(String, String)]) {
        let guard = self.inner.read().unwrap();
        if guard.terminated {
            return;
        }
        if let Some(sink) = &guard.current {
            sink.observe_metric(name, value, labels);
        }
    }
}

/// Creates isolated agents against one immutable feature profile.
pub struct AgentFactory {
    router: Arc<LlmRouter>,
    tools: Arc<ToolRegistry>,
    prompts: Arc<PromptRuntime>,
    default_features: Arc<FeatureSnapshot>,
    run_budget: AgentRunBudget,
    next_scope: AtomicU64,
    /// Late-bound production shadow side-channel cell. `Some` whenever the
    /// shadow planner is enabled (even if the concrete sink has not arrived
    /// yet). `None` only when shadow recording is fully disabled.
    shadow_sink: Option<Arc<LateBoundShadowSink>>,
    shadow_planner_enabled: bool,
}

impl AgentFactory {
    pub fn new(
        router: Arc<LlmRouter>,
        tools: Arc<ToolRegistry>,
        prompts: Arc<PromptRuntime>,
        default_features: Arc<FeatureSnapshot>,
        run_budget: AgentRunBudget,
    ) -> Self {
        Self {
            router,
            tools,
            prompts,
            default_features,
            run_budget,
            next_scope: AtomicU64::new(1),
            shadow_sink: None,
            shadow_planner_enabled: false,
        }
    }

    /// Attach the production shadow side-channel. Called once by
    /// `AgentRuntimePlugin` after it looks up the bundle's shadow service.
    ///
    /// A late-binding cell is ALWAYS created (even when no concrete sink is
    /// mounted yet and regardless of the planner toggle): base telemetry
    /// (usage / ttft / latency / terminal status) is recorded on EVERY dispatch
    /// the moment a sink binds. The planner toggle only gates the optional
    /// candidate projection (decided later in `capture_pending_shadow`), never
    /// the sink wiring itself. If a concrete sink is already available it is
    /// bound immediately.
    pub fn with_shadow(
        mut self,
        sink: Option<Arc<dyn ShadowIterationSink>>,
        planner_enabled: bool,
    ) -> Self {
        self.shadow_planner_enabled = planner_enabled;
        let cell = LateBoundShadowSink::new();
        if let Some(s) = sink {
            cell.bind(s);
        }
        self.shadow_sink = Some(cell);
        self
    }

    /// Late-binding entry: wire a concrete sink that registered *after* this
    /// factory was built. Already-built agents pick it up on the next dispatch.
    pub fn attach_sink(&self, sink: Arc<dyn ShadowIterationSink>) {
        if let Some(cell) = &self.shadow_sink {
            cell.attach_sink(sink);
        }
    }

    /// Late-binding teardown entry: clear the cell when the concrete sink
    /// unregistered. Already-built agents fall back to the safe no-op until a
    /// new sink binds.
    pub fn detach_sink(&self) {
        if let Some(cell) = &self.shadow_sink {
            cell.detach();
        }
    }

    /// Access to the late-binding cell (if shadow recording is wired at all).
    /// Used by the agents plugin to arm the late-bind watcher and by tests to
    /// assert bind/detach transitions through the exact cell production agents use.
    pub(crate) fn shadow_cell(&self) -> Option<Arc<LateBoundShadowSink>> {
        self.shadow_sink.clone()
    }

    pub fn build(&self, session_id: &str) -> Agent {
        self.build_with_profile(session_id, self.default_features.clone())
    }

    pub fn build_with_profile(
        &self,
        session_id: &str,
        feature_snapshot: Arc<FeatureSnapshot>,
    ) -> Agent {
        let feature_scope = FeatureScopeId::new(self.next_scope.fetch_add(1, Ordering::Relaxed));
        let prompt = self.prompts.render(
            feature_scope,
            &feature_snapshot,
            &PromptRequest {
                session_id: session_id.to_string(),
            },
        );
        Agent::new(
            self.router.clone(),
            self.tools.clone(),
            AgentConfig {
                system_prompt: prompt.system,
                run_budget: self.run_budget.clone(),
                max_context_tokens: None,
                feature_scope,
                feature_snapshot,
                shadow_sink: self
                    .shadow_sink
                    .clone()
                    .map(|cell| cell as Arc<dyn ShadowIterationSink>),
                shadow_planner_enabled: self.shadow_planner_enabled,
            },
        )
    }

    pub fn default_features(&self) -> &Arc<FeatureSnapshot> {
        &self.default_features
    }

    pub fn prompts(&self) -> &Arc<PromptRuntime> {
        &self.prompts
    }

    /// Test-visible shadow side-channel state. Returns
    /// `(planner_enabled, sink_present)` so the plugin apply logic can be
    /// asserted (e.g. shadow force-disabled when no sink is mounted).
    #[cfg(test)]
    pub(crate) fn shadow_state(&self) -> (bool, bool) {
        (
            self.shadow_planner_enabled,
            self.shadow_sink
                .as_ref()
                .map(|c| c.is_bound())
                .unwrap_or(false),
        )
    }
}
