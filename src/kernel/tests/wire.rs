//! M1 at the provider boundary, including the transition to a new turn
//! after a multi-call response and an MMDB close/reopen.
use super::*;
use crate::llm::providers::{mock::MockStreamEvent as Mock, wire::check_encoders};
use miumiu_core::{
    entry::{ModelItem, Outcome},
    llm::ReasoningEffort,
    model::{ModelMessage, UserContent},
};
use serde_json::json;

#[tokio::test]
async fn m1_both_encoders_keep_the_prefix_across_steps_turns_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let echo = Arc::new(Echo::read());
    let mut rng = fastrand::Rng::with_seed(0x6d31);
    let mut script = Vec::new();
    let mut turns = Vec::new();
    for turn in 0..5 {
        let steps = [2, 0, 1, 3, 1][turn];
        let start = script.len();
        for step in 0..steps {
            let mut reply = vec![Mock::text(format!("检查 {turn}.{step}"))];
            for index in 0..=rng.usize(1..=2) {
                let value = if (turn, step, index) == (0, 0, 0) {
                    "界".repeat(1600)
                } else {
                    format!("\n\"{} {turn}.{step}.{index}", rng.u64(..))
                };
                reply.push(Mock::tool_call(
                    format!("call_{turn}_{step}_{index}"),
                    "echo",
                    json!({"text":value}),
                ));
            }
            script.push(reply);
        }
        script.push(vec![Mock::text(format!("answer {turn}"))]);
        turns.push(start..script.len());
    }
    let model = MockModel::from_stream_turns(script);
    let mut kernel = Kernel::start(
        mmdb::Store::create(&root).unwrap(),
        Drivers {
            tools: echo.clone(),
            ..drivers(dir.path(), model.clone())
        },
    )
    .unwrap();
    let mut spec = chat(dir.path());
    use miumiu_core::alignment::{FactClass, Scope, CARD_HEADER};
    let fact = kernel.remember(Uuid::now_v7(), FactClass::Personal, Scope::Global, "A frozen card".into()).await.unwrap();
    let expected = format!("Test instructions\n\n{CARD_HEADER}\n- [stated] ({:08x}) A frozen card (since 1970-01-01)", fact.id.as_u128() as u32);
    spec.disclose_memory = true;
    spec.model.reasoning_effort = Some(ReasoningEffort::Medium);
    let id = kernel.open(spec).await.unwrap();
    let mut after = 0;
    for (turn, range) in turns.iter().enumerate() {
        let question = format!("question {turn}");
        kernel
            .submit(id, input(&question, WhenBusy::Reject))
            .await
            .unwrap();
        let log = through_turn(&mut kernel.watch(id, Some(after)), turn as u64 + 1).await;
        assert!(matches!(
            log.last().unwrap().entry,
            Entry::TurnEnd {
                outcome: Outcome::Completed,
                ..
            }
        ));
        after = log.last().unwrap().seq;
        let calls: Vec<_> = log
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::Model { items, .. } => Some(items.iter().filter_map(|item| match item {
                    ModelItem::ToolCall { call, .. } => Some(*call),
                    _ => None,
                })),
                _ => None,
            })
            .flatten()
            .collect();
        let attempts: Vec<_> = log
            .iter()
            .filter_map(|r| match &r.entry {
                Entry::Intent(intent) => {
                    assert_eq!(intent.key.unwrap().0.get_version_num(), 7);
                    Some(intent.call)
                }
                _ => None,
            })
            .collect();
        let released: Vec<_> = log
            .iter()
            .filter_map(|r| match r.entry {
                Entry::Outcome {
                    call, attempt: 1, ..
                } => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(calls, attempts);
        assert_eq!(calls, released);
        let requests = model.requests();
        assert_eq!(requests.len(), range.end);
        let first = &requests[range.start];
        assert_eq!(first.messages[first.history_len].text_estimate(), question);
        for request in &requests[range.clone()] {
            assert_eq!(request.history_len, first.history_len);
            assert_eq!(
                request.system.as_deref(),
                Some(expected.as_str())
            );
            assert_eq!(request.model, "mock-model");
            assert_eq!(request.reasoning_effort, Some(ReasoningEffort::Medium));
            assert_eq!(request.tools[0].name, "echo");
        }
        if turn == 1 {
            kernel = kernel.reopen(root.clone()).await.unwrap();
        }
    }
    let requests = model.requests();
    assert_eq!(requests.len(), 12);
    let ModelMessage::User { content } = &requests[1].messages[2] else {
        panic!("expected result")
    };
    assert!(matches!(&content[0], UserContent::ToolResult { id, .. } if id == "call_0_0_0"));
    let text = requests[1].messages[2].text_estimate();
    assert!(text.contains("[blob:") && text.len() < 4096);
    check_encoders(&requests);
    kernel.shutdown().await.unwrap();
}
