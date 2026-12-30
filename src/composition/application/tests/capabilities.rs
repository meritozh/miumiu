use super::*;
use crate::ontology::tests as peer;
use miumiu_core::{
    capabilities::{
        AgentCapabilities, BuiltinCapabilities, CatalogListing, MemoryAccess, OntologyCapability,
        ScriptState, SessionCapabilities, SkillRejectReason, ToolState,
    },
    profiles::KNOWN_FEATURES,
    session::SessionId,
};
use std::os::unix::fs::PermissionsExt;

async fn assert_postcard_round_trip(view: &SessionCapabilities) {
    let mut bytes = Vec::new();
    miumiu_client::rpc::write_frame(&mut bytes, view)
        .await
        .unwrap();
    let decoded: SessionCapabilities = miumiu_client::rpc::read_frame(&mut bytes.as_slice())
        .await
        .unwrap();
    assert_eq!(&decoded, view);
}

pub(super) async fn builtin(app: &Composition, id: SessionId) -> BuiltinCapabilities {
    let view = app.session_capabilities(id).await.unwrap();
    assert_postcard_round_trip(&view).await;
    let AgentCapabilities::Builtin(view) = view.agent else {
        panic!("expected builtin session");
    };
    view
}

fn skill(paths: &RuntimePaths, folder: &str, name: &str, description: &str) -> std::path::PathBuf {
    let package = Path::new(&paths.skills_dir).join(folder);
    fs::create_dir_all(package.join("scripts")).unwrap();
    fs::write(
        package.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: {description}\n---\nprivate instructions"),
    )
    .unwrap();
    package
}

#[tokio::test]
async fn capabilities_report_frozen_instruction_paths_and_states_without_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let app = Composition::start_with(&paths, offline()).await.unwrap();
    let root = app.workspace();
    let cwd = root.join("sub");
    let project = app
        .create_project("Demo".into(), Some(root.display().to_string()), None)
        .await
        .unwrap();
    fs::create_dir(&cwd).unwrap();
    fs::write(root.join("AGENTS.md"), "private instructions").unwrap();
    std::os::unix::fs::symlink(&paths.config, cwd.join("AGENTS.md")).unwrap();
    let open = app
        .prepare_session(SessionOptions {
            project: Some(&project.record),
            workspace: Some(&cwd),
            ..Default::default()
        })
        .await
        .unwrap();
    let id = app.kernel().open(open).await.unwrap();
    fs::remove_file(root.join("AGENTS.md")).unwrap();
    fs::remove_file(cwd.join("AGENTS.md")).unwrap();
    let view = builtin(&app, id).await;
    assert_eq!(
        json!(view)["agentsFiles"],
        json!([
            {"path": "AGENTS.md", "state": "loaded"},
            {"path": "sub/AGENTS.md", "state": "refused"}
        ])
    );
    assert!(!serde_json::to_string(&view)
        .unwrap()
        .contains("private instructions"));
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn runtime_profile_capabilities_plan_hides_writes() {
    let dir = tempfile::tempdir().unwrap();
    let server = echo_server().await;
    let ontology = peer::fake(false, false).await;
    let mut cfg = config();
    cfg["mcp"] = json!({"servers":{"remote":{"url":server.url}}});
    cfg["ontology"] = json!(peer::config(dir.path(), ontology.url.clone()));
    let paths = fixture(&dir, cfg);
    let script = skill(&paths, "demo", "Guide", "Check sources").join("scripts/run.sh");
    fs::write(&script, "#!/bin/sh\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let app = Composition::start_with(&paths, offline()).await.unwrap();
    let mut status = app.ontology.clone().unwrap();
    drop(
        timeout(
            Duration::from_secs(10),
            status.wait_for(|s| matches!(s, OntologyStatus::Ready(_))),
        )
        .await
        .unwrap()
        .unwrap(),
    );
    let open = app
        .prepare_session(SessionOptions {
            mode: Asked {
                interaction: Some(InteractionMode::Plan),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
    let id = app.kernel().open(open).await.unwrap();
    let view = builtin(&app, id).await;
    assert_eq!(view.skills.instructions, ToolState::Callable);
    assert_eq!(
        view.skills.skills[0].scripts[0].state,
        ScriptState::Tool(ToolState::HiddenByMode)
    );
    assert_eq!(view.mcp[0].server, "remote");
    assert!(view.mcp[0].connected);
    assert_eq!(view.mcp[0].tools[0].name, "mcp__remote__echo");
    assert_eq!(view.mcp[0].tools[0].state, ToolState::HiddenByMode);
    let OntologyCapability::Ready(rows) = view.ontology else {
        panic!("missing ontology")
    };
    assert!(rows.iter().any(|r| r.name == peer::SEARCH));
    assert!(rows.iter().all(|r| r.state == ToolState::HiddenByMode));
    assert!(ontology.calls.lock().unwrap().is_empty());
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn capabilities_report_catalog_omissions_and_rejections_without_skill_contents() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let package = skill(&paths, "a", "Guide", "Check sources");
    fs::write(package.join("scripts/readme.txt"), "private script").unwrap();
    let duplicate = skill(&paths, "b", "Guide", "Duplicate");
    skill(&paths, "c", "Long", &"界".repeat(2000));
    skill(&paths, "d", "Empty", "\"\"");
    let app = Composition::start_with(&paths, offline()).await.unwrap();
    let id = app
        .kernel()
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    let view = builtin(&app, id).await;
    let skills = &view.skills;
    assert_eq!(skills.rejected.len(), 1);
    assert_eq!(skills.rejected[0].source, duplicate.display().to_string());
    assert_eq!(skills.rejected[0].reason, SkillRejectReason::DuplicateName);
    assert_eq!(
        skills.skills.iter().map(|s| s.catalog).collect::<Vec<_>>(),
        [
            CatalogListing::Listed,
            CatalogListing::Truncated,
            CatalogListing::Omitted
        ]
    );
    let guide = &skills.skills[0];
    assert_eq!(guide.source, package.display().to_string());
    assert!(guide.described && !skills.skills[2].described);
    assert_eq!(guide.scripts[0].name, "readme");
    assert_eq!(guide.scripts[0].state, ScriptState::NotExecutable);
    let encoded = serde_json::to_string(skills).unwrap();
    for hidden in [
        "SKILL.md",
        "private instructions",
        "scripts/",
        "readme.txt",
        "Check sources",
    ] {
        assert!(!encoded.contains(hidden));
    }
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn capabilities_distinguish_external_disclosure_from_learning_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let paths = fixture(&dir, config());
    let app = Composition::start_with(&paths, offline()).await.unwrap();
    let open = app
        .prepare_session(SessionOptions {
            agent: SessionAgent::External("review"),
            ..Default::default()
        })
        .await
        .unwrap();
    let id = app.kernel().open(open).await.unwrap();
    let view = app.session_capabilities(id).await.unwrap();
    assert_postcard_round_trip(&view).await;
    assert_eq!(
        view.agent,
        AgentCapabilities::External {
            profile: "review".into(),
            configured: true
        }
    );
    assert_eq!(
        view.memory,
        MemoryAccess {
            reads: false,
            learns: true
        }
    );
    assert_eq!(view.features.len(), KNOWN_FEATURES.len());
    assert!(view.features.iter().all(|row| row.granted));
    assert!(view.profile.current);
    app.shutdown().await.unwrap();

    let mut cfg = config();
    cfg["harnesses"] = json!({});
    cfg["agents"] = json!({"defaultProfile":"standard","profiles":{"standard":{
        "id":"standard", "revision":view.profile.revision+1, "features":[{"feature":"workspace/read"}]
    }}});
    fs::write(&paths.config, cfg.to_string()).unwrap();
    let app = Composition::start_with(&paths, offline()).await.unwrap();
    let reopened = app.session_capabilities(id).await.unwrap();
    assert!(!reopened.profile.current);
    assert_eq!(reopened.profile.revision, view.profile.revision);
    assert_eq!(reopened.features, view.features);
    assert_eq!(
        reopened.agent,
        AgentCapabilities::External {
            profile: "review".into(),
            configured: false
        }
    );
    assert!(!reopened.memory.learns);
    app.shutdown().await.unwrap();
}

#[tokio::test]
async fn capabilities_keep_withdrawn_mcp_tools_and_mark_new_offers_for_next_session() {
    let dir = tempfile::tempdir().unwrap();
    let server = echo_server().await;
    let mut cfg = config();
    cfg["mcp"] = json!({"servers":{"before":{"url":server.url}}});
    let paths = fixture(&dir, cfg);
    let mut registry = None;
    let app = Composition::start_with_alignment(
        &paths,
        offline(),
        Arc::new(crate::memory::FactCard),
        |_, tools| registry = Some(tools.clone()),
    )
    .await
    .unwrap();
    let id = app
        .kernel()
        .open(app.prepare_session(Default::default()).await.unwrap())
        .await
        .unwrap();
    let initial = builtin(&app, id).await;
    assert_eq!(initial.mcp[0].tools[0].state, ToolState::Callable);
    let manager = &app.mcp.manager;
    manager.disconnect("before").await.unwrap();
    manager
        .connect("after", &app.config.mcp.servers["before"])
        .await
        .unwrap();
    app.mcp.bridge.reconcile(&registry.unwrap()).await.unwrap();

    let view = builtin(&app, id).await;
    assert_eq!(view.mcp.len(), 1);
    assert_eq!(view.mcp[0].server, "after");
    assert_eq!(view.mcp[0].tools[0].name, "mcp__after__echo");
    assert_eq!(view.mcp[0].tools[0].state, ToolState::NextSession);
    assert!(view
        .tools
        .iter()
        .any(|t| t.name == "mcp__before__echo" && t.state == ToolState::Unavailable));
    assert!(!view.tools.iter().any(|t| t.name == "mcp__after__echo"));
    app.shutdown().await.unwrap();
}
