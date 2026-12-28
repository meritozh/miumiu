use super::*;
use serde_json::json;

#[test]
fn models_require_a_native_text_endpoint_and_usable_limits() {
    let models = fixtures();
    assert_eq!(models.len(), 4);
    assert_eq!(models[0].name, "Sonnet");
    assert_eq!(models[0].wire, Wire::Messages);
    assert_eq!(models[0].limit.input, Some(180000));
    assert_eq!(models[1].owner, "codex");
    assert_eq!(models[1].wire, Wire::Responses);
    assert_eq!(
        models[1].reasoning,
        [
            ReasoningEffort::Low,
            ReasoningEffort::High,
            ReasoningEffort::XHigh
        ]
    );
    assert_eq!(models[2].limit.context, 8192);
    assert!(models[2].reasoning.is_empty());
    assert_eq!(models[3].limit.output, 0);
    assert_eq!(models[3].owner, models[3].id);
    assert_eq!(models[3].wire, Wire::Messages);
    assert!(parse_models(&json!({"data":null})).is_err());
    let entry = json!({"id":"m","context_length":2048,"native_endpoints":["/v1/messages"]});
    for (field, value) in [
        ("id", json!(" ")),
        ("context_length", json!(2047)),
        ("tool_call", json!(false)),
        ("native_endpoints", json!([])),
    ] {
        let mut bad = entry.clone();
        bad[field] = value;
        assert_eq!(
            parse_models(&json!({"data":[null,bad,entry]}))
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn discovery_classifies_failures_and_only_sends_a_configured_key() {
    let mut server = mockito::Server::new_async().await;
    let mut gateway = Gateway {
        url: GatewayUrl::parse(&format!("{}/proxy/v1/", server.url())).unwrap(),
        key: None,
    };
    assert_eq!(
        gateway.endpoint(Endpoint::Messages),
        format!("{}/proxy/v1/messages", server.url())
    );
    assert_eq!(
        gateway.endpoint(Endpoint::Responses),
        format!("{}/proxy/v1/responses", server.url())
    );
    for (status, body) in [
        (200, include_str!("models.json")),
        (401, ""),
        (403, ""),
        (503, ""),
        (200, "!"),
        (200, "{}"),
    ] {
        let mock = server
            .mock("GET", "/proxy/v1/models")
            .match_header(
                "authorization",
                if gateway.key.is_some() {
                    mockito::Matcher::Exact("Bearer test-key".into())
                } else {
                    mockito::Matcher::Missing
                },
            )
            .with_status(status)
            .with_body(body)
            .create_async()
            .await;
        match (status, discover(&gateway).await) {
            (200, Ok(models)) => assert_eq!(models, fixtures()),
            (401 | 403, Err(GatewayError::Rejected(_))) => {}
            (200 | 503, Err(GatewayError::Failed(_))) if body.len() < 3 => {}
            other => panic!("{other:?}"),
        }
        mock.assert_async().await;
        gateway.key = Some("test-key".into());
    }
    gateway.url = GatewayUrl::parse("127.0.0.1:1").unwrap();
    assert!(matches!(
        discover(&gateway).await,
        Err(GatewayError::Unreachable(_))
    ));
}
