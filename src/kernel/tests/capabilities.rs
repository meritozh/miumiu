use super::*;
use miumiu_core::{capabilities::ToolState, permission::InteractionMode};
use std::sync::Mutex;

struct LiveTools(Mutex<Option<Vec<ToolOffer>>>);

#[async_trait::async_trait]
impl ToolHost for LiveTools {
    fn snapshot(&self, spec: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>> {
        assert!(matches!(spec.agent, AgentRef::Builtin { .. }));
        self.0
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("workspace unavailable"))
    }

    async fn invoke(&self, _: Invocation<'_>, _: CancellationToken) -> Completion {
        panic!("inspecting capabilities must never run a tool")
    }
}

fn offer(name: &str) -> ToolOffer {
    ToolOffer {
        definition: ToolDefinition {
            name: name.into(),
            description: "original".into(),
            parameters: serde_json::json!({"type":"object"}),
        },
        effect: if name == "write" {
            ToolEffectContract::non_idempotent_write()
        } else {
            ToolEffectContract::read_only()
        },
        execution: Execution::Builtin,
        revision: "1".into(),
    }
}

#[tokio::test]
async fn capabilities_compare_the_open_head_with_live_offers_and_the_current_mode() {
    let dir = tempfile::tempdir().unwrap();
    let tools = Arc::new(LiveTools(Mutex::new(Some(vec![
        offer("read"),
        offer("write"),
        offer("changed"),
        offer("gone"),
    ]))));
    let kernel = Kernel::start(
        mmdb::Store::create(dir.path().join("store")).unwrap(),
        Drivers {
            tools: tools.clone(),
            ..drivers(dir.path(), MockModel::default())
        },
    )
    .unwrap();
    let id = kernel.open(chat(dir.path())).await.unwrap();
    let mut changed = offer("changed");
    changed.definition.description = "new".into();
    *tools.0.lock().unwrap() = Some(vec![offer("read"), offer("write"), changed, offer("added")]);
    let plan = EffectiveMode {
        interaction: InteractionMode::Plan,
        ..EffectiveMode::default()
    };
    kernel.change_mode(id, ask_mode(plan)).await.unwrap();
    let (row, table) = kernel.tool_table(id).await.unwrap();
    assert_eq!(row.mode.interaction, InteractionMode::Plan);
    assert!(table.bound());
    let rows = table
        .rest()
        .into_iter()
        .map(|r| (r.name, r.state))
        .collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            ("added".into(), ToolState::NextSession),
            ("changed".into(), ToolState::Changed),
            ("gone".into(), ToolState::Unavailable),
            ("read".into(), ToolState::Callable),
            ("write".into(), ToolState::RefusedByMode),
        ]
    );

    *tools.0.lock().unwrap() = None;
    let (_, table) = kernel.tool_table(id).await.unwrap();
    assert!(!table.bound());
    let rows = table.rest();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r.state == ToolState::Unavailable));

    let mut external = chat(dir.path());
    external.agent = AgentRef::External {
        profile: "peer".into(),
    };
    let peer = kernel.open(external).await.unwrap();
    assert!(kernel.tool_table(peer).await.unwrap().1.rest().is_empty());
    kernel.shutdown().await.unwrap();
}
