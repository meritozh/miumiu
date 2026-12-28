//! Shared prefix assertions against both production encoders.
use super::{anthropic::AnthropicModel, openai_responses::OpenAiResponsesModel};
use miumiu_core::model::{ModelMessage, ModelRequest};
use serde_json::{json, Value};

// The JSON envelope isn't itself appendable. Compare all fixed fields and the
// serialized input sequence. Check BP2 and BP3 before removing these wire
// markers, which advance at turn and step boundaries respectively.
fn prefix(mut body: Value, field: &str, history: &[ModelMessage]) -> (Vec<u8>, Vec<Vec<u8>>) {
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
        // Anthropic puts consecutive tool results in one user message.
        // BP2 is at the end of the last historical role group, even
        // when the core projected several results as separate messages.
        let groups = history
            .chunk_by(|a, b| std::mem::discriminant(a) == std::mem::discriminant(b))
            .count();
        if groups > 0 {
            check_marker(groups - 1);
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
                &request.messages[..request.history_len],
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

pub(crate) fn check_encoders(requests: &[ModelRequest]) {
    let openai = OpenAiResponsesModel::new("http://localhost".into(), None, "mock".into()).unwrap();
    let claude = AnthropicModel::new("http://localhost".into(), None, "mock".into()).unwrap();
    check_wire(requests, "input", |r| {
        let body = openai.build_body(r, true).unwrap();
        assert_eq!(body["prompt_cache_key"].as_str().unwrap().len(), 32);
        body
    });
    check_wire(requests, "messages", |r| {
        claude.build_body(r, true).unwrap()
    });
}
