use super::*;
use crate::llm::providers::mock::MockStreamEvent as Mock;
use miumiu_core::capabilities::{MemoryAccess, OntologyCapability, ToolState};
use miumiu_core::profiles::{
    EXTENSION_MCP, EXTENSION_SKILLS, KNOWLEDGE_MEMORY, NETWORK_WEB, WORKSPACE_READ, WORKSPACE_WRITE,
};

/// Inspect what reaches the provider with real skill and MCP registrations.
async fn check_runtime_profile(id: &str, grants: &[&str], expected: &[&str]) {
    let dir = tempfile::tempdir().unwrap();
    let server = echo_server().await;
    let mut cfg = config();
    let features = grants
        .iter()
        .map(|name| json!({"feature":name}))
        .collect::<Vec<_>>();
    cfg["agents"] = json!({"defaultProfile":id,"profiles":{(id):{
        "id":id, "revision":1, "features":features
    }}});
    cfg["mcp"] = json!({"servers":{"remote":{"url":server.url}}});
    let paths = fixture(&dir, cfg);
    let skill = Path::new(&paths.skills_dir).join("Demo");
    fs::create_dir(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\nname: Demo\ndescription: Demo skill\n---\nRead me",
    )
    .unwrap();

    let model = MockModel::from_stream_turns([vec![Mock::text("done")]]);
    let app = start(&paths, &model).await;
    let sentinel = "workspace-profile-marker";
    fs::write(app.workspace().join("AGENTS.md"), sentinel).unwrap();
    assert_eq!(app.skills.packages.len(), 1);
    assert_eq!(app.mcp.manager.list_tools().await.len(), 1);
    let open = app.prepare_session(Default::default()).await.unwrap();
    assert_eq!(
        open.agents_files.len(),
        usize::from(grants.contains(&WORKSPACE_READ))
    );
    assert_eq!(
        open.features,
        app.config().agents.default_snapshot().unwrap()
    );
    let session = app.kernel().open(open).await.unwrap();
    super::wire::turn(app.kernel(), session, 0, "What is available?").await;
    let view = super::capabilities::builtin(&app, session).await;
    app.shutdown().await.unwrap();
    let requests = model.requests();
    assert_eq!(
        requests[0].system.as_deref().unwrap().contains(sentinel),
        grants.contains(&WORKSPACE_READ)
    );
    let tools = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(tools, expected);
    assert!(view.bound);
    assert_eq!(view.ontology, OntologyCapability::Unconfigured);
    assert_eq!(
        view.skills.instructions == ToolState::Ungranted,
        !grants.contains(&EXTENSION_SKILLS)
    );
    assert_eq!(
        view.mcp[0].tools[0].state == ToolState::Ungranted,
        !grants.contains(&EXTENSION_MCP)
    );
    // The fixture has one instruction reader, no scripts and no ontology.
    let mut defined = view
        .tools
        .iter()
        .chain(view.mcp.iter().flat_map(|server| &server.tools))
        .map(|row| (row.name.as_str(), row.state))
        .chain([("skill_read", view.skills.instructions)])
        .filter_map(|(name, state)| match state {
            ToolState::Callable
            | ToolState::RefusedByMode
            | ToolState::Changed
            | ToolState::Unavailable => Some(name),
            _ => None,
        })
        .collect::<Vec<_>>();
    defined.sort_unstable();
    assert_eq!(defined, tools);
}

#[tokio::test]
async fn runtime_profile_incognito_only_subtracts_memory() {
    let mut reader = config();
    reader["agents"] = json!({"defaultProfile":"reader","profiles":{"reader":{
        "id":"reader","revision":1,"features":[{"feature":WORKSPACE_READ}]
    }}});
    for cfg in [config(), reader] {
        let dir = tempfile::tempdir().unwrap();
        let paths = fixture(&dir, cfg);
        let app = Composition::start_with(&paths, offline()).await.unwrap();
        let open = app
            .prepare_session(SessionOptions {
                memory: SessionMemory::Off,
                ..Default::default()
            })
            .await
            .unwrap();
        let profile = app.config().agents.default_snapshot().unwrap();
        let mut expected = profile.grants.clone();
        expected.remove(KNOWLEDGE_MEMORY);
        assert_eq!(open.features.grants, expected);
        open.features.ensure_attenuates(&profile).unwrap();
        assert!(!open.disclose_memory);
        let id = app.kernel().open(open).await.unwrap();
        let view = app.session_capabilities(id).await.unwrap();
        assert!(view.profile.current);
        assert_eq!(view.profile.id, profile.profile_id);
        assert_eq!(view.profile.revision, profile.profile_revision);
        assert_eq!(
            view.memory,
            MemoryAccess {
                reads: false,
                learns: false
            }
        );
        assert!(view
            .features
            .iter()
            .any(|f| f.feature == KNOWLEDGE_MEMORY && !f.granted));
        assert_eq!(
            app.prepare_session(Default::default())
                .await
                .unwrap()
                .features,
            profile
        );
        app.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn runtime_profile_minimal_only_offers_workspace_tools() {
    check_runtime_profile(
        "minimal",
        &[WORKSPACE_READ, WORKSPACE_WRITE],
        &["edit", "glob", "grep", "read", "write"],
    )
    .await;
}

#[tokio::test]
async fn runtime_profile_research_reads_with_web_memory_and_skills() {
    check_runtime_profile(
        "research",
        &[
            WORKSPACE_READ,
            NETWORK_WEB,
            KNOWLEDGE_MEMORY,
            EXTENSION_SKILLS,
        ],
        &[
            "glob",
            "grep",
            "read",
            "recall",
            "remember",
            "skill_read",
            "web_fetch",
            "web_search",
            "zoom",
        ],
    )
    .await;
}

#[tokio::test]
async fn runtime_profile_mcp_only_exposes_the_discovered_tool() {
    check_runtime_profile("mcp-only", &[EXTENSION_MCP], &["mcp__remote__echo"]).await;
}

#[tokio::test]
async fn invalid_grants_block_startup_before_the_kernel_store_opens() {
    for (grant, expected) in [
        (json!({"feature":"workspace/reed"}), "workspace/reed"),
        (
            json!({"feature":WORKSPACE_READ,"id":"project-read"}),
            "project-read",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config();
        cfg["agents"] = json!({"defaultProfile":"personal", "profiles":{
            "personal":{"id":"personal", "revision":1, "features":[{"feature":WORKSPACE_READ}]},
            "other":{"id":"other", "revision":1, "features":[grant]}
        }});
        let paths = fixture(&dir, cfg);
        let error = Composition::start_with(&paths, offline())
            .await
            .err()
            .expect("invalid profile");
        assert!(error.to_string().contains(expected), "{error}");
        assert!(!Path::new(&paths.store_dir).exists());
    }
}
