use miumiu_contracts::{
    prompt::{PromptRequest, PROMPTS},
    scope::FEATURE_SCOPES,
};
use nucleus_core::{App, MountSpec, StaticSource};
use std::sync::Arc;

/// This contributor uses only public capability interfaces and Nucleus.
mod contributor {
    use miumiu_contracts::{
        prompt::{PromptContribution, PromptTarget, PROMPTS},
        scope::FEATURE_SCOPES,
        tool::{
            self, MemoryExposureContract, NativeHandler, NativeTool, Stopped, ToolEffectContract,
            NATIVE_TOOLS,
        },
    };
    use miumiu_core::profiles::{FeatureId, WORKSPACE_READ};
    use nucleus_core::{Context, Error, Plugin};
    use serde_json::{json, Value};
    use std::sync::{Arc, OnceLock};

    pub struct Echo;
    #[async_trait::async_trait]
    impl NativeHandler for Echo {
        async fn execute(&self, input: &Value, _: &Stopped<'_>) -> anyhow::Result<Value> {
            Ok(input.clone())
        }
    }
    #[async_trait::async_trait]
    impl Plugin for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn inject(&self) -> &[String] {
            static KEYS: OnceLock<Vec<String>> = OnceLock::new();
            KEYS.get_or_init(|| {
                vec![
                    FEATURE_SCOPES.name().into(),
                    PROMPTS.name().into(),
                    NATIVE_TOOLS.name().into(),
                ]
            })
        }
        async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
            let scope = ctx.service_key(FEATURE_SCOPES)?.for_component(ctx.scope());
            let feature = FeatureId::new(WORKSPACE_READ).unwrap();
            tool::install(
                &ctx,
                self.name(),
                vec![NativeTool {
                    name: "echo".into(),
                    description: "Echo text".into(),
                    input_schema: json!({"type":"object"}),
                    output_schema: json!({"type":"object"}),
                    feature: feature.clone(),
                    effect: ToolEffectContract::read_only(),
                    memory_exposure: MemoryExposureContract::none(),
                    handler: Arc::new(Echo),
                }],
            )?;
            let prompt = ctx
                .service_key(PROMPTS)?
                .contribute(
                    scope,
                    PromptContribution {
                        id: "echo-guidance".into(),
                        priority: 1,
                        target: PromptTarget::System,
                        feature: Some(feature),
                        render: Arc::new(|_| "Echo text".into()),
                    },
                )
                .map_err(|e| Error::ApplyFailed(self.name().into(), e.to_string()))?;
            ctx.effect_fn(move || async move { drop(prompt) });
            Ok(())
        }
    }
}

#[tokio::test]
async fn tool_and_prompt_follow_the_same_mount_without_leaking_into_sibling_scopes() {
    let source = StaticSource::new()
        .register("tools", |_| Ok(Arc::new(super::plugins::ToolRuntimePlugin)))
        .register("echo", |_| Ok(Arc::new(contributor::Echo)));
    let app = App::new().with_static(source);
    let ctx = app.context();
    ctx.provide_key(PROMPTS, Arc::new(plugin_prompts::PromptRuntime::new()))
        .await
        .unwrap();
    app.mount_batch([MountSpec::new("tools")]).await.unwrap();
    let mut spec = MountSpec::new("echo");
    spec.scope = 71;
    let fiber = app.mount_batch([spec]).await.unwrap().pop().unwrap();
    let scopes = ctx.service_key(FEATURE_SCOPES).unwrap();
    let local = scopes.for_component(71);
    let sibling = scopes.for_component(72);
    let tools = ctx.service_key(super::services::TOOLS).unwrap();
    let prompts = ctx.service_key(PROMPTS).unwrap();
    let features = crate::features::standard_snapshot();
    let request = PromptRequest {
        session_id: "scope-test".into(),
    };
    let frozen_tools = tools.snapshot(local, &features);
    let frozen_prompt = prompts.render(local, &features, &request);
    assert!(frozen_tools.get("echo").is_some());
    assert_eq!(frozen_prompt.system, "Echo text");
    assert!(tools.snapshot(sibling, &features).get("echo").is_none());
    assert!(prompts
        .render(sibling, &features, &request)
        .system
        .is_empty());
    fiber.dispose().await.unwrap();
    assert!(tools.snapshot(local, &features).get("echo").is_none());
    assert!(prompts.render(local, &features, &request).system.is_empty());
    let wrong_scope = crate::tools::types::ToolInvocationContext::new(sibling, &features);
    let input = serde_json::json!({"text":"original snapshot"});
    let denied = frozen_tools
        .execute("echo", &input, &wrong_scope)
        .await
        .unwrap();
    assert_eq!(
        denied.outcome,
        miumiu_core::tool::ToolOutcome::RejectedBeforeDispatch
    );
    let original = crate::tools::types::ToolInvocationContext::new(local, &features);
    let allowed = frozen_tools
        .execute("echo", &input, &original)
        .await
        .unwrap();
    assert_eq!(allowed.output, input);
    assert_eq!(frozen_prompt.system, "Echo text");
    app.shutdown().await.unwrap();
}
