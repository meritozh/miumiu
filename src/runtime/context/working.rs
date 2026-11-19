//! Host boundary: the context plugin owns immutable originals. This adapter
//! projects only committed events and never dispatches a model or a work tool.
use super::*;
use crate::composition::services;
use miumiu_contracts::working_context::Boundary;
use plugin_working_context::{DispatchObservation, ProductionRequest, WorkingContext};
use std::sync::OnceLock;

pub const WORKING_CONTEXT: nucleus_core::ServiceKey<WorkingContext> =
    nucleus_core::ServiceKey::new("miumiu/working-context");
pub struct WorkingContextPlugin;
#[async_trait::async_trait]
impl nucleus_core::Plugin for WorkingContextPlugin {
    fn name(&self) -> &str {
        "miumiu.working-context"
    }
    fn inject(&self) -> &[String] {
        static DEPS: OnceLock<Vec<String>> = OnceLock::new();
        DEPS.get_or_init(|| {
            vec![
                services::CONTEXT.name().into(),
                services::CONFIG.name().into(),
                miumiu_contracts::log::TRACE.name().into(),
            ]
        })
    }
    async fn apply(&self, ctx: nucleus_core::Context) -> nucleus_core::Result<()> {
        let coordinator = ctx.service_key(services::CONTEXT)?;
        let config = ctx.service_key(services::CONFIG)?;
        let wc = Arc::new(
            WorkingContext::with_trace(
                coordinator.database.clone(),
                coordinator.state.clone(),
                config.shadow_planner_enabled,
                ctx.service_key(miumiu_contracts::log::TRACE)?,
            )
            .map_err(|e| nucleus_core::Error::ApplyFailed(self.name().into(), e.to_string()))?,
        );
        ctx.provide_key(WORKING_CONTEXT, wc.clone()).await?;
        *coordinator
            .working
            .write()
            .expect("working-context link poisoned") = Some(wc.clone());
        ctx.try_effect_fn(move || async move {
            {
                let mut link = coordinator
                    .working
                    .write()
                    .map_err(|_| anyhow::anyhow!("working-context link poisoned"))?;
                if link
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &wc))
                {
                    link.take();
                }
            }
            tokio::task::spawn_blocking(move || wc.close()).await?
        });
        Ok(())
    }
}
impl ContextCoordinator {
    fn working(&self) -> Option<Arc<WorkingContext>> {
        self.working.read().ok()?.clone()
    }
    pub(super) async fn working_boundary(&self, run: &RunContext, boundary: Boundary) {
        let Some(store) = self.working() else { return };
        let access = self.access(Some(run), Actor::System);
        if let Err(error) = self
            .blocking
            .run(move || store.apply(access, boundary))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
        {
            tracing::warn!(run=%run.run_id,error=%error,"could not project committed working-context boundary");
        }
    }

    pub(crate) async fn chat_working_context(
        &self,
        session: &str,
        run: &str,
    ) -> anyhow::Result<Option<crate::daemon::protocol::WorkingContextView>> {
        use crate::daemon::protocol::{WorkingContextView, WorkingDispatchView};
        use crate::runtime::conversation::ConversationDisposition;
        use crate::runtime::run::{RunEngine, RunKind};
        if !self.runtime.is_chat_session(session)? {
            return Ok(None);
        }
        let Some(meta) = RunEngine::new(self.runtime.clone()).get_run(run)? else {
            return Ok(None);
        };
        if meta.thread_id != session
            || meta.kind != RunKind::Chat
            || meta.work.is_some()
            || meta.parent_run_id.is_some()
        {
            return Ok(None);
        }
        let Some(wc) = self.working() else {
            return Ok(None);
        };
        let index = self.session_reader(session).await?;
        let Some(turn) = index.find(run).await? else {
            return Ok(None);
        };
        if turn.disposition != ConversationDisposition::Visible {
            return Ok(None);
        }
        let epoch = self.availability_epoch().await?;
        let mut access = self.access(None, Actor::System);
        access.run = Some(run.into());
        access.session = Some(session.into());
        access.agent = Some(meta.profile_id);
        let db = self.database.clone();
        let runtime = self.runtime.clone();
        let view = self
            .blocking
            .run(move || -> anyhow::Result<Option<WorkingContextView>> {
                let Some(working) = wc.view(access.clone(), None)? else {
                    return Ok(None);
                };
                let snapshot = working.snapshot;
                let ctx = db.context(access.clone())?;
                let original = ctx.inspect_header(&snapshot.original)?;
                anyhow::ensure!(
                    original.provenance.run == access.run
                        && original
                            .history
                            .as_ref()
                            .is_some_and(|h| Some(&h.session) == access.session.as_ref()
                                && h.kind == HistoryKind::UserMessage),
                    "working context has no chat original"
                );
                let summary = if let Some(pin) = &snapshot.checkpoint {
                    // A chat checkpoint can summarize recall material. Only expose its
                    // content if every dependency is attributable to visible chat
                    // history in this session; other scopes yield metadata only.
                    if !chat_sources(&ctx, pin, &access, &runtime)? {
                        return Ok(None);
                    }
                    working.confirmed_checkpoint
                } else {
                    None
                };
                let latest_dispatch =
                    wc.recent_dispatches(access)?
                        .pop()
                        .map(|d| WorkingDispatchView {
                            status: serde_json::to_value(d.status)
                                .ok()
                                .and_then(|v| v.as_str().map(str::to_owned))
                                .unwrap_or_default(),
                            estimated_input_tokens: d.production.estimated_tokens,
                            provider_input_tokens: d
                                .provider_usage
                                .as_ref()
                                .and_then(|u| u.get("input_tokens").copied()),
                            ttft_ms: d.ttft_ms,
                            candidate_delta_tokens: d.candidate.map(|c| c.delta_tokens),
                        });
                let mut progress = summary
                    .as_ref()
                    .map(|s| bounded_lines(&s.progress))
                    .unwrap_or_default();
                for event in &snapshot.recent {
                    use miumiu_contracts::working_context::Milestone as M;
                    let label = match event.kind {
                        M::ToolSucceeded => "工具已完成",
                        M::ToolRejected => "工具调用已拒绝",
                        M::ToolFailed => "工具调用失败",
                        M::EffectUnknown => "工具执行结果待核实",
                        M::Progress => "执行进度已保存",
                        M::Finished => "模型轮次已结束",
                        M::Failed => "模型轮次出错",
                    };
                    progress.push(format!("#{} {label}", event.sequence));
                }
                Ok(Some(WorkingContextView {
                    run_id: snapshot.run_id.clone(),
                    revision: snapshot.revision,
                    goal: summary.as_ref().map(|s| bounded(&s.goal)),
                    constraints: summary
                        .as_ref()
                        .map(|s| bounded_lines(&s.constraints))
                        .unwrap_or_default(),
                    plan: summary
                        .as_ref()
                        .map(|s| vec![bounded(&s.next_step)])
                        .unwrap_or_default(),
                    source_count: snapshot.source_count(),
                    progress,
                    latest_dispatch,
                }))
            })
            .await?;
        let view = match view {
            Ok(view) => view,
            Err(err)
                if super::recovery::unavailable(&err)
                    || matches!(
                        err.downcast_ref::<ContextError>(),
                        Some(ContextError::AccessDenied | ContextError::NotFound(_))
                    ) =>
            {
                None
            }
            Err(err) => return Err(err),
        };
        if !index.current().await? || epoch != self.availability_epoch().await? {
            return Ok(None);
        }
        Ok(view)
    }
}
impl ContextCoordinator {
    /// Follow dependencies before exporting a visible chat message. A chat can
    /// contain text derived from a private Work, memory, or another session.
    pub(crate) async fn can_export_chat(
        &self,
        run: &RunContext,
        root: RecordPin,
    ) -> anyhow::Result<bool> {
        let access = self.access(Some(run), Actor::Assistant);
        let db = self.database.clone();
        let runtime = self.runtime.clone();
        self.blocking
            .run(move || -> anyhow::Result<bool> {
                let ctx = db.context(access.clone())?;
                chat_sources(&ctx, &root, &access, &runtime)
            })
            .await?
    }
}
fn chat_sources(
    ctx: &ContextStore<'_>,
    root: &RecordPin,
    access: &ContextAccess,
    runtime: &Arc<RuntimeStore>,
) -> anyhow::Result<bool> {
    let mut pending = vec![root.clone()];
    let mut seen = std::collections::BTreeSet::new();
    let runs = crate::runtime::run::RunEngine::new(runtime.clone());
    let mut checked_runs = std::collections::BTreeSet::new();
    while let Some(pin) = pending.pop() {
        if !seen.insert(pin.clone()) {
            continue;
        }
        if seen.len() > 256 {
            return Ok(false);
        }
        let h = ctx.inspect_header(&pin)?;
        if h.provenance.session != access.session {
            return Ok(false);
        }
        let Some(id) = h.provenance.run.as_deref() else {
            return Ok(false);
        };
        if checked_runs.insert(id.to_owned()) {
            let Some(run) = runs.get_run(id)? else {
                return Ok(false);
            };
            if Some(&run.thread_id) != access.session.as_ref()
                || run.kind != crate::runtime::run::RunKind::Chat
                || run.work.is_some()
                || run.parent_run_id.is_some()
            {
                return Ok(false);
            }
        }
        pending.extend(h.sources);
    }
    Ok(true)
}
fn bounded(text: &str) -> String {
    text.chars().take(512).collect()
}
fn bounded_lines(lines: &[String]) -> Vec<String> {
    lines.iter().take(12).map(|line| bounded(line)).collect()
}

impl ContextTurn {
    pub(crate) async fn observe_model_dispatch(
        &self,
        iteration: u64,
        system: Option<&str>,
        history: &[rig_core::completion::Message],
        tools: &[rig_core::completion::ToolDefinition],
        input_budget: usize,
    ) -> Option<DispatchObservation> {
        let wc = self.coordinator.working()?;
        let access = self.coordinator.access(Some(&self.run), Actor::System);
        let production = ProductionRequest::capture(system, history, tools, input_budget).ok()?;
        match self
            .coordinator
            .blocking
            .run(move || {
                wc.observe(
                    access,
                    iteration,
                    production,
                    rig_core::completion::Message::user,
                )
            })
            .await
        {
            Ok(Ok(guard)) => Some(guard),
            result => {
                tracing::warn!(
                    failed_join = result.is_err(),
                    "dispatch observation unavailable"
                );
                None
            }
        }
    }
}
