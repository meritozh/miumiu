use super::*;
use crate::llm::{
    providers::{
        mock::{MockModel, MockStreamEvent as Mock},
        ConnectModel,
    },
    types::{LlmConfig, ModelInfo},
};
use miumiu_contracts::model::ModelMessage;
use serde_json::json;

const NAME: &str = "vendor/same-name";

fn catalog() -> Vec<ModelInfo> {
    let entry = |provider: &str, context: u32, input: Option<u32>| {
        serde_json::from_value(json!({
            "provider": provider, "id": NAME, "name": NAME,
            "limit": {"context":context,"output":8192,"input":input},
            "capabilities": {"tools":true,"reasoning":true,"attachment":false,
                "modalities":{"input":["text"],"output":["text"]}}
        }))
        .unwrap()
    };
    vec![
        entry("openai", 32000, Some(14000)),
        entry("anthropic", 10000, None),
    ]
}

fn config() -> LlmConfig {
    serde_json::from_value(json!({
        "providers":{"openai":{"apiKey":"fixture"},"anthropic":{"apiKey":"fixture"}},
        "routing":{"chat":{
            "provider":"openai","model":NAME,"reasoningEffort":"high",
            "fallback":{"provider":"anthropic","model":NAME}
        }}
    }))
    .unwrap()
}

fn fixture() -> (LlmRouter, MockModel, MockModel) {
    let registry = Arc::new(Registry::build(catalog(), &config()).unwrap());
    let primary = MockModel::from_stream_turns([vec![Mock::text("primary")]]);
    let other = MockModel::from_stream_turns([vec![Mock::text("other")]]);
    fn mock(model: MockModel) -> ConnectModel {
        Arc::new(move |_, _| Ok(Arc::new(model.clone())))
    }
    let router = LlmRouter::new(
        registry,
        [
            (ProviderId::OpenAi, mock(primary.clone())),
            (ProviderId::Anthropic, mock(other.clone())),
        ],
    );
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
        reasoning_effort: model.reasoning_effort.map(|_| ReasoningEffort::High),
        model_output_limit: None,
        supports_reasoning: false,
    }
}

#[tokio::test]
async fn frozen_routes_share_a_router_but_keep_provider_limits_and_prefixes() {
    let (router, primary, other) = fixture();
    let chat = router.session_model(None).unwrap();
    let pinned = router
        .session_model(Some((ProviderId::Anthropic, NAME)))
        .unwrap();
    assert_ne!(chat.id, pinned.id);
    assert_eq!(chat.reasoning_effort, Some(session::ReasoningEffort::High));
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
    assert_eq!(sent.model, NAME);
    assert_eq!(sent.cache_scope, None);
    assert!(sent.reasoning_effort.is_none());
}

#[tokio::test]
async fn a_route_change_rejects_the_inflight_reply_and_old_sessions_without_fallback() {
    let (router, primary, other) = fixture();
    let chat = router.session_model(None).unwrap();
    let mut stream = router.stream(request(&chat)).await.unwrap();
    stream.next().await.unwrap().unwrap();
    router
        .registry()
        .set_chat_route("openai", NAME, Some(ReasoningEffort::Low))
        .unwrap();
    assert!(
        matches!(stream.next().await, Some(Err(ModelError::InvalidRequest(e))) if e.contains("route changed"))
    );
    assert!(router.input_tokens(&chat).is_err());
    assert!(router.complete(request(&chat)).await.is_err());
    assert_eq!(primary.request_count(), 1);

    router
        .registry()
        .set_chat_route("anthropic", NAME, Some(ReasoningEffort::High))
        .unwrap();
    assert!(router.stream(request(&chat)).await.is_err());
    assert_eq!(other.request_count(), 0);
    let next = router.session_model(None).unwrap();
    router.complete(request(&next)).await.unwrap();
    assert_eq!(other.request_count(), 1);
}

#[tokio::test]
async fn failed_calls_are_not_replayed_and_a_changed_endpoint_never_receives_history() {
    let (router, primary, other) = fixture();
    let chat = router.session_model(None).unwrap();
    router.complete(request(&chat)).await.unwrap();
    assert!(matches!(
        router.complete(request(&chat)).await,
        Err(ModelError::Protocol(_))
    ));
    assert_eq!(primary.request_count(), 2);
    assert_eq!(other.request_count(), 0);
    let mut config = config();
    config.providers.get_mut("openai").unwrap().base_url = Some("https://other.invalid".into());
    router.registry().reload(catalog(), &config).unwrap();
    assert!(router.stream(request(&chat)).await.is_err());
    assert_eq!(primary.request_count(), 2);
    let mut entries = catalog();
    entries[0].limit.context = 0;
    router.registry().reload(entries, &config).unwrap();
    assert!(router.session_model(None).is_err());
    assert!(router
        .session_model(Some((ProviderId::Anthropic, "unknown")))
        .is_err());
}

#[tokio::test]
async fn memory_trust_is_frozen_for_both_chat_fallbacks_and_pins() {
    let (router, primary, other) = fixture();
    let pin = Some((ProviderId::Anthropic, NAME));
    assert!(!router.session_binding(None).unwrap().1);
    assert!(!router.session_binding(pin).unwrap().1);
    assert!(
        router
            .session_binding(Some((ProviderId::OpenAi, NAME)))
            .unwrap()
            .1
    );

    let mut trusted = config();
    trusted
        .memory_inference
        .trusted_providers
        .push(ProviderId::Anthropic);
    router.registry().reload(catalog(), &trusted).unwrap();
    let (chat, true) = router.session_binding(None).unwrap() else {
        panic!("trusted fallback")
    };
    let (pinned, true) = router.session_binding(pin).unwrap() else {
        panic!("trusted pin")
    };

    router.registry().reload(catalog(), &config()).unwrap();
    for frozen in [chat, pinned] {
        assert!(router.input_tokens(&frozen).is_err());
        assert!(router.stream(request(&frozen)).await.is_err());
    }
    assert_eq!((primary.request_count(), other.request_count()), (0, 0));
}
