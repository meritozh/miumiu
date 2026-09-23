//! Agent layer (Phase 4).
//!
//! Owns the model/tool-loop [`Agent`] wrapper, the [`AgentFactory`] that builds
//! feature-scoped agents against one immutable feature profile, and the
//! [`SubAgentRegistry`] for child agents spawned via the agents-as-tools
//! surface. Depends on plugin-llm (router + loop), plugin-tools (registry +
//! rig bridge), plugin-prompts (composable system prompt), plugin-runs
//! (run context), and plugin-context (durable turn handle).

pub mod core;
pub mod factory;
pub mod subagent;
pub mod types;

pub use core::{Agent, AgentHistorySnapshot, AgentTurn};
pub use factory::AgentFactory;
pub use subagent::{SubAgentEvent, SubAgentHandle, SubAgentInfo, SubAgentRegistry, SubAgentStatus};
pub use types::AgentConfig;

use nucleus_core::ServiceKey;

/// ServiceKey for the [`SubAgentRegistry`] singleton.
pub const SUBAGENTS: ServiceKey<SubAgentRegistry> = ServiceKey::new("miumiu/subagents");
/// ServiceKey for the [`AgentFactory`] singleton.
pub const AGENTS: ServiceKey<AgentFactory> = ServiceKey::new("miumiu/agents");

// Convenience re-exports so consumers that previously referenced
// `crate::agent::types::*` resolve from this crate.
pub use miumiu_contracts::llm::{AgentEvent, AgentRunBudget, AgentTool, TokenUsage};

// ---------------------------------------------------------------------------
// Nucleus plugins (migrated from root `src/composition/plugins.rs` in Phase 7c).
// ---------------------------------------------------------------------------

use std::sync::Arc;
use std::sync::OnceLock;

use nucleus_core::{Context, Error, Plugin};

fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
    Error::ApplyFailed(plugin.to_string(), error.to_string())
}

/// Spawn a scoped watcher that binds/replaces/detaches the late-arriving
/// `SHADOW_SINK` onto the shared late-binding cell. The watcher is owned by
/// this fiber: its task handle is aborted via an effect when the fiber unloads,
/// and the cell is then permanently `terminate()`d, so no detached task or
/// surviving external `Arc` outlives the agents plugin.
///
/// This is the production late-binding wiring (nucleus has no service-arrival
/// push notification for an *Active* fiber, so the scoped poll is the explicit,
/// non-central replacement for the old force-disable behaviour).
///
/// The watcher runs unconditionally (whether or not the sink was already bound
/// at apply time) and reconciles identity every poll: a freshly resolved sink
/// that differs from the currently bound `Arc` replaces it (service A -> B
/// re-registration, no observed `None`), and a vanished sink detaches the cell.
#[cfg(not(target_arch = "wasm32"))]
fn arm_shadow_sink_watcher(ctx: &Context, cell: Arc<crate::factory::LateBoundShadowSink>) {
    let watch_ctx = ctx.clone();
    let watcher_cell = cell.clone();
    let handle = ctx.host.runtime().spawn(async move {
        // Short, bounded poll. The sink normally arrives at boot; 25ms is
        // negligible and keeps the unbind/rebind path responsive.
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(25));
        loop {
            interval.tick().await;
            match watch_ctx.try_service_key(plugin_llm::SHADOW_SINK) {
                Some(sink) => {
                    // Identity-aware: same allocation is a no-op, a new
                    // allocation replaces the old sink, a terminated cell
                    // ignores us (agents fiber already gone).
                    watcher_cell.attach_sink(sink);
                }
                None => {
                    watcher_cell.detach();
                }
            }
        }
    });
    let abort = handle.abort_handle();
    let cell_for_teardown = cell.clone();
    ctx.effect_fn(move || {
        // Tear down in two steps: cancel the polling task, then permanently
        // inert the cell. The terminate is what prevents a surviving external
        // `Arc` (or a stale in-flight poll) from resurrecting a dead sink after
        // the agents fiber has unloaded.
        abort.abort();
        cell_for_teardown.terminate();
        async {}
    });
}

/// Nucleus plugin publishing a fresh [`SubAgentRegistry`] under [`SUBAGENTS`].
pub struct SubagentRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for SubagentRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.subagents"
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        ctx.provide_key(SUBAGENTS, Arc::new(SubAgentRegistry::new()))
            .await
    }
}

/// Nucleus plugin building the [`AgentFactory`] from config, router, tools and
/// prompts, publishing it under [`AGENTS`].
pub struct AgentRuntimePlugin;

#[async_trait::async_trait]
impl Plugin for AgentRuntimePlugin {
    fn name(&self) -> &str {
        "miumiu.agents"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| {
            vec![
                plugin_config::CONFIG.name().to_string(),
                plugin_llm::LLM_ROUTER.name().to_string(),
                plugin_tools::TOOLS.name().to_string(),
                plugin_prompts::PROMPTS.name().to_string(),
            ]
        })
    }

    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(plugin_config::CONFIG)?;
        let router = ctx.service_key(plugin_llm::LLM_ROUTER)?;
        let tools = ctx.service_key(plugin_tools::TOOLS)?;
        let prompts = ctx.service_key(plugin_prompts::PROMPTS)?;
        // The shadow side-channel is OPTIONAL but LATE-BINDING: the bundle may
        // mount `SHADOW_SINK` after this plugin. We look it up non-fatally and
        // NEVER silently flip the user's `shadow_planner_enabled` to false just
        // because the sink has not arrived yet.
        let shadow_sink = ctx.try_service_key(plugin_llm::SHADOW_SINK);
        let shadow_planner_enabled = config.shadow_planner_enabled;
        let features = Arc::new(
            config
                .agents
                .default_snapshot()
                .map_err(|error| apply_error(self.name(), error))?,
        );
        let factory = Arc::new(
            AgentFactory::new(
                router,
                tools,
                prompts,
                features,
                config.agents.run_budget.to_runtime(),
            )
            .with_shadow(shadow_sink, shadow_planner_enabled),
        );

        // Late-binding: whenever a base-telemetry cell exists (which is now
        // always, regardless of the planner toggle), arm a scoped watcher that
        // reconciles the concrete sink. It attaches a sink that arrives after
        // apply, replaces it when the service re-registers under a new
        // instance, and detaches it again when it unloads. This never blocks
        // startup and never leaves the user's toggle silently false. A missing
        // sink is a degraded-but-operational state, logged loudly. The planner
        // toggle only gates candidate projection downstream in the agent loop.
        if let Some(cell) = factory.shadow_cell() {
            tracing::warn!(
                "shadow late-binding watcher armed for agents factory                          (reconciles SHADOW_SINK arrival / replacement / removal; no startup block)"
            );
            arm_shadow_sink_watcher(&ctx, cell);
        }

        ctx.provide_key(AGENTS, factory).await
    }
}

#[cfg(test)]
mod shadow_disable_regression {
    //! P1-2 regression: when `shadow_planner_enabled=true` but the
    //! `SHADOW_SINK` service is not mounted, `AgentRuntimePlugin::apply` must
    //! not silently leave shadow "on" with no sink. It logs and force-disables
    //! shadow so the disabled state is observable.

    use super::*;
    use nucleus_core::App;
    use std::collections::HashMap;
    use std::sync::Arc;

    use miumiu_contracts::features::standard_profile;
    use miumiu_contracts::llm::{LlmConfig, MemoryInferenceConfig};
    use plugin_config::{AgentProfilesConfig, AppConfig, DaemonConfig};
    use plugin_llm::{LlmAdapterRegistry, LlmRouter, Registry, ShadowIterationSink};
    use plugin_prompts::PromptRuntime;
    use plugin_tools::ToolRegistry;

    fn llm_config() -> LlmConfig {
        LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::new(),
            enabled_providers: None,
            disabled_providers: Vec::new(),
            memory_inference: MemoryInferenceConfig::default(),
        }
    }

    fn config_with_shadow(enabled: bool) -> AppConfig {
        AppConfig {
            llm: llm_config(),
            agents: AgentProfilesConfig::from_profile(standard_profile()),
            workspace_root: None,
            mcp: Default::default(),
            skills: Default::default(),
            plugins: Default::default(),
            workflows: Default::default(),
            standing_orders: Vec::new(),
            daemon: DaemonConfig {
                auth_token: None,
                port: 0,
                max_sessions: 0,
                session_idle_timeout_secs: 0,
                session_cleanup_interval_secs: 0,
            },
            shadow_planner_enabled: enabled,
        }
    }

    /// Mount the four required services on a fresh app's root context. The
    /// caller decides whether to additionally mount `SHADOW_SINK`.
    async fn mount_required(app: &App, config: AppConfig) {
        let ctx = app.context();
        let registry = Arc::new(Registry::build(vec![], &config.llm).expect("registry builds"));
        let router = Arc::new(LlmRouter::with_adapters(
            registry,
            Arc::new(LlmAdapterRegistry::new()),
        ));
        ctx.provide_key(plugin_config::CONFIG, Arc::new(config))
            .await
            .expect("provide config");
        ctx.provide_key(plugin_llm::LLM_ROUTER, router)
            .await
            .expect("provide router");
        ctx.provide_key(plugin_tools::TOOLS, Arc::new(ToolRegistry::new()))
            .await
            .expect("provide tools");
        ctx.provide_key(plugin_prompts::PROMPTS, Arc::new(PromptRuntime::new()))
            .await
            .expect("provide prompts");
    }

    struct NoopShadowSink;
    impl ShadowIterationSink for NoopShadowSink {
        fn record_iteration(
            &self,
            _record: miumiu_storage_contracts::ShadowIterationRecord,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn shadow_enabled_without_sink_is_late_bound_not_force_disabled() {
        let app = App::new();
        mount_required(&app, config_with_shadow(true)).await;
        // Deliberately do NOT mount SHADOW_SINK yet.

        // apply must not panic and must not fail.
        AgentRuntimePlugin
            .apply(app.context())
            .await
            .expect("apply must succeed even when SHADOW_SINK is absent");

        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        let (enabled, sink_present) = factory.shadow_state();
        // New contract: the user's toggle is NOT silently flipped to false.
        // The factory carries an empty late-binding cell; the scoped watcher
        // attaches the sink the moment it registers (proven in the lifecycle
        // integration test below).
        assert!(
            enabled,
            "shadow_planner_enabled must STAY true when the sink is late (never force-disabled)"
        );
        assert!(
            !sink_present,
            "no sink mounted yet, so the cell must be unbound"
        );
    }

    #[tokio::test]
    async fn shadow_enabled_with_sink_stays_enabled() {
        let app = App::new();
        mount_required(&app, config_with_shadow(true)).await;
        // Mount the sink the previous test deliberately omits.
        app.context()
            .provide_key(
                plugin_llm::SHADOW_SINK,
                Arc::new(NoopShadowSink) as Arc<dyn ShadowIterationSink>,
            )
            .await
            .expect("provide sink");

        AgentRuntimePlugin
            .apply(app.context())
            .await
            .expect("apply");

        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        let (enabled, sink_present) = factory.shadow_state();
        assert!(enabled, "shadow should stay enabled when a sink is mounted");
        assert!(sink_present);
    }

    #[tokio::test]
    async fn shadow_disabled_without_sink_stays_disabled() {
        let app = App::new();
        mount_required(&app, config_with_shadow(false)).await;

        AgentRuntimePlugin
            .apply(app.context())
            .await
            .expect("apply");

        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        let (enabled, sink_present) = factory.shadow_state();
        assert!(!enabled);
        assert!(!sink_present);
    }

    use std::sync::Mutex;

    /// A sink that records how many iterations landed on it.
    #[derive(Default)]
    struct RecordingSink {
        calls: Mutex<Vec<()>>,
    }
    impl ShadowIterationSink for RecordingSink {
        fn record_iteration(
            &self,
            _record: miumiu_storage_contracts::ShadowIterationRecord,
        ) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push(());
            Ok(())
        }
    }

    /// Item 5.3 late-binding: a shadow sink that mounts *after* the factory is
    /// built must still start recording. Until it binds, calls degrade to a safe
    /// no-op (never altering the production request).
    #[test]
    fn late_bound_sink_records_only_after_bind() {
        use crate::factory::LateBoundShadowSink;
        let cell = LateBoundShadowSink::new();
        assert!(!cell.is_bound());

        // Before binding: a record is a safe no-op (does not panic).
        use miumiu_contracts::llm::{CacheStatus, UsageSource};
        use miumiu_storage_contracts::{IterationStatus, PrefixStability};
        let rec = miumiu_storage_contracts::ShadowIterationRecord {
            run_id: "r".into(),
            iteration: 0,
            segment_digests: Vec::new(),
            token_estimate_production: 0,
            token_estimate_shadow: None,
            token_delta: None,
            token_source: UsageSource::Heuristic,
            stable_prefix_digest: [0u8; 32],
            prefix_stable: PrefixStability::Unavailable,
            candidate_prefix: PrefixStability::Unavailable,
            compact_delta: 0,
            wc_revision: 0,
            wc_watermark: String::new(),
            memory_query_digest: None,
            memory_content_digest: None,
            cache_status: CacheStatus::NotReported,
            recorded_at_ms: 0,
            model_usage: None,
            ttft_ms: None,
            total_latency_ms: None,
            status: IterationStatus::Success,
        };
        cell.record_iteration(rec.clone()).unwrap();

        // Bind the real sink late; subsequent calls flow through it.
        let real = Arc::new(RecordingSink::default());
        cell.bind(real.clone());
        assert!(cell.is_bound());
        cell.record_iteration(rec).unwrap();

        let calls = real.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "exactly one record landed after late bind");
    }

    // ------------------------------------------------------------------
    // Blocker 3 production wiring: late-binding lifecycle.
    //
    // Mount the agents plugin (shadow ENABLED) BEFORE the sink exists, mount the
    // sink later, run a durable shadow record, unload the sink (no old reference
    // retained), then re-mount it and confirm recording resumes. This exercises
    // the real `arm_shadow_sink_watcher` path in `AgentRuntimePlugin::apply` --
    // not a hand-built cell.bind() unit test.
    // ------------------------------------------------------------------

    use nucleus_core::{MountSpec, StaticSource};
    use plugin_runs::RunEngine;

    /// Minimal in-memory RunStore lease that only persists shadow iterations.
    struct LifecycleLease {
        records: Mutex<Vec<miumiu_storage_contracts::ShadowIterationRecord>>,
    }
    impl Default for LifecycleLease {
        fn default() -> Self {
            Self {
                records: Mutex::new(Vec::new()),
            }
        }
    }
    #[async_trait::async_trait]
    impl miumiu_storage_contracts::RunStoreLease for LifecycleLease {
        fn put_run(&self, _: &miumiu_storage_contracts::RunRecord) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn get_run(&self, _: &str) -> anyhow::Result<Option<miumiu_storage_contracts::RunRecord>> {
            anyhow::bail!("unused")
        }
        fn scan_runs(&self) -> anyhow::Result<Vec<miumiu_storage_contracts::RunRecord>> {
            anyhow::bail!("unused")
        }
        fn put_step(&self, _: &miumiu_storage_contracts::StepRecord) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn scan_steps(&self) -> anyhow::Result<Vec<miumiu_storage_contracts::StepRecord>> {
            anyhow::bail!("unused")
        }
        fn scan_steps_prefixed(
            &self,
            _: &str,
        ) -> anyhow::Result<Vec<miumiu_storage_contracts::StepRecord>> {
            anyhow::bail!("unused")
        }
        fn put_agent_progress(
            &self,
            _: &miumiu_storage_contracts::AgentProgressRecord,
        ) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        fn get_agent_progress(
            &self,
            _: &str,
        ) -> anyhow::Result<Option<miumiu_storage_contracts::AgentProgressRecord>> {
            anyhow::bail!("unused")
        }
        async fn start_chat_turn(&self, _: &str, _: &str) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        async fn finish_chat_turn(&self, _: &str, _: &str, _: Option<&str>) -> anyhow::Result<()> {
            anyhow::bail!("unused")
        }
        async fn interrupt_running_chat_turns(&self, _: &str) -> anyhow::Result<usize> {
            anyhow::bail!("unused")
        }
        async fn interrupt_running_conversation_turns(&self, _: &str) -> anyhow::Result<usize> {
            anyhow::bail!("unused")
        }
        fn put_shadow_iteration(
            &self,
            record: &miumiu_storage_contracts::ShadowIterationRecord,
        ) -> anyhow::Result<()> {
            self.records.lock().unwrap().push(record.clone());
            Ok(())
        }
        fn scan_shadow_iterations(
            &self,
            run_id: &str,
        ) -> anyhow::Result<Vec<miumiu_storage_contracts::ShadowIterationRecord>> {
            Ok(self
                .records
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.run_id == run_id)
                .cloned()
                .collect())
        }
    }

    /// A ShadowIterationSink that persists through the REAL RunEngine.
    struct RunBackedSink {
        runs: Arc<RunEngine>,
    }
    impl ShadowIterationSink for RunBackedSink {
        fn record_iteration(
            &self,
            record: miumiu_storage_contracts::ShadowIterationRecord,
        ) -> anyhow::Result<()> {
            self.runs.record_shadow_iteration(&record)
        }
    }

    /// Mountable plugin that publishes the RunBackedSink under SHADOW_SINK.
    struct SinkPlugin {
        runs: Arc<RunEngine>,
    }
    #[async_trait::async_trait]
    impl nucleus_core::Plugin for SinkPlugin {
        fn name(&self) -> &str {
            "test.late-sink"
        }
        async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
            ctx.provide_key(
                plugin_llm::SHADOW_SINK,
                Arc::new(RunBackedSink {
                    runs: self.runs.clone(),
                }) as Arc<dyn ShadowIterationSink>,
            )
            .await
        }
    }

    fn sample_lifecycle_record(run_id: &str) -> miumiu_storage_contracts::ShadowIterationRecord {
        use miumiu_contracts::llm::{CacheStatus, UsageSource};
        use miumiu_storage_contracts::{IterationStatus, PrefixStability};
        miumiu_storage_contracts::ShadowIterationRecord {
            run_id: run_id.into(),
            iteration: 0,
            segment_digests: Vec::new(),
            token_estimate_production: 0,
            token_estimate_shadow: None,
            token_delta: None,
            token_source: UsageSource::Heuristic,
            stable_prefix_digest: [0u8; 32],
            prefix_stable: PrefixStability::Unavailable,
            candidate_prefix: PrefixStability::Unavailable,
            compact_delta: 0,
            wc_revision: 0,
            wc_watermark: String::new(),
            memory_query_digest: None,
            memory_content_digest: None,
            cache_status: CacheStatus::NotReported,
            recorded_at_ms: 0,
            model_usage: None,
            ttft_ms: None,
            total_latency_ms: None,
            status: IterationStatus::Success,
        }
    }

    /// Poll until the factory's shadow cell reaches the desired bound state,
    /// bounded so a regression surfaces as a clean assertion, not a hang.
    async fn wait_bound(factory: &Arc<AgentFactory>, want: bool) {
        for _ in 0..200 {
            let (_, present) = factory.shadow_state();
            if present == want {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        let (_, present) = factory.shadow_state();
        assert_eq!(
            present, want,
            "shadow cell did not reach bound={want} within timeout"
        );
    }

    #[tokio::test]
    async fn late_bound_sink_full_lifecycle_bind_unbind_rebind() {
        let lease = Arc::new(LifecycleLease::default());
        let runs = Arc::new(RunEngine::new(lease.clone()));

        // Static source that hands out the RunBackedSink plugin.
        let runs_for_source = runs.clone();
        let source = StaticSource::new().register("late_sink", move |_cfg| {
            Ok(Arc::new(SinkPlugin {
                runs: runs_for_source.clone(),
            }) as Arc<dyn nucleus_core::Plugin>)
        });
        let app = App::new().with_static(source);

        // 1) Mount required services + agents (shadow ENABLED) WITHOUT the sink.
        mount_required(&app, config_with_shadow(true)).await;
        AgentRuntimePlugin
            .apply(app.context())
            .await
            .expect("agents apply with late sink");

        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        let (enabled, present) = factory.shadow_state();
        assert!(enabled, "user toggle stays true while sink is late");
        assert!(!present, "cell unbound before sink mounts");
        // Before binding, a record is a safe no-op (does not touch the store).
        let cell = factory.shadow_cell().expect("shadow cell wired");
        cell.record_iteration(sample_lifecycle_record("run-noop"))
            .unwrap();
        assert_eq!(
            lease.records.lock().unwrap().len(),
            0,
            "unbound record must not persist"
        );

        // 2) Mount the sink late; the scoped watcher must attach it.
        let handle = app
            .mount(MountSpec::new("late_sink"))
            .await
            .expect("mount sink");
        wait_bound(&factory, true).await;
        assert!(factory.shadow_state().1, "late sink bound by watcher");

        // 3) Drive one durable record through the exact cell production agents use.
        cell.record_iteration(sample_lifecycle_record("run-1"))
            .unwrap();
        assert_eq!(
            runs.list_shadow_iterations("run-1").unwrap().len(),
            1,
            "real RunStore received the late-bound record"
        );

        // 4) Unload the sink: the watcher detaches the cell (no old reference).
        handle.dispose().await.expect("dispose sink");
        wait_bound(&factory, false).await;
        assert!(!factory.shadow_state().1, "cell detached after sink unload");
        // While detached, a record is again a safe no-op.
        cell.record_iteration(sample_lifecycle_record("run-noop2"))
            .unwrap();
        assert_eq!(
            lease.records.lock().unwrap().len(),
            1,
            "detached record must not persist"
        );

        // 5) Re-mount the sink: recording resumes.
        let handle2 = app
            .mount(MountSpec::new("late_sink"))
            .await
            .expect("remount sink");
        wait_bound(&factory, true).await;
        cell.record_iteration(sample_lifecycle_record("run-2"))
            .unwrap();
        assert_eq!(
            runs.list_shadow_iterations("run-2").unwrap().len(),
            1,
            "recording resumed after sink re-mounted"
        );
        handle2.dispose().await.expect("dispose second sink");

        app.shutdown().await.expect("shutdown");
    }

    // ------------------------------------------------------------------
    // Late-binding lifecycle hardening: four branch-gap regressions (A-D).
    //
    // Every test below drives the REAL `AgentRuntimePlugin::apply()` path
    // through the nucleus fiber lifecycle (mount / dispose / remount) -- it
    // never hand-calls `cell.bind()` to fake a production wire-up.
    //
    // Lease type: ALL IN-MEMORY. The sinks are plain `CountingSink` behind an
    // `Arc<dyn ShadowIterationSink>` whose only state is a `Mutex<u64>` call
    // counter. There is no `RuntimeStore`, no tempdir, no disk I/O. (The
    // pre-existing `RunBackedSink`/`LifecycleLease` above remain in-memory
    // too.)
    // ------------------------------------------------------------------

    /// A sink that counts how many iterations landed on it. Purely in-memory.
    #[derive(Default)]
    struct CountingSink {
        calls: Mutex<u64>,
    }
    impl CountingSink {
        fn count(&self) -> u64 {
            *self.calls.lock().unwrap()
        }
    }
    impl ShadowIterationSink for CountingSink {
        fn record_iteration(
            &self,
            _record: miumiu_storage_contracts::ShadowIterationRecord,
        ) -> anyhow::Result<()> {
            *self.calls.lock().unwrap() += 1;
            Ok(())
        }
    }

    /// Mountable plugin that publishes one counting sink under SHADOW_SINK.
    struct CountingSinkPlugin {
        sink: Arc<CountingSink>,
    }
    #[async_trait::async_trait]
    impl nucleus_core::Plugin for CountingSinkPlugin {
        fn name(&self) -> &str {
            "test.counting-sink"
        }
        async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
            ctx.provide_key(
                plugin_llm::SHADOW_SINK,
                self.sink.clone() as Arc<dyn ShadowIterationSink>,
            )
            .await
        }
    }

    /// Poll a condition until it holds, bounded so a regression surfaces as a
    /// clean assertion rather than a hang.
    async fn wait_for<F>(mut cond: F, want: &str)
    where
        F: FnMut() -> bool,
    {
        for _ in 0..100 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(cond(), "condition never became true: {want}");
    }

    // ------------------------------------------------------------------
    // A. Initial sink already bound; after the sink unloads, already-built
    //    agents must STOP writing to the old sink.
    //
    // RED expectation (current code): `apply` only arms the watcher when the
    // cell is *unbound* (`!is_bound()`). Here the sink is mounted BEFORE
    // agents apply, so the cell starts bound and no watcher is armed. When
    // the sink fiber is disposed the cell still holds the old Arc, so a
    // further `record_iteration` keeps writing to the dead sink.
    // ------------------------------------------------------------------
    #[tokio::test]
    async fn lifecycle_a_initial_bound_then_sink_unload_stops_writing_old_sink() {
        let sink = Arc::new(CountingSink::default());

        // Source that hands out the counting-sink plugin under "sink_a".
        let sink_for_source = sink.clone();
        let source = StaticSource::new().register("sink_a", move |_cfg| {
            Ok(Arc::new(CountingSinkPlugin {
                sink: sink_for_source.clone(),
            }) as Arc<dyn nucleus_core::Plugin>)
        });
        let app = App::new().with_static(source);

        // 1) Required services + the sink is ALREADY mounted before agents.
        mount_required(&app, config_with_shadow(true)).await;
        let sink_handle = app
            .mount(MountSpec::new("sink_a"))
            .await
            .expect("mount sink A");

        // 2) Agents apply: cell starts bound to A (sink present up front).
        AgentRuntimePlugin
            .apply(app.context())
            .await
            .expect("agents apply with pre-bound sink");

        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        let (_, present) = factory.shadow_state();
        assert!(present, "cell must start bound to the pre-mounted sink");
        let cell = factory.shadow_cell().expect("shadow cell wired");

        // One record lands on A.
        cell.record_iteration(sample_lifecycle_record("a-1"))
            .unwrap();
        assert_eq!(sink.count(), 1, "record landed on A");

        // 3) Unload the sink fiber. The cell must stop writing to A.
        sink_handle.dispose().await.expect("dispose sink A");
        // Give the (now-mandatory) watcher a chance to observe the unbind.
        wait_bound(&factory, false).await;

        // 4) A further record must NOT touch the dead sink.
        cell.record_iteration(sample_lifecycle_record("a-2"))
            .unwrap();
        assert_eq!(
            sink.count(),
            1,
            "after sink unload, records must no longer land on the old sink"
        );

        app.shutdown().await.expect("shutdown");
    }

    // ------------------------------------------------------------------
    // B. planner=false, agents mounted first, sink arrives later: base
    //    telemetry must still pick up the late sink.
    //
    // RED expectation (current code): `with_shadow(None, false)` leaves the
    // factory's `shadow_sink` as `None` (the planner flag gates cell creation),
    // so `shadow_cell()` is `None` and no watcher is armed. When the sink
    // arrives later nothing binds it; base records never flow.
    // ------------------------------------------------------------------
    #[tokio::test]
    async fn lifecycle_b_planner_false_agents_first_then_sink_records() {
        let sink = Arc::new(CountingSink::default());
        let sink_for_source = sink.clone();
        let source = StaticSource::new().register("sink_b", move |_cfg| {
            Ok(Arc::new(CountingSinkPlugin {
                sink: sink_for_source.clone(),
            }) as Arc<dyn nucleus_core::Plugin>)
        });
        let app = App::new().with_static(source);

        // 1) planner=false, no sink yet.
        mount_required(&app, config_with_shadow(false)).await;
        AgentRuntimePlugin
            .apply(app.context())
            .await
            .expect("agents apply, planner off, sink absent");

        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        // Base telemetry cell must exist regardless of the planner toggle.
        let cell = factory
            .shadow_cell()
            .expect("base telemetry cell must exist even when planner=false");
        let (enabled, present) = factory.shadow_state();
        assert!(!enabled, "planner toggle stays false");
        assert!(!present, "no sink mounted yet");

        // 2) Sink arrives late.
        let sink_handle = app
            .mount(MountSpec::new("sink_b"))
            .await
            .expect("mount sink B late");
        wait_bound(&factory, true).await;

        // 3) Base record now flows through the late-bound sink.
        cell.record_iteration(sample_lifecycle_record("b-1"))
            .unwrap();
        assert_eq!(
            sink.count(),
            1,
            "late sink must receive base records even with planner=false"
        );

        sink_handle.dispose().await.expect("dispose sink B");
        app.shutdown().await.expect("shutdown");
    }

    // ------------------------------------------------------------------
    // C. Sink A -> sink B replaced without ever observing None: subsequent
    //    records must land on B, never on A.
    //
    // RED expectation (current code): the watcher tracks a local `bound:
    // bool`. Once bound to A it stays `bound=true`; a later `Some(B)` sample
    // does not re-attach (the `!bound` arm never fires) and a `None` sample
    // is never observed because the replacement lands between two polls. The
    // cell keeps writing A forever.
    // ------------------------------------------------------------------
    #[tokio::test]
    async fn lifecycle_c_sink_a_to_b_replacement_writes_b_not_a() {
        let sink_a = Arc::new(CountingSink::default());
        let sink_b = Arc::new(CountingSink::default());
        let sink_a_src = sink_a.clone();
        let sink_b_src = sink_b.clone();
        let source = StaticSource::new()
            .register("sink_a", move |_cfg| {
                Ok(Arc::new(CountingSinkPlugin {
                    sink: sink_a_src.clone(),
                }) as Arc<dyn nucleus_core::Plugin>)
            })
            .register("sink_b", move |_cfg| {
                Ok(Arc::new(CountingSinkPlugin {
                    sink: sink_b_src.clone(),
                }) as Arc<dyn nucleus_core::Plugin>)
            });
        let app = App::new().with_static(source);

        mount_required(&app, config_with_shadow(true)).await;
        // Mount A, wait until the cell is bound to it.
        let handle_a = app
            .mount(MountSpec::new("sink_a"))
            .await
            .expect("mount sink A");
        AgentRuntimePlugin
            .apply(app.context())
            .await
            .expect("agents apply");
        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        wait_bound(&factory, true).await;
        let cell = factory.shadow_cell().expect("shadow cell");

        cell.record_iteration(sample_lifecycle_record("c-a"))
            .unwrap();
        assert_eq!(sink_a.count(), 1, "first record on A");
        assert_eq!(sink_b.count(), 0);

        // Replace A with B back-to-back: the dispose of A and the mount of B
        // complete within well under one 25ms poll, so the watcher samples
        // Some(A) then Some(B) and never observes None.
        handle_a.dispose().await.expect("dispose sink A");
        let handle_b = app
            .mount(MountSpec::new("sink_b"))
            .await
            .expect("mount sink B in the same window");

        // The watcher must detect the new service identity and re-attach B.
        // Wait for the cell to point at B by identity (not merely "bound",
        // which is already true while it still holds A).
        let sink_b_dyn = sink_b.clone() as Arc<dyn ShadowIterationSink>;
        wait_for(
            || cell.current_ptr_is(&sink_b_dyn),
            "cell bound to replacement sink B",
        )
        .await;

        cell.record_iteration(sample_lifecycle_record("c-b"))
            .unwrap();
        // Let the in-flight record settle.
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(
            sink_a.count(),
            1,
            "replaced sink A must not receive further records"
        );
        assert_eq!(
            sink_b.count(),
            1,
            "replacement sink B must receive the post-swap record"
        );

        handle_b.dispose().await.expect("dispose sink B");
        app.shutdown().await.expect("shutdown");
    }

    // ------------------------------------------------------------------
    // D. External Arc<LateBoundShadowSink> retained across agents unload:
    //    unload must unbind + terminate the cell so the held Arc goes no-op,
    //    and a remount must create a fresh, working cell.
    //
    // RED expectation (current code): the fiber `effect_fn` only `abort()`s
    // the watcher; it never detaches/terminates the cell. An external Arc
    // still points at the live sink, so `record_iteration` keeps writing to
    // it after agents are gone.
    // ------------------------------------------------------------------
    #[tokio::test]
    async fn lifecycle_d_external_arc_after_agents_unload_is_noop_then_remount() {
        let sink = Arc::new(CountingSink::default());
        // The sink lives on the ROOT context (fiber 0) so it outlives the
        // agents fiber we will dispose. Register the agents source first.
        let agents_source = StaticSource::new().register("agents", |_cfg| {
            Ok(Arc::new(AgentRuntimePlugin) as Arc<dyn nucleus_core::Plugin>)
        });
        let app = App::new().with_source("static", Arc::new(agents_source));
        mount_required(&app, config_with_shadow(true)).await;
        app.context()
            .provide_key(
                plugin_llm::SHADOW_SINK,
                sink.clone() as Arc<dyn ShadowIterationSink>,
            )
            .await
            .expect("provide sink on root");

        // Mount AgentRuntimePlugin AS A FIBER so it can be disposed.
        let agents_handle = app
            .mount(MountSpec::new("agents"))
            .await
            .expect("mount agents fiber");

        let factory = app.context().service_key(AGENTS).expect("AGENTS published");
        wait_bound(&factory, true).await;
        // External Arc outliving the fiber.
        let external_cell = factory.shadow_cell().expect("shadow cell");

        external_cell
            .record_iteration(sample_lifecycle_record("d-1"))
            .unwrap();
        assert_eq!(sink.count(), 1, "record landed before unload");

        // Unload the agents fiber: disposer aborts the watcher AND unbinds.
        agents_handle.dispose().await.expect("dispose agents fiber");
        // AGENTS service is gone; the external cell must be unbound/terminated.
        assert!(
            !external_cell.is_bound(),
            "external cell must be unbound after agents fiber unload"
        );
        // Held-Arc record is a permanent no-op (cannot resurrect).
        external_cell
            .record_iteration(sample_lifecycle_record("d-2"))
            .unwrap();
        assert_eq!(
            sink.count(),
            1,
            "held external cell must not write after agents unload"
        );

        // Remount: a fresh factory/cell is created and recording resumes.
        let agents_handle2 = app
            .mount(MountSpec::new("agents"))
            .await
            .expect("remount agents fiber");
        let factory2 = app
            .context()
            .service_key(AGENTS)
            .expect("AGENTS re-published");
        wait_bound(&factory2, true).await;
        let cell2 = factory2.shadow_cell().expect("fresh shadow cell");
        cell2
            .record_iteration(sample_lifecycle_record("d-3"))
            .unwrap();
        assert_eq!(sink.count(), 2, "fresh cell after remount records again");

        agents_handle2
            .dispose()
            .await
            .expect("dispose remounted agents");
        app.shutdown().await.expect("shutdown");
    }
}
