//! Explicit acceptance helpers for running a fixed old binary against copies.
//! They never run in normal test suites or against the user's default root.
use super::*;
use crate::{
    memory::paths::RuntimePaths,
    tools::sandbox::{Sandbox, SandboxLimits},
};

#[test]
#[ignore = "A6 acceptance helper; requires a new MIUMIU_A6_COMPATIBILITY_ROOT"]
fn export_queued_compatibility_fixture() {
    let root = std::path::PathBuf::from(
        std::env::var_os("MIUMIU_A6_COMPATIBILITY_ROOT").expect("explicit fixture root"),
    );
    assert!(root.is_absolute());
    std::fs::create_dir(&root).expect("fixture root must not already exist");
    let paths = RuntimePaths::resolve(root.to_str().unwrap());
    paths.bootstrap_directories().unwrap();
    let corpus = root.join("corpus");
    std::fs::create_dir(&corpus).unwrap();
    std::fs::write(
        corpus.join("source.txt"),
        "A6 固定公开资料：研究任务的排队状态。\n",
    )
    .unwrap();
    let state = Arc::new(RuntimeStore::open(&paths.runtime_store_dir).unwrap());
    let database = Arc::new(MemoryDatabase::create_context(&paths.memory_store_dir).unwrap());
    let engine = Arc::new(WorkEngine::new(state.clone(), database, "local-user").unwrap());
    let runtime = crate::work::WorkRuntime::new(
        engine.clone(),
        Sandbox::new(root.clone(), SandboxLimits::default()).unwrap(),
    );
    runtime.open_admission();
    let receipt = runtime
        .create(
            crate::features::research_profile().snapshot().unwrap(),
            crate::work::WorkCreateRequest {
                operation_id: OperationId::new(),
                related_work: None,
                related_artifacts: vec![],
                spec: crate::work::ResearchSpec {
                    personal_goal: None,
                    harness: Default::default(),
                    coding: None,
                    goal: "阅读获准目录中的固定公开资料并形成报告；保持排队，供旧版本兼容演练。"
                        .into(),
                    constraints: vec![],
                    requirements: vec!["报告引用固定原文".into()],
                    directories: vec![corpus],
                    web_origins: vec![],
                    completion: CompletionPolicy::HumanReview,
                    budget: WorkBudget {
                        max_model_calls: Some(8),
                        ..Default::default()
                    },
                },
            },
        )
        .unwrap();
    let WorkQueryResult::Work(view) = engine.query(WorkQuery::Get(receipt.work_id)).unwrap() else {
        panic!("work view");
    };
    assert_eq!(view.phase, WorkPhase::Queued);
    assert!(view.active_run.is_none());
    assert!(crate::runtime::run::RunEngine::new(state.clone())
        .list_runs(10)
        .unwrap()
        .is_empty());
    std::fs::write(root.join("fixture.json"), serde_json::to_vec_pretty(&serde_json::json!({"receipt":receipt,"work":view,"run_count":0,"driver_started":false})).unwrap()).unwrap();
    state.state().confirm_durable().unwrap();
    println!("queued fixture: {}", root.display());
}

#[test]
#[ignore = "A6 acceptance helper; requires explicit closed root, namespaces and output"]
fn inspect_compatibility_state() {
    let root = std::path::PathBuf::from(
        std::env::var_os("MIUMIU_A6_COMPATIBILITY_ROOT").expect("explicit closed root"),
    );
    let output = std::path::PathBuf::from(
        std::env::var_os("MIUMIU_A6_STATE_OUTPUT").expect("explicit output"),
    );
    let list = std::env::var_os("MIUMIU_A6_NAMESPACES_FILE").expect("explicit namespace list");
    assert!(root.is_absolute() && output.is_absolute() && !output.exists());
    let namespaces: Vec<String> = serde_json::from_slice(&std::fs::read(list).unwrap()).unwrap();
    let paths = RuntimePaths::resolve(root.to_str().unwrap());
    assert!(std::path::Path::new(&paths.runtime_store_dir).is_dir());
    let state = RuntimeStore::open(&paths.runtime_store_dir).unwrap();
    let mut captured = std::collections::BTreeMap::new();
    for namespace in namespaces {
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let page = state
                .state()
                .scan_page_after(&namespace, "", after.as_deref(), 100, 200)
                .unwrap();
            rows.extend(page.entries);
            assert!(rows.len() <= 100_000, "acceptance snapshot limit");
            after = page.next_after;
            if after.is_none() {
                break;
            }
        }
        captured.insert(namespace, rows);
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .unwrap();
    serde_json::to_writer_pretty(&mut file, &captured).unwrap();
    file.sync_all().unwrap();
}
