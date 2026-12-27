//! Exercise both production wire encoders on the exact requests the mock received.
use super::tests::params;
use super::*;
use crate::llm::providers::{
    anthropic::AnthropicModel,
    mock::{MockModel, MockStreamEvent},
    openai_responses::OpenAiResponsesModel,
};
use serde_json::{json, Value};

// The JSON envelope isn't itself appendable. Compare all fixed fields and the
// serialized input sequence. Check BP2 and BP3 before removing these wire
// markers, which advance at turn and step boundaries respectively.
fn prefix(mut body: Value, field: &str, history_len: usize) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut items = body.as_object_mut().unwrap().remove(field).unwrap();
    let items = items.as_array_mut().unwrap();
    if field == "messages" {
        let body_len = items.len();
        let mut check_marker = |index: usize| {
            let tail = items[index]["content"]
                .as_array_mut()
                .unwrap()
                .last_mut()
                .unwrap();
            assert_eq!(
                tail.as_object_mut().unwrap().remove("cache_control"),
                Some(json!({"type":"ephemeral"}))
            );
        };
        // Generated prior turns alternate user and assistant messages.
        if history_len > 0 {
            check_marker(history_len - 1);
        }
        let last = body_len - 1;
        check_marker(last);
    }
    (
        serde_json::to_vec(&body).unwrap(),
        items
            .iter()
            .map(|v| serde_json::to_vec(v).unwrap())
            .collect(),
    )
}

fn check_wire(requests: &[ModelRequest], field: &str, render: impl Fn(&ModelRequest) -> Value) {
    let rendered: Vec<_> = requests
        .iter()
        .map(|request| {
            let body = render(request);
            let bytes = serde_json::to_vec(&body).unwrap();
            assert_eq!(
                bytes,
                serde_json::to_vec(&render(request)).unwrap(),
                "{field} R2"
            );
            prefix(
                serde_json::from_slice(&bytes).unwrap(),
                field,
                request.history_len,
            )
        })
        .collect();
    for (step, pair) in rendered.windows(2).enumerate() {
        let [(head, history), (next_head, next_history)] = pair else {
            unreachable!()
        };
        assert!(
            head == next_head,
            "{field} R1 header changed at step {step}"
        );
        assert!(
            next_history.len() > history.len() && next_history.starts_with(history),
            "{field} R1 history changed at step {step}"
        );
    }
}

async fn record(rng: &mut fastrand::Rng, bounded: bool) -> Vec<ModelRequest> {
    let history = (0..rng.usize(0..5))
        .flat_map(|i| {
            [
                ModelMessage::user(format!("previous {i}")),
                ModelMessage::assistant(format!("answer {}", rng.u64(..))),
            ]
        })
        .collect();
    let steps = rng.usize(1..7);
    let mut script: Vec<_> = (0..steps)
        .map(|step| {
            let mut batch = Vec::new();
            if rng.bool() {
                batch.push(MockStreamEvent::text(format!("checking {step}")));
            }
            for i in 0..rng.usize(1..=3) {
                batch.push(MockStreamEvent::tool_call(
                    format!("call_{step}_{i}"),
                    "echo",
                    json!({"text":"引号\"\n","id":rng.u32(..)}),
                ));
            }
            batch
        })
        .collect();
    script.push(vec![MockStreamEvent::text("done")]);
    script.push(vec![MockStreamEvent::text("next")]);
    let model = MockModel::from_stream_turns(script);
    let mut p = params(
        history,
        ModelMessage::user("question"),
        false,
        broadcast::channel(128).0,
    );
    let run = || RunContext::chat("private session", &crate::features::standard_snapshot());
    p.run_context = Some(run());
    if bounded {
        p.control = Arc::new(AgentRunControl::new(AgentRunBudget {
            max_model_iterations: std::num::NonZeroUsize::new(steps + 1),
            ..Default::default()
        }));
    }
    let history_len = p.history.len();
    let output = run_agent_with_model(model.clone(), p).await.unwrap();
    assert_eq!(output.stop_reason, StopReason::Stop);
    assert_eq!(model.request_count(), steps + 1);
    assert!(model
        .requests()
        .iter()
        .all(|r| r.history_len == history_len));
    if bounded {
        let notice = "At most two responses remain";
        for (i, request) in model.requests().iter().enumerate() {
            let count = request
                .messages
                .iter()
                .filter(|m| m.text_estimate().contains(notice))
                .count();
            assert_eq!(count, usize::from(i + 1 >= steps));
            assert_eq!(request.system.as_deref(), Some("be terse"));
        }
        assert!(!output
            .history
            .iter()
            .any(|m| m.text_estimate().contains(notice)));
    } else {
        let mut next = params(
            output.history,
            ModelMessage::user("followup"),
            false,
            broadcast::channel(16).0,
        );
        next.run_context = Some(run());
        run_agent_with_model(model.clone(), next).await.unwrap();
    }
    model.requests()
}

#[tokio::test]
async fn wire_prefix_is_stable_across_tool_steps_and_plain_turns() {
    let openai = OpenAiResponsesModel::openai(None, "test".into(), "mock".into(), None).unwrap();
    let claude = AnthropicModel::new(None, "test".into(), "mock".into(), None).unwrap();
    let mut rng = fastrand::Rng::with_seed(0xcac4e);
    for bounded in [false, true] {
        for _ in 0..32 {
            let requests = record(&mut rng, bounded).await;
            check_wire(&requests, "input", |r| {
                let body = openai.build_body(r, true).unwrap();
                assert_eq!(body["prompt_cache_key"].as_str().unwrap().len(), 32);
                body
            });
            check_wire(&requests, "messages", |r| {
                claude.build_body(r, true).unwrap()
            });
        }
    }
}

#[test]
fn cache_scope_tracks_session_and_profile_across_runs() {
    let mut p = params(
        vec![],
        ModelMessage::user("private"),
        false,
        broadcast::channel(1).0,
    );
    assert_eq!(p.cache_scope().unwrap(), None);
    let run = |id| RunContext::chat(id, &crate::features::standard_snapshot());
    p.run_context = Some(run("first"));
    let first = p.cache_scope().unwrap().unwrap();
    p.run_context = Some(run("first"));
    assert_eq!(p.cache_scope().unwrap(), Some(first));
    p.run_context.as_mut().unwrap().profile_revision += 1;
    assert_ne!(p.cache_scope().unwrap(), Some(first));
    p.run_context = Some(run("second"));
    assert_ne!(p.cache_scope().unwrap(), Some(first));
}

#[tokio::test]
async fn nested_schema_key_order_cannot_change_the_wire_head() {
    let mut request = record(&mut fastrand::Rng::with_seed(42), false)
        .await
        .remove(0);
    let openai = OpenAiResponsesModel::openai(None, "test".into(), "mock".into(), None).unwrap();
    let claude = AnthropicModel::new(None, "test".into(), "mock".into(), None).unwrap();
    let render = |request: &ModelRequest| {
        [
            openai.build_body(request, true).unwrap(),
            claude.build_body(request, true).unwrap(),
        ]
        .map(|body| serde_json::to_vec(&body).unwrap())
    };
    request.tools[0].parameters = json!({
        "type":"object", "properties":{"x":{"anyOf":[{"type":"string","enum":["b","a"]}]}}
    });
    let first = render(&request);
    request.tools[0].parameters = json!({
        "properties":{"x":{"anyOf":[{"enum":["b","a"],"type":"string"}]}}, "type":"object"
    });
    assert_eq!(first, render(&request));
    request.tools[0].parameters["properties"]["x"]["anyOf"][0]["enum"] = json!(["a", "b"]);
    for (before, after) in first.iter().zip(render(&request)) {
        assert_ne!(before, &after, "array order is significant");
    }
}
