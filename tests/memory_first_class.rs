use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use miumiu::memory::semantic::{
    ForgetOutcome, MemoryOperationContext, MemorySource, RememberAction, RetentionPolicy,
};
use miumiu::memory::store::MemoryStore;
use miumiu::memory::types::{
    JudgeScores, MemoryCandidate, MemoryKind, MemoryRecord, MemoryStatus, MemoryTier,
};
use mmdb::core::{Edge, MemoryState, NodeKind};
use mmdb::{
    AgentClient, AgentRequest, AgentResponse, ClientFuture, ClientRegistry, Database, DreamProfile,
    MaintenanceTrigger, MemoryProfile, NodeBuilder,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Notify;
use ulid::Ulid;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvalCase {
    id: String,
    locale: String,
    writes: Vec<String>,
    query: String,
    must_include: String,
    memory_key: Option<String>,
    expected_active: usize,
    expected_mentions: i64,
}

struct BlockingDreamClient {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl AgentClient for BlockingDreamClient {
    fn call<'a>(&'a self, request: AgentRequest) -> ClientFuture<'a, AgentResponse> {
        let entered = Arc::clone(&self.entered);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let source = request.payload["sources"][0]["id"].clone();
            entered.notify_one();
            release.notified().await;
            Ok(AgentResponse {
                payload: json!({
                    "nodes": [{
                        "temporary_id": "summary",
                        "kind": "Fact",
                        "content": {"Text": "complete maintenance fact"},
                        "source_citations": [source],
                        "metadata": {}
                    }],
                    "edges": [],
                    "supersede": [],
                    "explanation": "test lifecycle serialization"
                }),
            })
        })
    }
}

fn scores() -> JudgeScores {
    JudgeScores {
        importance_score: 0.7,
        core_identity_score: 0.3,
        contradiction_risk: 0.1,
        confidence: 0.8,
    }
}

fn candidate(content: &str, memory_key: Option<&str>) -> MemoryCandidate {
    let mut metadata = HashMap::new();
    if let Some(memory_key) = memory_key {
        metadata.insert("memory_key".to_string(), json!(memory_key));
    }
    MemoryCandidate {
        content: content.to_string(),
        summary: None,
        kind: MemoryKind::User,
        source_type: "test".to_string(),
        source_session_id: Some("eval".to_string()),
        metadata,
    }
}

fn record(id: &str, content: &str, last_seen_at_ts: i64) -> MemoryRecord {
    MemoryRecord {
        memory_id: id.to_string(),
        kind: MemoryKind::User,
        content: content.to_string(),
        summary: None,
        memory_key: None,
        content_fingerprint: None,
        evidence_event_ids: Vec::new(),
        merged_memory_ids: Vec::new(),
        tier: MemoryTier::Short,
        status: MemoryStatus::Active,
        source_type: "test".to_string(),
        importance_score: 0.4,
        core_identity_score: 0.1,
        mention_count: 1,
        reuse_count: 0,
        confidence: 0.7,
        stability_score: 0.4,
        contradiction_risk: 0.0,
        first_seen_at_ts: last_seen_at_ts,
        last_seen_at_ts,
        last_used_at_ts: None,
        origin_event_id: None,
    }
}

async fn episode_at(db: &Database, content: &str, created_at_ms: i64) -> String {
    db.ingest(
        NodeBuilder::new(NodeKind::Episode)
            .text(content)
            .created_at(created_at_ms)
            .build(),
    )
    .await
    .unwrap()
    .node_id
    .to_string()
}

#[tokio::test(flavor = "current_thread")]
async fn maintenance_holds_semantic_lock_while_dream_client_is_blocked() {
    let temp = tempfile::tempdir().unwrap();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let clients = ClientRegistry::new();
    clients
        .register_agent(
            "blocking-dream-client",
            Arc::new(BlockingDreamClient {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
        )
        .unwrap();
    let profile = MemoryProfile {
        version: 1,
        revision: 1,
        embedding_profiles: Vec::new(),
        dreamer: Some(DreamProfile {
            id: "test-dream".to_string(),
            revision: "r1".to_string(),
            client_id: "blocking-dream-client".to_string(),
            agent_id: "test-agent".to_string(),
            model_id: "test-model".to_string(),
            prompt_version: "v1".to_string(),
            response_schema: json!({"type": "object"}),
            turn_end_threshold: 32,
            max_nodes: 128,
            max_input_bytes: 256 * 1024,
        }),
        lawyer: None,
    };
    let db = Arc::new(
        Database::builder(temp.path())
            .clients(clients)
            .profile(profile)
            .build()
            .unwrap(),
    );
    db.insert(
        NodeBuilder::new(NodeKind::Episode)
            .text("maintenance lifecycle source")
            .build(),
    )
    .unwrap();
    let store = Arc::new(MemoryStore::new(db));

    let maintenance_store = Arc::clone(&store);
    let maintenance = tokio::spawn(async move {
        maintenance_store
            .maintain(MaintenanceTrigger::Manual, Default::default())
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
        .await
        .expect("dream client should be entered");

    let (recall_started_tx, recall_started_rx) = tokio::sync::oneshot::channel();
    let recall_store = Arc::clone(&store);
    let recall = tokio::spawn(async move {
        let _ = recall_started_tx.send(());
        recall_store
            .recall_memories("complete maintenance fact", 5, None)
            .await
    });
    recall_started_rx.await.unwrap();
    tokio::task::yield_now().await;
    assert!(
        !recall.is_finished(),
        "recall must wait for the complete maintenance lifecycle"
    );

    release.notify_one();
    let run = maintenance.await.unwrap().unwrap().unwrap();
    let recalled = recall.await.unwrap().unwrap();
    assert_eq!(run.created_ids.len(), 1);
    assert!(recalled
        .memories
        .iter()
        .any(|memory| memory.node_id == run.created_ids[0].to_string()));
}

#[tokio::test]
async fn eval_corpus_recalls_multilingual_facts_and_reinforces_duplicates() {
    let cases: Vec<EvalCase> =
        serde_json::from_str(include_str!("fixtures/memory_eval.json")).unwrap();

    for case in cases {
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
        let mut stable_id = None;
        for (index, write) in case.writes.iter().enumerate() {
            let episode = store
                .write_episode(write, &case.id, &format!("turn-{index}"))
                .await
                .unwrap();
            let outcome = store
                .remember_candidate(
                    &candidate(write, case.memory_key.as_deref()),
                    &scores(),
                    &case.id,
                    Some(&episode),
                )
                .await
                .unwrap();
            if let Some(stable_id) = &stable_id {
                assert_eq!(&outcome.memory_id, stable_id, "case {}", case.id);
                assert_eq!(outcome.action, RememberAction::Reinforced);
            } else {
                stable_id = Some(outcome.memory_id);
                assert_eq!(outcome.action, RememberAction::Created);
            }
        }

        let active = store.list_all_active().await.unwrap();
        assert_eq!(active.len(), case.expected_active, "case {}", case.id);
        assert_eq!(
            active[0].mention_count, case.expected_mentions,
            "case {}",
            case.id
        );
        let provenance = store
            .db()
            .neighbours_out(active[0].memory_id.parse().unwrap(), Some("derived_from"))
            .unwrap();
        assert_eq!(provenance.len(), case.writes.len(), "case {}", case.id);

        let recalled = store.recall_memories(&case.query, 5, None).await.unwrap();
        assert!(
            recalled
                .memories
                .iter()
                .any(|memory| memory.content.contains(&case.must_include)),
            "case {} ({}) failed: {:?}",
            case.id,
            case.locale,
            recalled.memories
        );
    }
}

#[tokio::test]
async fn same_slot_correction_supersedes_without_overwriting_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
    let alice_episode = store
        .write_episode("My preferred name is Alice", "s", "t1")
        .await
        .unwrap();
    let alice = store
        .remember_candidate(
            &candidate("My preferred name is Alice", Some("user.preferred_name")),
            &scores(),
            "s",
            Some(&alice_episode),
        )
        .await
        .unwrap();
    let bob_episode = store
        .write_episode("My preferred name is Bob", "s", "t2")
        .await
        .unwrap();
    let bob = store
        .remember_candidate(
            &candidate("My preferred name is Bob", Some("user.preferred_name")),
            &scores(),
            "s",
            Some(&bob_episode),
        )
        .await
        .unwrap();

    assert_eq!(bob.action, RememberAction::Superseded);
    assert_eq!(bob.superseded_ids, vec![alice.memory_id.clone()]);
    assert_eq!(
        store
            .get_record(&alice.memory_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MemoryStatus::Superseded
    );
    let supersedes = store
        .db()
        .neighbours_out(bob.memory_id.parse().unwrap(), Some("supersedes"))
        .unwrap();
    assert_eq!(supersedes.len(), 1);
    assert_eq!(supersedes[0].dst, alice.memory_id.parse::<Ulid>().unwrap());

    let current = store
        .recall_memories("preferred name Bob", 5, None)
        .await
        .unwrap();
    assert!(current
        .memories
        .iter()
        .any(|memory| memory.content.contains("Bob")));
    assert!(!current
        .memories
        .iter()
        .any(|memory| memory.content.contains("Alice")));
}

#[tokio::test]
async fn delayed_older_writeback_cannot_replace_a_newer_correction() {
    let temp = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(temp.path()).unwrap());
    let store = MemoryStore::new(Arc::clone(&db));
    let older_episode = episode_at(&db, "My preferred name is Alice", 100).await;
    let newer_episode = episode_at(&db, "My preferred name is Bob", 200).await;

    let bob = store
        .remember_candidate(
            &candidate("My preferred name is Bob", Some("user.preferred_name")),
            &scores(),
            "ordering",
            Some(&newer_episode),
        )
        .await
        .unwrap();
    let delayed = store
        .remember_candidate(
            &candidate("My preferred name is Alice", Some("user.preferred_name")),
            &scores(),
            "ordering",
            Some(&older_episode),
        )
        .await
        .unwrap();

    assert_eq!(delayed.action, RememberAction::Superseded);
    assert_eq!(delayed.memory_id, bob.memory_id);
    assert_eq!(delayed.superseded_ids.len(), 1);
    assert_eq!(
        store
            .get_record(&delayed.superseded_ids[0])
            .await
            .unwrap()
            .unwrap()
            .status,
        MemoryStatus::Superseded
    );
    let active = store.list_all_active().await.unwrap();
    assert_eq!(active.len(), 1);
    assert!(active[0].content.contains("Bob"));
}

#[tokio::test]
async fn correction_retracts_memories_derived_from_the_old_claim() {
    let temp = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(temp.path()).unwrap());
    let store = MemoryStore::new(Arc::clone(&db));
    let alice_episode = episode_at(&db, "My preferred name is Alice", 100).await;
    let alice = store
        .remember_candidate(
            &candidate("My preferred name is Alice", Some("user.preferred_name")),
            &scores(),
            "correction",
            Some(&alice_episode),
        )
        .await
        .unwrap();
    let dream_id = db
        .ingest(
            NodeBuilder::new(NodeKind::Fact)
                .text("The user is called Alice")
                .metadata("dream_run_id", json!(Ulid::new()))
                .build(),
        )
        .await
        .unwrap()
        .node_id;
    db.add_edge(Edge {
        src: dream_id,
        dst: alice.memory_id.parse().unwrap(),
        label: "derived_from".to_string(),
        weight: 1.0,
        created_at_ms: 150,
        metadata: BTreeMap::new(),
        revision: 1,
        valid_from_ms: Some(150),
        valid_to_ms: None,
        evidence: vec![alice_episode.parse().unwrap()],
    })
    .unwrap();
    let bob_episode = episode_at(&db, "My preferred name is Bob", 200).await;

    store
        .remember_candidate(
            &candidate("My preferred name is Bob", Some("user.preferred_name")),
            &scores(),
            "correction",
            Some(&bob_episode),
        )
        .await
        .unwrap();

    assert_eq!(
        db.get(dream_id).unwrap().unwrap().state,
        MemoryState::Retracted
    );
    assert!(!store
        .recall_memories("Alice", 10, None)
        .await
        .unwrap()
        .memories
        .iter()
        .any(|memory| memory.node_id == dream_id.to_string()));
}

#[tokio::test]
async fn dreamed_memory_usage_and_cascading_forget_survive_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store");
    let dream_id;
    let derived_id;
    {
        let db = Arc::new(Database::open(&path).unwrap());
        let store = MemoryStore::new(db.clone());
        let source_id: Ulid = store
            .write_episode("我最喜欢乌龙茶", "s", "t")
            .await
            .unwrap()
            .parse()
            .unwrap();
        dream_id = Ulid::new();
        db.ingest(
            NodeBuilder::new(NodeKind::Fact)
                .id(dream_id)
                .text("用户喜欢乌龙茶")
                .metadata("dream_run_id", json!(Ulid::new()))
                .metadata("source_citations", json!([source_id]))
                .build(),
        )
        .await
        .unwrap();
        db.add_edge(Edge {
            src: dream_id,
            dst: source_id,
            label: "derived_from".to_string(),
            weight: 1.0,
            created_at_ms: mmdb::now_ms(),
            metadata: BTreeMap::new(),
            revision: 1,
            valid_from_ms: Some(mmdb::now_ms()),
            valid_to_ms: None,
            evidence: vec![source_id],
        })
        .unwrap();
        derived_id = Ulid::new();
        db.ingest(
            NodeBuilder::new(NodeKind::Entity)
                .id(derived_id)
                .text("乌龙茶偏好")
                .metadata("dream_run_id", json!(Ulid::new()))
                .build(),
        )
        .await
        .unwrap();
        db.add_edge(Edge {
            src: derived_id,
            dst: dream_id,
            label: "derived_from".to_string(),
            weight: 1.0,
            created_at_ms: mmdb::now_ms(),
            metadata: BTreeMap::new(),
            revision: 1,
            valid_from_ms: Some(mmdb::now_ms()),
            valid_to_ms: None,
            evidence: vec![source_id],
        })
        .unwrap();

        let recalled = store
            .recall_memories(
                "喜欢什么茶",
                5,
                Some(&MemoryOperationContext {
                    actor: Some("test".to_string()),
                    session_id: Some("s".to_string()),
                    request_id: Some("t".to_string()),
                    reason: Some("model_context".to_string()),
                }),
            )
            .await
            .unwrap();
        let dream = recalled
            .memories
            .iter()
            .find(|memory| memory.node_id == dream_id.to_string())
            .unwrap();
        assert_eq!(dream.source, MemorySource::Dream);
        assert!(dream.provenance.contains(&source_id.to_string()));
        assert_eq!(db.access_stats(dream_id).unwrap().unwrap().access_count, 1);

        let forgotten: ForgetOutcome = store
            .forget_memory(
                &dream_id.to_string()[..10],
                &MemoryOperationContext {
                    actor: Some("test".to_string()),
                    reason: Some("user_forget".to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(forgotten.affected_ids.len(), 2);
    }

    let db = Arc::new(Database::open(&path).unwrap());
    let store = MemoryStore::new(db.clone());
    assert_eq!(
        db.get(dream_id).unwrap().unwrap().state,
        MemoryState::Retracted
    );
    assert_eq!(
        db.get(derived_id).unwrap().unwrap().state,
        MemoryState::Retracted
    );
    assert_eq!(db.access_stats(dream_id).unwrap().unwrap().access_count, 1);
    assert!(store
        .recall_memories("乌龙茶", 10, None)
        .await
        .unwrap()
        .memories
        .is_empty());
}

#[tokio::test]
async fn retention_promotes_usage_and_retracts_only_eligible_memory() {
    let temp = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
    let now = 200 * 24 * 60 * 60 * 1_000_i64;

    let stale = record("stale", "I prefer a transient color", 1);
    store.upsert_record(&stale).await.unwrap();
    let mut identity = record("identity", "My name is Miu", 1);
    identity.importance_score = 0.99;
    identity.core_identity_score = 0.99;
    store.upsert_record(&identity).await.unwrap();
    let recent = record("recent", "I prefer jasmine tea", now - 1_000);
    store.upsert_record(&recent).await.unwrap();

    let usage_context = MemoryOperationContext {
        actor: Some("test".to_string()),
        reason: Some("model_context".to_string()),
        ..Default::default()
    };
    store
        .recall_memories("jasmine tea", 5, Some(&usage_context))
        .await
        .unwrap();
    store
        .recall_memories("jasmine tea", 5, Some(&usage_context))
        .await
        .unwrap();

    let report = store
        .apply_retention(
            now,
            &RetentionPolicy {
                short_ttl_ms: 30 * 24 * 60 * 60 * 1_000,
                middle_ttl_ms: 180 * 24 * 60 * 60 * 1_000,
                dreamed_ttl_ms: 180 * 24 * 60 * 60 * 1_000,
                max_active_semantic_nodes: 10,
            },
            &MemoryOperationContext {
                actor: Some("test".to_string()),
                reason: Some("retention".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert!(report.retracted_ids.contains(&"stale".to_string()));
    assert_eq!(
        store.get_record("stale").await.unwrap().unwrap().status,
        MemoryStatus::Pruned
    );
    assert_eq!(
        store.get_record("identity").await.unwrap().unwrap().status,
        MemoryStatus::Active
    );
    let recent = store.get_record("recent").await.unwrap().unwrap();
    assert!(recent.reuse_count >= 2);
    assert_eq!(recent.tier, MemoryTier::Middle);
    assert!(recent.last_used_at_ts.is_some());
}

#[tokio::test]
async fn retention_quota_bounds_low_signal_growth() {
    let temp = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
    for index in 0..5 {
        store
            .upsert_record(&record(
                &format!("quota-{index}"),
                &format!("I prefer test value {index}"),
                index + 1,
            ))
            .await
            .unwrap();
    }

    let report = store
        .apply_retention(
            100,
            &RetentionPolicy {
                short_ttl_ms: 10_000,
                middle_ttl_ms: 20_000,
                dreamed_ttl_ms: 20_000,
                max_active_semantic_nodes: 2,
            },
            &MemoryOperationContext {
                actor: Some("test".to_string()),
                reason: Some("quota".to_string()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(report.retracted_ids.len(), 3);
    assert_eq!(store.list_all_active().await.unwrap().len(), 2);
    assert_eq!(report.protected_overflow, 0);
}

#[tokio::test]
async fn retention_counts_expired_derived_closure_before_quota_eviction() {
    let temp = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(temp.path()).unwrap());
    let store = MemoryStore::new(Arc::clone(&db));
    let now = 200 * 24 * 60 * 60 * 1_000_i64;
    let root_id = Ulid::new().to_string();
    let unrelated_id = Ulid::new().to_string();
    store
        .upsert_record(&record(&root_id, "expired source", 1))
        .await
        .unwrap();
    store
        .upsert_record(&record(&unrelated_id, "recent unrelated fact", now - 500))
        .await
        .unwrap();
    let derived_id = db
        .ingest(
            NodeBuilder::new(NodeKind::Fact)
                .text("recent dreamed descendant")
                .created_at(now - 1_000)
                .metadata("dream_run_id", json!(Ulid::new()))
                .build(),
        )
        .await
        .unwrap()
        .node_id;
    db.add_edge(Edge {
        src: derived_id,
        dst: root_id.parse().unwrap(),
        label: "derived_from".to_string(),
        weight: 1.0,
        created_at_ms: now - 900,
        metadata: BTreeMap::new(),
        revision: 1,
        valid_from_ms: Some(now - 900),
        valid_to_ms: None,
        evidence: Vec::new(),
    })
    .unwrap();

    let report = store
        .apply_retention(
            now,
            &RetentionPolicy {
                short_ttl_ms: 30 * 24 * 60 * 60 * 1_000,
                middle_ttl_ms: 180 * 24 * 60 * 60 * 1_000,
                dreamed_ttl_ms: 180 * 24 * 60 * 60 * 1_000,
                max_active_semantic_nodes: 1,
            },
            &MemoryOperationContext::default(),
        )
        .await
        .unwrap();

    assert!(report.retracted_ids.contains(&root_id));
    assert!(report.retracted_ids.contains(&derived_id.to_string()));
    assert!(!report.retracted_ids.contains(&unrelated_id));
    assert_eq!(
        store
            .get_record(&unrelated_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MemoryStatus::Active
    );
}

#[tokio::test]
async fn concurrent_writeback_serializes_reinforcement() {
    let temp = tempfile::tempdir().unwrap();
    let store = Arc::new(MemoryStore::new(Arc::new(
        Database::open(temp.path()).unwrap(),
    )));
    let mut writes = Vec::new();
    for index in 0..12 {
        let episode = store
            .write_episode("I prefer oolong tea", "parallel", &format!("turn-{index}"))
            .await
            .unwrap();
        let store = Arc::clone(&store);
        writes.push(tokio::spawn(async move {
            store
                .remember_candidate(
                    &candidate("I prefer oolong tea", Some("user.favorite_tea")),
                    &scores(),
                    "parallel",
                    Some(&episode),
                )
                .await
                .unwrap()
        }));
    }
    for write in writes {
        write.await.unwrap();
    }

    let active = store.list_all_active().await.unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].mention_count, 12);
    assert_eq!(active[0].evidence_event_ids.len(), 12);
}

#[tokio::test]
async fn legacy_slot_is_inferred_and_superseded() {
    let temp = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
    let old_id = Ulid::new().to_string();
    store
        .upsert_record(&record(&old_id, "My name is Alice", 1))
        .await
        .unwrap();

    let outcome = store
        .remember_candidate(
            &candidate("My name is Bob", Some("user.preferred_name")),
            &scores(),
            "upgrade",
            None,
        )
        .await
        .unwrap();

    assert_eq!(outcome.action, RememberAction::Superseded);
    assert_eq!(outcome.superseded_ids, vec![old_id.clone()]);
    assert_eq!(
        store.get_record(&old_id).await.unwrap().unwrap().status,
        MemoryStatus::Superseded
    );
}

#[tokio::test]
async fn retry_repairs_partial_correction_without_double_counting() {
    let temp = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
    let old_id = Ulid::new().to_string();
    let mut old = record(&old_id, "My preferred name is Alice", 1);
    old.memory_key = Some("user.preferred_name".to_string());
    store.upsert_record(&old).await.unwrap();

    let episode = store
        .write_episode("My preferred name is Bob", "retry", "turn")
        .await
        .unwrap();
    let new_id = Ulid::new().to_string();
    let mut partially_written = record(&new_id, "My preferred name is Bob", 2);
    partially_written.memory_key = Some("user.preferred_name".to_string());
    partially_written.content_fingerprint = Some(miumiu::memory::semantic::content_fingerprint(
        &partially_written.content,
    ));
    partially_written.origin_event_id = Some(episode.clone());
    partially_written.evidence_event_ids = vec![episode.clone()];
    store.upsert_record(&partially_written).await.unwrap();

    let outcome = store
        .remember_candidate(
            &candidate("My preferred name is Bob", Some("user.preferred_name")),
            &scores(),
            "retry",
            Some(&episode),
        )
        .await
        .unwrap();

    assert_eq!(outcome.memory_id, new_id);
    assert_eq!(outcome.action, RememberAction::Superseded);
    assert_eq!(outcome.mention_count, 1);
    assert_eq!(outcome.superseded_ids, vec![old_id.clone()]);
    assert_eq!(
        store.get_record(&old_id).await.unwrap().unwrap().status,
        MemoryStatus::Superseded
    );
}

#[tokio::test]
async fn legacy_exact_duplicates_merge_counts_and_provenance_once() {
    let temp = tempfile::tempdir().unwrap();
    let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
    let first_episode = store
        .write_episode("I prefer tea", "legacy", "one")
        .await
        .unwrap();
    let second_episode = store
        .write_episode("I prefer tea", "legacy", "two")
        .await
        .unwrap();
    let first_id = Ulid::new().to_string();
    let second_id = Ulid::new().to_string();
    let mut first = record(&first_id, "I prefer tea", 1);
    first.mention_count = 2;
    first.origin_event_id = Some(first_episode.clone());
    first.evidence_event_ids = vec![first_episode];
    let mut second = record(&second_id, "I prefer tea", 2);
    second.mention_count = 3;
    second.origin_event_id = Some(second_episode.clone());
    second.evidence_event_ids = vec![second_episode];
    store.upsert_record(&first).await.unwrap();
    store.upsert_record(&second).await.unwrap();
    let first_node_id = first_id.parse::<Ulid>().unwrap();
    let second_node_id = second_id.parse::<Ulid>().unwrap();
    for _ in 0..3 {
        store
            .db()
            .record_access([first_node_id], Default::default())
            .unwrap();
    }
    store
        .db()
        .record_access([second_node_id], Default::default())
        .unwrap();
    store
        .db()
        .record_access([second_node_id], Default::default())
        .unwrap();
    let dream_id = store
        .db()
        .ingest(
            NodeBuilder::new(NodeKind::Fact)
                .text("The user prefers tea")
                .metadata("dream_run_id", json!(Ulid::new()))
                .build(),
        )
        .await
        .unwrap()
        .node_id;
    let conflicting_id = store
        .db()
        .ingest(
            NodeBuilder::new(NodeKind::Fact)
                .text("The user avoids tea")
                .build(),
        )
        .await
        .unwrap()
        .node_id;
    store
        .db()
        .add_edge(Edge {
            src: dream_id,
            dst: second_node_id,
            label: "derived_from".to_string(),
            weight: 1.0,
            created_at_ms: mmdb::now_ms(),
            metadata: BTreeMap::new(),
            revision: 1,
            valid_from_ms: Some(mmdb::now_ms()),
            valid_to_ms: None,
            evidence: Vec::new(),
        })
        .unwrap();
    store
        .db()
        .add_edge(Edge {
            src: second_node_id,
            dst: conflicting_id,
            label: "contradicts".to_string(),
            weight: 1.0,
            created_at_ms: mmdb::now_ms(),
            metadata: BTreeMap::new(),
            revision: 1,
            valid_from_ms: Some(mmdb::now_ms()),
            valid_to_ms: None,
            evidence: Vec::new(),
        })
        .unwrap();
    let current_episode = store
        .write_episode("I prefer tea", "legacy", "three")
        .await
        .unwrap();

    let outcome = store
        .remember_candidate(
            &candidate("I prefer tea", None),
            &scores(),
            "legacy",
            Some(&current_episode),
        )
        .await
        .unwrap();

    assert_eq!(outcome.memory_id, first_id);
    assert_eq!(outcome.mention_count, 6);
    let canonical = store.get_record(&first_id).await.unwrap().unwrap();
    assert_eq!(canonical.merged_memory_ids, vec![second_id.clone()]);
    assert_eq!(canonical.evidence_event_ids.len(), 3);
    assert_eq!(canonical.reuse_count, 5);
    assert!(canonical.last_used_at_ts.is_some());
    assert_eq!(
        store.get_record(&second_id).await.unwrap().unwrap().status,
        MemoryStatus::Merged
    );
    assert_eq!(
        store
            .db()
            .neighbours_out(first_id.parse().unwrap(), Some("derived_from"))
            .unwrap()
            .len(),
        3
    );
    assert!(store
        .db()
        .neighbours_out(dream_id, Some("derived_from"))
        .unwrap()
        .iter()
        .any(|edge| edge.dst == first_id.parse::<Ulid>().unwrap()));
    assert!(store
        .db()
        .neighbours_out(first_node_id, Some("contradicts"))
        .unwrap()
        .iter()
        .any(|edge| edge.dst == conflicting_id));
    assert_eq!(
        store
            .db()
            .access_stats(first_node_id)
            .unwrap()
            .unwrap()
            .access_count,
        5
    );
    assert!(store.db().access_stats(second_node_id).unwrap().is_none());
    let recalled = store
        .recall_memories("I prefer tea", 10, None)
        .await
        .unwrap();
    let canonical_recall = recalled
        .memories
        .iter()
        .find(|memory| memory.memory_id == first_id)
        .unwrap();
    assert_eq!(canonical_recall.reuse_count, 5);
    assert!(canonical_recall
        .conflicts
        .contains(&conflicting_id.to_string()));

    let retried = store
        .remember_candidate(
            &candidate("I prefer tea", None),
            &scores(),
            "legacy",
            Some(&current_episode),
        )
        .await
        .unwrap();
    assert_eq!(retried.mention_count, 6);
    assert_eq!(
        store
            .db()
            .access_stats(first_node_id)
            .unwrap()
            .unwrap()
            .access_count,
        5
    );

    store
        .forget_memory(&first_id, &MemoryOperationContext::default())
        .await
        .unwrap();
    assert_eq!(
        store.db().get(dream_id).unwrap().unwrap().state,
        MemoryState::Retracted
    );
}

#[tokio::test]
async fn forget_ignores_expired_derivation_edges() {
    let temp = tempfile::tempdir().unwrap();
    let db = Arc::new(Database::open(temp.path()).unwrap());
    let store = MemoryStore::new(Arc::clone(&db));
    let root = db
        .insert(NodeBuilder::new(NodeKind::Fact).text("old source").build())
        .unwrap();
    let derived = db
        .insert(
            NodeBuilder::new(NodeKind::Entity)
                .text("current entity")
                .build(),
        )
        .unwrap();
    let now = mmdb::now_ms();
    db.add_edge(Edge {
        src: derived,
        dst: root,
        label: "derived_from".to_string(),
        weight: 1.0,
        created_at_ms: now - 10,
        metadata: BTreeMap::new(),
        revision: 1,
        valid_from_ms: Some(now - 10),
        valid_to_ms: Some(now - 1),
        evidence: Vec::new(),
    })
    .unwrap();

    let outcome = store
        .forget_memory(&root.to_string(), &MemoryOperationContext::default())
        .await
        .unwrap();
    assert_eq!(outcome.affected_ids, vec![root.to_string()]);
    assert_eq!(db.get(derived).unwrap().unwrap().state, MemoryState::Active);
}

#[tokio::test]
async fn fallback_multilingual_identity_is_retention_protected() {
    for content in ["我叫小雨", "私の名前はミウです"] {
        let temp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(Arc::new(Database::open(temp.path()).unwrap()));
        let scores = miumiu::memory::judge::heuristic_judge(content);
        let outcome = store
            .remember_candidate(
                &candidate(content, Some("user.preferred_name")),
                &scores,
                "identity",
                None,
            )
            .await
            .unwrap();
        store
            .apply_retention(
                mmdb::now_ms() + 31 * 24 * 60 * 60 * 1_000,
                &RetentionPolicy::default(),
                &MemoryOperationContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            store
                .get_record(&outcome.memory_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            MemoryStatus::Active,
            "{content}"
        );
    }
}
