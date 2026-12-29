use super::*;
use crate::llm::{
    magpie::{fixture_model, Upstream},
    providers::mock::{MockModel, MockStreamEvent as Mock},
    types::{LlmConfig, ModelInfo, ModelLimit, ReasoningEffort, Wire},
};
use miumiu_core::model::ModelMessage;
use serde_json::json;

const NAME: &str = "vendor/same-name";

const OTHER: &str = "other/vendor/same-name";

fn pin(model: &str) -> RouteConfig {
    RouteConfig {
        model: model.into(),
        reasoning_effort: None,
    }
}

fn change_default(router: &LlmRouter, model: &str, effort: ReasoningEffort) {
    let mut cfg = config();
    cfg.routing.insert(
        TaskType::Chat,
        RouteConfig {
            model: model.into(),
            reasoning_effort: Some(effort),
        },
    );
    router.registry().reload(&cfg, &Default::default(), false);
}

#[tokio::test]
async fn a_pin_normalizes_once_then_rejects_effort_loss() {
    let (router, primary, _) = fixture().await;
    let pinned = router
        .session_model(Some(&RouteConfig {
            model: NAME.into(),
            reasoning_effort: Some(ReasoningEffort::Max),
        }))
        .unwrap();
    assert_eq!(pinned.reasoning_effort, Some(ReasoningEffort::High));
    let registry = router.registry();
    let mut report = registry.status();
    report.models[0].reasoning = vec![ReasoningEffort::Low];
    assert!(registry.publish(registry.begin_refresh().0, report));
    assert!(router
        .input_tokens(&pinned)
        .unwrap_err()
        .to_string()
        .contains("route changed"));
    assert!(router.stream(request(&pinned)).await.is_err());
    assert_eq!(primary.request_count(), 0);
}

#[tokio::test]
async fn a_pin_survives_default_effort_changes_but_not_an_owner_trust_flip() {
    let (router, _, other) = fixture().await;
    let chat = router.session_model(None).unwrap();
    let (pinned, trusted) = router.session_binding(Some(&pin(OTHER))).unwrap();
    assert!(!trusted);
    assert_eq!(binding(&chat), Some(Binding::Default { model: NAME }));
    assert_eq!(binding(&pinned), Some(Binding::Pinned { model: OTHER }));
    assert_eq!(
        binding(&Model {
            id: "acp/codex".into(),
            reasoning_effort: None
        }),
        None
    );
    let mut stream = router.stream(request(&pinned)).await.unwrap();
    stream.next().await.unwrap().unwrap();
    change_default(&router, NAME, ReasoningEffort::Low);
    assert!(router.input_tokens(&chat).is_err());
    assert!(matches!(
        stream.next().await,
        Some(Ok(ModelStreamEvent::Completed(_)))
    ));
    router.complete(request(&pinned)).await.unwrap();
    change_default(&router, OTHER, ReasoningEffort::High);
    assert!(router.session_binding(Some(&pin(OTHER))).unwrap().1);
    assert!(router.input_tokens(&pinned).is_err());
    assert!(router.stream(request(&pinned)).await.is_err());
    assert_eq!(other.request_count(), 2);
}

fn models() -> Vec<ModelInfo> {
    let mut chat = fixture_model(NAME, "a");
    chat.limit = ModelLimit {
        context: 32000,
        output: 8192,
        input: Some(14000),
    };
    chat.reasoning.push(ReasoningEffort::Low);
    let mut pin = fixture_model(OTHER, "b");
    pin.limit.context = 10000;
    vec![chat, pin]
}

fn config() -> LlmConfig {
    serde_json::from_value(json!({"routing":{"chat":{"model":NAME,"reasoningEffort":"high"}}}))
        .unwrap()
}

async fn fixture() -> (LlmRouter, MockModel, MockModel) {
    let registry = Arc::new(Registry::new(&config(), &Default::default()));
    let primary = MockModel::from_stream_turns([vec![Mock::text("primary")]]);
    let other =
        MockModel::from_stream_turns([vec![Mock::text("other")], vec![Mock::text("again")]]);
    let (a, b) = (primary.clone(), other.clone());
    let upstream = Upstream::fixed(
        models(),
        Arc::new(move |route| {
            Ok(Arc::new(if route.model.id == NAME {
                a.clone()
            } else {
                b.clone()
            }))
        }),
    );
    let router = LlmRouter::new(registry, upstream);
    router.refresh_models().await;
    (router, primary, other)
}

fn request(model: &Model) -> ModelRequest {
    ModelRequest {
        cache_scope: Some([3; 32]),
        history_len: 1,
        model: model.id.clone(),
        system: Some("keep me".into()),
        messages: vec![ModelMessage::user("past"), ModelMessage::user("next")],
        tools: vec![],
        max_tokens: None,
        temperature: None,
        reasoning_effort: model.reasoning_effort,
        model_output_limit: None,
        supports_reasoning: false,
    }
}

#[tokio::test]
async fn frozen_routes_share_a_router_but_keep_model_limits_and_prefixes() {
    let (router, primary, other) = fixture().await;
    let chat = router.session_model(None).unwrap();
    let pinned = router.session_model(Some(&pin(OTHER))).unwrap();
    assert_ne!(chat.id, pinned.id);
    assert_eq!(chat.reasoning_effort, Some(ReasoningEffort::High));
    assert_eq!(router.input_tokens(&chat).unwrap(), 14000);
    assert_eq!(router.input_tokens(&pinned).unwrap(), 6500);
    let mut stream = router.stream(request(&chat)).await.unwrap();
    assert!(
        matches!(stream.next().await, Some(Ok(ModelStreamEvent::TextDelta(s))) if s == "primary")
    );
    assert!(matches!(
        stream.next().await,
        Some(Ok(ModelStreamEvent::Completed(_)))
    ));
    let mut expected = request(&chat);
    expected.model = NAME.into();
    expected.max_tokens = Some(4096);
    expected.model_output_limit = Some(8192);
    expected.supports_reasoning = true;
    assert_eq!(primary.requests(), [expected]);

    let mut checkpoint = request(&pinned);
    checkpoint.max_tokens = Some(512);
    checkpoint.cache_scope = None;
    router.complete(checkpoint).await.unwrap();
    let sent = &other.requests()[0];
    assert_eq!(sent.max_tokens, Some(512));
    assert_eq!(sent.model, OTHER);
    assert_eq!(sent.cache_scope, None);
    assert!(sent.reasoning_effort.is_none());
}

#[tokio::test]
async fn a_route_change_rejects_the_inflight_reply_and_old_sessions_without_fallback() {
    let (router, primary, other) = fixture().await;
    let chat = router.session_model(None).unwrap();
    let mut stream = router.stream(request(&chat)).await.unwrap();
    stream.next().await.unwrap().unwrap();
    router
        .registry()
        .set_chat_route(NAME, Some(ReasoningEffort::Low))
        .unwrap();
    assert!(
        matches!(stream.next().await, Some(Err(ModelError::InvalidRequest(e))) if e.contains("route changed"))
    );
    assert!(router.input_tokens(&chat).is_err());
    assert!(router.complete(request(&chat)).await.is_err());
    assert_eq!(primary.request_count(), 1);

    router
        .registry()
        .set_chat_route(OTHER, Some(ReasoningEffort::High))
        .unwrap();
    assert!(router.stream(request(&chat)).await.is_err());
    assert_eq!(other.request_count(), 0);
    let next = router.session_model(None).unwrap();
    router.complete(request(&next)).await.unwrap();
    assert_eq!(other.request_count(), 1);
}

#[tokio::test]
async fn failed_calls_are_not_replayed_and_only_compatible_changes_preserve_sessions() {
    let (router, primary, other) = fixture().await;
    let chat = router.session_model(None).unwrap();
    router.complete(request(&chat)).await.unwrap();
    assert!(matches!(
        router.complete(request(&chat)).await,
        Err(ModelError::Protocol(_))
    ));
    assert_eq!(primary.request_count(), 2);
    assert_eq!(other.request_count(), 0);
    let mut report = router.registry().status();
    report.url = Some(plugin_config::GatewayUrl::parse("127.0.0.1:2").unwrap());
    report.models[0].limit.input = Some(6000);
    let publish = |report| {
        router
            .registry()
            .publish(router.registry().begin_refresh().0, report)
    };
    assert!(publish(report.clone()));
    assert_eq!(router.input_tokens(&chat).unwrap(), 6000);
    report.url = Some(plugin_config::GatewayUrl::parse("localhost:9999").unwrap());
    assert!(publish(report.clone()));
    assert_eq!(router.input_tokens(&chat).unwrap(), 6000);

    let mut moved_host = report.clone();
    moved_host.url = Some(plugin_config::GatewayUrl::parse("192.168.1.5:3425").unwrap());
    assert!(publish(moved_host));
    assert!(router.input_tokens(&chat).is_err());
    assert!(router.stream(request(&chat)).await.is_err());

    let mut moved_path = report.clone();
    moved_path.url = Some(plugin_config::GatewayUrl::parse("127.0.0.1:2/other").unwrap());
    assert!(publish(moved_path));
    assert!(router.input_tokens(&chat).is_err());

    let mut moved_owner = report.clone();
    moved_owner.models[0].owner = "c".into();
    assert!(publish(moved_owner));
    assert!(router.input_tokens(&chat).is_err());

    assert!(publish(report.clone()));
    assert_eq!(router.input_tokens(&chat).unwrap(), 6000);

    report.models[0].reasoning.clear();
    assert!(publish(report.clone()));
    assert!(router.session_model(None).is_err());
    report.models[0].reasoning.push(ReasoningEffort::High);
    report.models[0].wire = Wire::Messages;
    assert!(publish(report));
    assert!(router.stream(request(&chat)).await.is_err());
    assert_eq!(primary.request_count(), 2);
    assert!(router.session_model(Some(&pin("unknown"))).is_err());
}

#[tokio::test]
async fn memory_trust_is_frozen_for_pins() {
    let (router, primary, other) = fixture().await;
    let other_route = pin(OTHER);
    let pin_route = Some(&other_route);
    assert!(router.session_binding(None).unwrap().1);
    assert!(!router.session_binding(pin_route).unwrap().1);
    assert!(router.session_binding(Some(&pin(NAME))).unwrap().1);

    let mut trusted = config();
    trusted.memory_inference.trusted_owners.push("b".into());
    router
        .registry()
        .reload(&trusted, &Default::default(), false);
    let (chat, true) = router.session_binding(None).unwrap() else {
        panic!("trusted chat")
    };
    let (pinned, true) = router.session_binding(pin_route).unwrap() else {
        panic!("trusted pin")
    };

    router
        .registry()
        .reload(&config(), &Default::default(), false);
    assert!(router.input_tokens(&chat).is_ok());
    assert!(router.input_tokens(&pinned).is_err());
    assert!(router.stream(request(&pinned)).await.is_err());
    assert_eq!((primary.request_count(), other.request_count()), (0, 0));
}
