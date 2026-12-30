use super::*;
use miumiu_core::profiles::standard_snapshot;
use mmdb::CommitCursor;
use std::path::Path;

// Fault injectors intercept session batches only.
macro_rules! auxiliary_writes {
    ($store:ident) => {
        fn expire(
            &self,
            sessions: &[(miumiu_core::session::SessionId, u64)],
            at_ms: u64,
        ) -> Result<CommitCursor, StoreError> {
            self.$store.expire(sessions, at_ms)
        }
        fn commit_memory(
            &self,
            mutation: &mmdb::store::memory::Mutation,
            now_ms: u64,
        ) -> Result<(Option<CommitCursor>, mmdb::store::memory::Applied), StoreError> {
            self.$store.commit_memory(mutation, now_ms)
        }
        fn commit_title(
            &self,
            id: miumiu_core::session::SessionId,
            title: Option<&str>,
        ) -> Result<CommitCursor, StoreError> {
            self.$store.commit_title(id, title)
        }
        fn commit_setting(
            &self,
            key: SettingKey,
            expected: u64,
            value: Option<&serde_json::Value>,
        ) -> Result<(CommitCursor, u64), StoreError> {
            self.$store.commit_setting(key, expected, value)
        }
    };
}

mod wire;
mod writer;

fn ask_mode(mode: EffectiveMode) -> Asked {
    Asked {
        runtime: Some(mode.runtime),
        interaction: Some(mode.interaction),
    }
}

fn chat(cwd: &Path) -> OpenSession {
    OpenSession {
        agent: AgentRef::Builtin {
            route: "local".into(),
        },
        project: None,
        cwd: cwd.to_owned(),
        agents_files: Vec::new(),
        mode: EffectiveMode::default(),
        features: standard_snapshot(),
        model: Model {
            id: "mock-model".into(),
            reasoning_effort: None,
        },
        system: "Test instructions".into(),
        disclose_memory: false,
    }
}

use crate::llm::providers::mock::MockModel;

struct TestClock;

impl Clock for TestClock {
    fn now_ms(&self) -> u64 {
        500
    }
}

fn drivers(cwd: &Path, model: MockModel) -> Drivers {
    use crate::tools::{host::SnapshotHost, registry::ToolRegistry};
    let snapshot = ToolRegistry::new().snapshot(Default::default(), &standard_snapshot());
    use miumiu_core::permission::{RuntimeMode, RuntimeModes};
    let modes = DriverModes::Runtime(RuntimeModes::of(&RuntimeMode::ALL));
    Drivers {
        alignment: Arc::new(crate::memory::FactCard),
        modes: Arc::new(ModePolicy {
            bound: Bound::ceiling(RuntimeMode::FullAccess),
            builtin: modes,
            external: [("peer".into(), modes)].into(),
        }),
        external: Default::default(),
        tools: Arc::new(SnapshotHost::new(cwd.to_owned(), snapshot)),
        model: Arc::new(model),
        clock: Arc::new(TestClock),
        turn_limits: Default::default(),
        input_tokens: Arc::new(|_| Ok(128_000)),
    }
}

impl Kernel {
    pub(crate) async fn inject_read_failure(&self) {
        let result: Result<()> = self.reader.read(|_| {
            Err(StoreError::Io(std::io::Error::other("injected read failure")).into())
        }).await;
        assert!(matches!(result, Err(Error::Store(StoreError::Io(_)))));
    }
}

/// An I/O failure can land on either side of the durability boundary.
struct FaultStore {
    inner: mmdb::Store,
    fail: Box<dyn Fn(&[ChangeSet]) -> bool + Send + Sync>,
    after_write: bool,
}

impl Store for FaultStore {
    auxiliary_writes!(inner);

    fn purge(&self, sessions: &[(SessionId, u64)]) -> Result<CommitCursor, StoreError> {
        self.inner.purge(sessions)
    }

    fn snapshot(&self) -> mmdb::ReadView {
        self.inner.snapshot()
    }

    fn commit_tree(&self, batch: &[ChangeSet]) -> Result<CommitCursor, StoreError> {
        if !(self.fail)(batch) {
            return self.inner.commit_tree(batch);
        }
        if self.after_write {
            self.inner.commit_tree(batch)?;
        }
        Err(StoreError::Io(std::io::Error::other(
            "injected store failure",
        )))
    }
}

mod acp;
mod approvals;
mod cancel;
mod capabilities;
mod child_restart;
mod children;
mod compaction;
mod control;
mod crash;
mod delegation;
mod external;
mod history;
mod inbox;
mod memory;
mod recovery;
mod restart;
mod results;
mod turns;

use miumiu_core::{
    decide::{Completion, WhenBusy},
    entry::{Author, Entry, Execution, Part, Record},
    session::ToolDefinition,
    tool::ToolEffectContract,
};
use ports::{Invocation, ToolOffer};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn input(text: &str, when_busy: WhenBusy) -> Submission {
    Submission {
        receipt: ReceiptId(Uuid::now_v7()),
        author: Author::Owner,
        parts: vec![Part::Text(text.into())],
        reply_to: None,
        self_contained: false,
        when_busy,
        budget: Default::default(),
    }
}

async fn through_turn(watch: &mut Watch, end: u64) -> Vec<Record> {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let mut records = vec![];
        loop {
            let page = watch.next().await.unwrap();
            if let Some(previous) = page.previous {
                assert_eq!(page.records[0].seq, previous + 1);
            }
            let done = page
                .records
                .iter()
                .any(|record| record.turn == end && matches!(record.entry, Entry::TurnEnd { .. }));
            records.extend(page.records);
            if done {
                return records;
            }
        }
    })
    .await
    .expect("turn did not settle")
}

#[derive(Default)]
struct Echo {
    entered: Notify,
    release: Notify,
    cancelled: Notify,
    calls: std::sync::Mutex<Vec<String>>,
    effect: ToolEffectContract,
}

impl Echo {
    fn read() -> Self {
        Self {
            effect: ToolEffectContract::read_only(),
            ..Default::default()
        }
    }
}

#[async_trait::async_trait]
impl ToolHost for Echo {
    fn snapshot(&self, _: &SessionSpec) -> anyhow::Result<Vec<ToolOffer>> {
        Ok(vec![ToolOffer {
            definition: ToolDefinition {
                name: "echo".into(),
                description: "Echo a string".into(),
                parameters: serde_json::json!({"type":"object","properties":{"text":{"type":"string"}}}),
            },
            effect: self.effect,
            execution: Execution::Builtin,
            revision: "script-1".into(),
        }])
    }

    async fn invoke(&self, call: Invocation<'_>, stop: CancellationToken) -> Completion {
        let text = call.arguments["text"].as_str().unwrap().to_string();
        self.calls.lock().unwrap().push(text.clone());
        if text == "uncertain" {
            return Completion::EffectUnknown;
        }
        if text == "drain" {
            self.entered.notify_one();
            stop.cancelled().await;
            self.cancelled.notify_one();
            self.release.notified().await;
            return Completion::Ok("settled".into());
        }
        if text == "block" {
            self.entered.notify_one();
            tokio::select! {
                _ = stop.cancelled() => {
                    self.cancelled.notify_one();
                    return Completion::Interrupted;
                }
                _ = self.release.notified() => {}
            }
        }
        Completion::Ok(text)
    }
}
