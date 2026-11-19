//! Nucleus owns the WorkDriver and its storage/session dependencies.
use super::services;
use nucleus_core::{Context, Error, Plugin};
use std::sync::{Arc, OnceLock};

pub struct WorkPlugin {
    pub graph_recovery: bool,
}
#[async_trait::async_trait]
impl Plugin for WorkPlugin {
    fn name(&self) -> &str {
        "miumiu.work"
    }
    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        static WITH_GRAPH: OnceLock<Vec<String>> = OnceLock::new();
        let base = DEPENDENCIES.get_or_init(|| {
            vec![
                services::CONFIG.name().into(),
                services::PATHS.name().into(),
                services::STORE.name().into(),
                services::CONTEXT.name().into(),
                services::RUNS.name().into(),
                services::SESSIONS.name().into(),
                services::HARNESS.name().into(),
                services::TOOLS.name().into(),
                miumiu_contracts::scope::FEATURE_SCOPES.name().into(),
                services::LLM_ROUTER.name().into(),
                services::PROMPTS.name().into(),
                services::SANDBOX.name().into(),
            ]
        });
        if self.graph_recovery {
            WITH_GRAPH.get_or_init(|| {
                let mut v = base.clone();
                v.push(services::GRAPH_RUNTIME.name().into());
                v
            })
        } else {
            base
        }
    }
    async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
        let config = ctx.service_key(services::CONFIG)?;
        let features = config
            .agents
            .default_snapshot()
            .map_err(|e| Error::ApplyFailed(self.name().into(), e.to_string()))?;
        if !features.contains_feature_id(crate::features::ORCHESTRATION_WORK) {
            return Ok(());
        }
        let context = ctx.service_key(services::CONTEXT)?;
        let engine = Arc::new(
            crate::work::WorkEngine::with_budget(
                ctx.service_key(services::STORE)?,
                context.database.clone(),
                "local-user",
                crate::work::WorkBudget {
                    max_model_calls: config
                        .agents
                        .run_budget
                        .max_model_iterations
                        .map(|n| n.get() as u64),
                    max_tokens: config.agents.run_budget.max_total_tokens.map(|n| n.get()),
                    max_active_ms: config
                        .agents
                        .run_budget
                        .max_duration_secs
                        .map(|n| n.get().saturating_mul(1000)),
                },
            )
            .map_err(|e| Error::ApplyFailed(self.name().into(), e.to_string()))?,
        );
        let runtime = crate::work::WorkRuntime::with_environment_root(
            engine,
            ctx.service_key(services::SANDBOX)?,
            std::path::Path::new(&ctx.service_key(services::PATHS)?.data_dir)
                .join("work-environments"),
            Some(features.clone()),
        );
        let intake = crate::work::intake::WorkIntake::new(runtime.clone(), context.clone());
        let registry = ctx.service_key(services::TOOLS)?;
        runtime.install_graph_services(
            context.clone(),
            registry.clone(),
            ctx.service_key(services::LLM_ROUTER)?,
        );
        let scope = ctx
            .service_key(miumiu_contracts::scope::FEATURE_SCOPES)?
            .for_component(ctx.scope());
        let registrations = crate::work::front_tools::tools(intake.clone())
            .into_iter()
            .map(|tool| registry.register_scoped(scope, tool))
            .collect::<anyhow::Result<Vec<_>>>()
            .map_err(|e| Error::ApplyFailed(self.name().into(), e.to_string()))?;
        let prompt = ctx
            .service_key(services::PROMPTS)?
            .contribute(
                scope,
                miumiu_contracts::prompt::PromptContribution {
                    id: "feature/work-intake".into(),
                    priority: 30,
                    target: miumiu_contracts::prompt::PromptTarget::Ephemeral,
                    feature: Some(
                        crate::features::FeatureId::new(crate::features::ORCHESTRATION_WORK)
                            .expect("static feature"),
                    ),
                    render: Arc::new(|_| crate::work::front_tools::GUIDANCE.into()),
                },
            )
            .map_err(|e| Error::ApplyFailed(self.name().into(), e.to_string()))?;
        ctx.effect_fn(move || async move {
            drop(registrations);
            drop(prompt);
        });
        let harness = ctx.service_key(services::HARNESS)?;
        harness
            .restore(
                &context,
                ctx.service_key(services::RUNS)?.as_ref(),
                Some(&runtime),
            )
            .await
            .map_err(|e| Error::ApplyFailed(self.name().into(), e.to_string()))?;
        let driver = crate::work::driver::WorkDriver::start_with_limits(
            config.work.max_active_work,
            self.graph_recovery,
            runtime.clone(),
            ctx.service_key(services::RUNS)?,
            ctx.service_key(services::SESSIONS)?,
            ctx.service_key(services::TOOLS)?,
        )
        .await
        .map_err(|e| Error::ApplyFailed(self.name().into(), e.to_string()))?;
        harness.work.get_or_init(|| Arc::downgrade(&driver));
        let cleanup = driver.clone();
        ctx.try_effect_fn(move || async move {
            cleanup
                .stop(std::time::Duration::from_secs(5))
                .await
                .map_err(|e| e.to_string())
        });
        ctx.provide_key(
            services::WORK,
            Arc::new(services::WorkRuntimeServices {
                runtime,
                driver,
                intake,
            }),
        )
        .await
    }
}
