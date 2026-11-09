use super::*;
use crate::work::{
    environment_files, CodingProject, EnvironmentStatus, WorkCommandRequest, WorkRuntime,
    WorkUserAction,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};
fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=local",
            "-c",
            "user.email=test@invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
fn repository(f: &Fixture) -> PathBuf {
    let repo = f.dir.path().canonicalize().unwrap().join("sample");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("value.txt"), "source\n").unwrap();
    git(&repo, &["add", "value.txt"]);
    git(&repo, &["commit", "-qm", "base"]);
    repo
}
fn coding(runtime: &WorkRuntime, f: &Fixture, repo: &Path, shell: bool) -> (WorkId, CodingProject) {
    let mut r = integration_tests::create_request(f);
    r.spec.directories.clear();
    r.spec.coding = Some(CodingProject {
        repository: repo.into(),
        base: "HEAD".into(),
        shell,
    });
    let id = runtime
        .create(crate::features::standard_snapshot(), r)
        .unwrap()
        .work_id;
    let spec = runtime.engine.store.spec(id, 1).unwrap();
    (
        id,
        CodingProject::from_resources(&spec.definition.mandate.resources)
            .unwrap()
            .clone(),
    )
}
#[cfg(all(feature = "feature-workspace-write", feature = "feature-work"))]
#[test]
fn validation_hashes_declared_ignored_inputs_without_copying_them() {
    let f = Fixture::new();
    let runtime = integration_tests::runtime(&f);
    let repo = repository(&f);
    fs::write(repo.join(".gitignore"), "local.conf\n").unwrap();
    fs::write(repo.join("image.bin"), vec![8; 513 * 1024]).unwrap();
    git(&repo, &["add", ".gitignore", "image.bin"]);
    git(&repo, &["commit", "-qm", "fixtures"]);
    let (work, project) = coding(&runtime, &f, &repo, false);
    let mut env = runtime.prepare_environment(work, &project).unwrap();
    env.validation_inputs.insert("local.conf".to_owned());
    fs::write(env.directory.join("local.conf"), "secret-one").unwrap();
    let before = env.version().unwrap();
    assert!(before.files.contains_key("image.bin") && before.files.contains_key("local.conf"));
    assert!(!before.added_files.contains_key("local.conf"));
    assert!(!serde_json::to_string(&before)
        .unwrap()
        .contains("secret-one"));
    fs::write(env.directory.join("local.conf"), "secret-two").unwrap();
    assert_ne!(env.version().unwrap().digest, before.digest);
}
#[cfg(all(
    feature = "feature-workspace-write",
    feature = "feature-shell",
    feature = "feature-work"
))]
#[test]
fn b1_worktree_ownership_versions_and_maintenance_survive_reopen() {
    let f = Fixture::new();
    let runtime = integration_tests::runtime(&f);
    let repo = repository(&f);
    let (a, project) = coding(&runtime, &f, &repo, true);
    let (b, project_b) = coding(&runtime, &f, &repo, false);
    let a_env = runtime.prepare_environment(a, &project).unwrap();
    let b_env = runtime.prepare_environment(b, &project_b).unwrap();
    assert_eq!(
        a_env.id,
        runtime.prepare_environment(a, &project).unwrap().id
    );
    assert_ne!(a_env.id, b_env.id);
    let a_fd = a_env.root_handle().unwrap();
    let b_fd = b_env.root_handle().unwrap();
    let path = Path::new("value.txt");
    environment_files::write(&a_fd, path, b"left").unwrap();
    environment_files::write(&b_fd, path, b"right").unwrap();
    assert_eq!(fs::read(repo.join(path)).unwrap(), b"source\n");
    assert_eq!(environment_files::read(&a_fd, path).unwrap(), b"left");
    assert_eq!(environment_files::read(&b_fd, path).unwrap(), b"right");
    let version = a_env.version().unwrap().digest;
    fs::write(a_env.directory.join("new.txt"), "additional").unwrap();
    assert_ne!(version, a_env.version().unwrap().digest);
    let foreign = a_env.directory.join("foreign");
    std::os::unix::fs::symlink(&repo, &foreign).unwrap();
    for bad in ["foreign/value.txt", "../value.txt", ".git", "/etc/passwd"] {
        assert!(environment_files::write(&a_fd, Path::new(bad), b"attack").is_err());
    }
    assert!(
        runtime.prepare_environment(a, &project).is_err(),
        "unattributed edits cannot be silently adopted"
    );
    git(
        &a_env.directory,
        &["update-index", "--assume-unchanged", "value.txt"],
    );
    assert!(
        a_env.version().is_err(),
        "hidden index changes cannot be frozen"
    );
    git(
        &a_env.directory,
        &["update-index", "--no-assume-unchanged", "value.txt"],
    );
    drop(a_fd);
    drop(b_fd);
    drop(runtime);
    let f = f.reopen();
    let runtime = integration_tests::runtime(&f);
    let action = |kind| {
        runtime.command(
            crate::features::standard_snapshot(),
            a,
            WorkCommandRequest {
                operation_id: OperationId::new(),
                expected_revision: f.view(a).revision,
                text: "operator".into(),
                action: kind,
            },
        )
    };
    assert!(action(WorkUserAction::ArchiveEnvironment).is_err());
    action(WorkUserAction::Cancel).unwrap();
    action(WorkUserAction::ArchiveEnvironment).unwrap();
    assert!(action(WorkUserAction::CleanEnvironment).is_err());
    assert_eq!(
        fs::read(a_env.directory.join("new.txt")).unwrap(),
        b"additional"
    );
    fs::remove_file(&foreign).unwrap();
    fs::remove_file(a_env.directory.join("new.txt")).unwrap();
    git(&a_env.directory, &["restore", "value.txt"]);
    fs::write(a_env.directory.join(".gitignore"), "*.scratch\n").unwrap();
    fs::write(a_env.directory.join("kept.scratch"), "preserve").unwrap();
    git(&a_env.directory, &["add", ".gitignore"]);
    git(&a_env.directory, &["commit", "-qm", "detached work commit"]);
    assert!(action(WorkUserAction::CleanEnvironment).is_err());
    assert!(a_env.directory.join("kept.scratch").exists());
    fs::remove_file(a_env.directory.join("kept.scratch")).unwrap();
    assert!(
        action(WorkUserAction::CleanEnvironment).is_err(),
        "retain detached commit"
    );
    git(&a_env.directory, &["branch", "retained-work"]);
    action(WorkUserAction::CleanEnvironment).unwrap();
    assert_eq!(
        runtime.environment(a).unwrap().unwrap().status,
        EnvironmentStatus::Cleaned
    );
    assert!(!a_env.directory.exists());
    assert_eq!(fs::read(b_env.directory.join(path)).unwrap(), b"right");
}
#[cfg(all(
    feature = "feature-workspace-write",
    feature = "feature-shell",
    feature = "feature-work"
))]
#[test]
fn b1_intent_reconciles_checkout_and_stops_on_replacement() {
    use crate::work::{context::put, store::NAMESPACE, EnvironmentRecord};
    let f = Fixture::new();
    let runtime = integration_tests::runtime(&f);
    let repo = repository(&f);
    let (work, project) = coding(&runtime, &f, &repo, false);
    let header = runtime
        .engine
        .store
        .state
        .get(NAMESPACE, "meta/schema")
        .unwrap()
        .unwrap();
    assert_eq!(
        header.value["version"], 4,
        "new cycles require conditional restart semantics"
    );
    let mut env = runtime.prepare_environment(work, &project).unwrap();
    let key = format!("environment/{work}");
    // The checkout exists and is registered; the successful preparation receipt is missing.
    env.status = EnvironmentStatus::Preparing;
    runtime
        .engine
        .store
        .state
        .apply(NAMESPACE, vec![put(key.clone(), &env, 2).unwrap()])
        .unwrap();
    assert_eq!(
        runtime.prepare_environment(work, &project).unwrap().id,
        env.id
    );
    fs::rename(&env.directory, env.directory.with_extension("moved")).unwrap();
    fs::create_dir(&env.directory).unwrap();
    fs::write(env.directory.join("private"), "keep").unwrap();
    assert!(runtime.prepare_environment(work, &project).is_err());
    assert_eq!(fs::read(env.directory.join("private")).unwrap(), b"keep");
    assert_eq!(
        runtime
            .engine
            .store
            .require::<EnvironmentRecord>(&key)
            .unwrap()
            .value
            .id,
        env.id
    );
}

#[cfg(all(
    feature = "feature-workspace-write",
    feature = "feature-work",
    feature = "feature-shell"
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn renamed_child_write_and_ignored_input_govern_delivery_acceptance() {
    use crate::runtime::execution::ExecutionHandle;
    use crate::tools::{registry::ToolRegistry, types::ToolInvocationContext};
    let f = Fixture::new();
    let runtime = integration_tests::runtime(&f);
    let repo = repository(&f);
    fs::write(repo.join(".gitignore"), "local.conf\n").unwrap();
    git(&repo, &["add", ".gitignore"]);
    git(&repo, &["commit", "-qm", "ignore local test settings"]);
    let (id, project) = coding(&runtime, &f, &repo, true);
    let env = runtime.prepare_environment(id, &project).unwrap();
    f.internal(
        id,
        InternalAction::Assign {
            session_id: format!("worker-{id}"),
            environment_id: Some(env.id.clone()),
        },
    )
    .unwrap();
    let input = execution_tests::reserve(&f, id);
    let registry = ToolRegistry::new();
    let mut grants = crate::work::coding_tools::assemble(&runtime, &input, &project).unwrap();
    grants
        .iter_mut()
        .find(|g| g.tool.name == "project_write")
        .unwrap()
        .tool
        .name = "fixture_write".into();
    let start = execution_tests::claim(&f, &registry, input, grants);
    let _context = execution_tests::deliver(&f, &start).await;
    let root = start.scope.handle();
    let child = root
        .child(
            "file-child",
            &["fixture_write".to_string()].into_iter().collect(),
        )
        .unwrap();
    async fn call(
        registry: &ToolRegistry,
        h: &ExecutionHandle,
        name: &str,
        id: &str,
        args: serde_json::Value,
    ) -> serde_json::Value {
        let invocation = ToolInvocationContext::new(h.scope(), h.features())
            .with_execution(Some(h.clone()))
            .with_run(h.run().clone())
            .with_invocation_id(id);
        let r = registry
            .execution_snapshot(h)
            .execute(name, &args, &invocation)
            .await
            .unwrap();
        assert!(r.success, "{:?}", r.error);
        r.output
    }
    call(
        &registry,
        &child,
        "fixture_write",
        "set-config",
        serde_json::json!({"path":"local.conf","content":"pass"}),
    )
    .await;
    let v=call(&registry,&root,"shell","validate",serde_json::json!({"verify":true,"validationInputs":["local.conf"],"command":"grep -qx pass local.conf"})).await;
    assert_eq!(v["verified"], true);
    let frozen = call(
        &registry,
        &root,
        "code_evidence",
        "freeze",
        serde_json::json!({}),
    )
    .await;
    let artifacts =
        serde_json::from_value::<Vec<ArtifactEvidence>>(frozen["report_artifacts"].clone())
            .unwrap();
    crate::work::coding_tools::check_delivery(&f.engine.store, id, &artifacts).unwrap();
    fs::write(env.directory.join("local.conf"), "fail").unwrap();
    assert!(crate::work::coding_tools::check_delivery(&f.engine.store, id, &artifacts).is_err());
}
