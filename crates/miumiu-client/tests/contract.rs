use miumiu_client::*;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

fn round_trip<T: DeserializeOwned + Serialize>(value: &Value) -> T {
    let decoded: T = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), *value);
    decoded
}

#[test]
fn desktop_command_and_frame_views_round_trip() {
    let wire: Value = serde_json::from_str(include_str!("../fixtures/desktop.json")).unwrap();
    assert!(round_trip::<MemoryQuery>(&wire["memoryReview"]).review);
    let page = round_trip::<MemoryPage>(&wire["memoryPage"]);
    let confirm = round_trip::<ConfirmMemory>(&wire["confirmMemory"]);
    assert_eq!(page.memories[0].revision, confirm.expected_revision);
    let undo = round_trip::<UndoMerge>(&wire["undoMerge"]);
    assert_eq!(undo.expected_revision, confirm.expected_revision + 1);
    let bootstrap = round_trip::<Bootstrap>(&wire["bootstrap"]);
    assert_eq!(bootstrap.magpie.models[0].reasoning[1].as_str(), "xhigh");
    assert_eq!(bootstrap.runtime_modes, miumiu_core::permission::RuntimeMode::ALL);
    round_trip::<ForkRequest>(&json!({"session":wire["snapshot"]["data"]["head"]["id"],"at":null}));
    round_trip::<ModeChange>(&json!({
        "kind":"needsBranch","mode":wire["snapshot"]["data"]["head"]["ceiling"]
    }));
    round_trip::<Open>(&wire["open"]);
    round_trip::<Input>(&wire["input"]);
    round_trip::<GateCommand>(&wire["answer"]);
    round_trip::<Entry>(&wire["configOptions"]);
    round_trip::<Entry>(&wire["declinedVerdict"]);
    let snapshot = round_trip::<SessionFrame>(&wire["snapshot"]);
    let delta = round_trip::<SessionFrame>(&wire["delta"]);
    let inbox = round_trip::<InboxFrame>(&wire["inbox"]);
    assert!(snapshot.is_snapshot() && inbox.is_snapshot());
    assert_eq!(delta.previous, Some(snapshot.cursor));
    assert_eq!(delta.data.entries.last().unwrap().seq, delta.cursor);
    assert_eq!(inbox.data.gates[0].session, snapshot.data.head.unwrap().id);
    assert!(serde_json::from_value::<InputPart>(json!({"kind":"media","blob":"private"})).is_err());
    assert!(serde_json::from_value::<Title>(json!({"projectId":"move"})).is_err());
    assert!(serde_json::from_value::<Title>(json!({})).is_err());
    assert!(round_trip::<Title>(&json!({"title":null})).title.is_none());
    assert!(
        serde_json::from_value::<GateCommand>(json!({"kind":"answer","answer":"accept"})).is_err()
    );
}
