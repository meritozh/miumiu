//! The Codex reviewer through its driver interface, against a stand-in for
//! `codex app-server` that answers MiuMiu's handshake, and the version gate
//! the Claude reviewer reads from its SDK's manifest.
use super::{claude, codex, CodexDriver, CodexInstall, Incompatible, NativeBinding};
use crate::harness::{
    disclosure::Package,
    driver::{DriverInput, DriverOutcome, DriverTurn, ProbeTarget},
    ledger::{AttemptKey, AttemptPhase, AttemptRecord, AttemptScope},
    HarnessDriver, RoutingDecision,
};
use crate::tools::pinned_checkout::tests::git;
use miumiu_contracts::permission::{EffectiveMode, InteractionMode};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

/// A stand-in for `codex app-server` at `dir/name`, of Codex `version`. Of
/// the pinned version it passes the read-only handshake and reports `model`
/// in the configuration it applied, which is where a real Codex release
/// shows its own defaults. It logs each start to `dir/name.starts`, exits
/// at once while `dir/name.down` exists, and reports a host configuration
/// layer, such as a managed `config.toml`, while `dir/name.layer` exists.
fn fake_codex(dir: &Path, name: &str, version: &str, model: &str) -> PathBuf {
    let features: serde_json::Map<_, _> = codex::DISABLED.iter().map(|f| (f.to_string(), false.into())).collect();
    let config = serde_json::json!({"id": 2, "result": {"layers": [], "config": {
        "approval_policy": "never", "default_permissions": "miumiu_review", "web_search": "disabled",
        "mcp_servers": {}, "features": features,
        "permissions": {"miumiu_review": {"network": {"enabled": false}}}, "model": model,
    }}});
    let mut layered = config.clone();
    layered["result"]["layers"] = serde_json::json!([{"name": {"type": "system"}, "config": {"model": "managed"}}]);
    let path = dir.join(name);
    let script = format!(
        r#"#!/bin/sh
echo started >> '{log}'
[ -e '{down}' ] && exit 1
read -r _
printf '{{"id":1,"result":{{"userAgent":"miumiu/{version} (stand-in)","codexHome":"%s"}}}}\n' "$CODEX_HOME"
read -r _
read -r _
if [ -e '{layer}' ]; then printf '%s\n' '{layered}'; else printf '%s\n' '{config}'; fi
read -r _
printf '%s\n' '{{"id":3,"result":{{"data":[],"nextCursor":null}}}}'
read -r _
printf '%s\n' '{{"id":4,"result":{{"data":[{{"id":"miumiu_review","allowed":true}}]}}}}'
cat > /dev/null
"#,
        log = dir.join(format!("{name}.starts")).display(),
        down = dir.join(format!("{name}.down")).display(),
        layer = dir.join(format!("{name}.layer")).display(),
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The Codex version the reviewer pins.
const PINNED: &str = "0.167.2";

/// How many times the stand-in at `dir/name` was started.
fn starts(dir: &Path, name: &str) -> usize {
    std::fs::read_to_string(dir.join(format!("{name}.starts"))).map_or(0, |log| log.lines().count())
}

/// A ChatGPT sign-in for `account` with `token`, in the auth file at `path`.
fn sign_in(path: &Path, account: &str, token: &str) {
    let auth = serde_json::json!({"auth_mode": "chatgpt", "tokens": {"access_token": token, "account_id": account}});
    std::fs::write(path, auth.to_string()).unwrap();
}

/// The Codex driver over the stand-in `executable`, signed in through
/// `auth`, its native state under `dir/state`.
fn driver(dir: &Path, executable: &Path, auth: &Path) -> CodexDriver {
    let executable = executable.to_owned();
    let install = CodexInstall { executable: Box::new(move || Some(executable.clone())), auth: Some(auth.to_owned()) };
    CodexDriver::new(dir.join("state"), install)
}

/// A Git checkout at `dir/repo` with one commit.
fn checkout(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("README.md"), "pinned\n").unwrap();
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-qm", "base"]);
    repo
}

/// A read-only review of `workspace`.
fn review(workspace: &Path) -> ProbeTarget<'_> {
    let mode = EffectiveMode { interaction: InteractionMode::Plan, ..Default::default() };
    ProbeTarget { profile: None, workspace: Some(workspace), is_work: false, mode, pinned_checkout: None }
}

/// An update of Codex keeps the profile revision a candidate records, so an
/// attempt bound to it is still observed after a restart and its native
/// thread still resumes: dispatch, observation and resumption all compare
/// against this revision. What the executable reports of itself stays out
/// of it; the checkout and the sign-in stay in.
#[tokio::test]
async fn an_update_of_codex_keeps_the_profile_revision() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    std::fs::create_dir(dir.join("state")).unwrap();
    let repo = checkout(&dir);
    let auth = dir.join("auth.json");
    sign_in(&auth, "account", "token-1");
    let before = driver(&dir, &fake_codex(&dir, "codex-before", PINNED, "default-before"), &auth);
    let after = driver(&dir, &fake_codex(&dir, "codex-after", PINNED, "default-after"), &auth);

    let bound = before.probe(&review(&repo)).await;
    assert!(bound.available, "{:?}", bound.reason);
    let updated = after.probe(&review(&repo)).await;
    assert!(updated.available, "{:?}", updated.reason);
    assert_eq!((starts(&dir, "codex-before"), starts(&dir, "codex-after")), (1, 1));
    assert_eq!(updated.profile_rev, bound.profile_rev);
    assert_eq!(updated.checkout_rev, bound.checkout_rev);

    sign_in(&auth, "account", "token-2");
    let signed_in_again = after.probe(&review(&repo)).await;
    assert!(signed_in_again.available, "{:?}", signed_in_again.reason);
    assert_ne!(signed_in_again.profile_rev, bound.profile_rev);

    std::fs::write(repo.join("README.md"), "moved on\n").unwrap();
    git(&repo, &["commit", "-qam", "next"]);
    let moved = after.probe(&review(&repo)).await;
    assert!(moved.available, "{:?}", moved.reason);
    assert_ne!(moved.profile_rev, signed_in_again.profile_rev);
    assert_eq!(moved.checkout_rev.as_deref(), Some(git(&repo, &["rev-parse", "HEAD"]).as_str()));
}

/// Marks the executable at `path` changed at `seconds` past the epoch.
fn changed_at(path: &Path, seconds: u64) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)).unwrap();
}

/// A probe starts Codex only to shake hands with an executable it has not
/// seen pass: the first time, and once the executable changed. What changes
/// without the executable, the sign-in, the checkout and the private
/// directory native sessions live under, it checks on every probe, and a
/// handshake that failed before Codex told its version is tried again on
/// the next one.
#[tokio::test]
async fn a_probe_shakes_hands_with_each_codex_executable_once() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    std::fs::create_dir(dir.join("state")).unwrap();
    let repo = checkout(&dir);
    let auth = dir.join("auth.json");
    sign_in(&auth, "account", "token-1");
    let executable = fake_codex(&dir, "codex", PINNED, "default");
    let codex = driver(&dir, &executable, &auth);
    let target = review(&repo);
    let probe = || codex.probe(&target);

    let first = probe().await;
    assert!(first.available, "{:?}", first.reason);
    let again = probe().await;
    assert!(again.available, "{:?}", again.reason);
    assert_eq!((starts(&dir, "codex"), &again.profile_rev), (1, &first.profile_rev));

    std::fs::remove_file(&auth).unwrap();
    let signed_out = probe().await;
    assert_eq!((signed_out.available, signed_out.reason.as_deref()), (false, Some("Codex ChatGPT login required")));
    sign_in(&auth, "account", "token-1");
    std::fs::write(repo.join("README.md"), "moved on\n").unwrap();
    git(&repo, &["commit", "-qam", "next"]);
    let moved = probe().await;
    assert!(moved.available, "{:?}", moved.reason);
    assert_eq!(moved.checkout_rev.as_deref(), Some(git(&repo, &["rev-parse", "HEAD"]).as_str()));
    let native = dir.join("state/harness-native");
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exposed = probe().await;
    assert_eq!((exposed.available, exposed.reason.as_deref()), (false, Some("insecure native state directory")));
    std::fs::set_permissions(&native, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(starts(&dir, "codex"), 1);

    changed_at(&executable, 1_000_000);
    for _ in 0..2 {
        let updated = probe().await;
        assert!(updated.available, "{:?}", updated.reason);
    }
    assert_eq!(starts(&dir, "codex"), 2);

    std::fs::write(dir.join("codex.down"), "").unwrap();
    changed_at(&executable, 2_000_000);
    let down = probe().await;
    assert!(!down.available);
    std::fs::remove_file(dir.join("codex.down")).unwrap();
    let back = probe().await;
    assert!(back.available, "{:?}", back.reason);
    assert_eq!(starts(&dir, "codex"), 4);
}

/// A Codex that reports a version the reviewer does not speak stays that
/// version until its executable changes: probes refuse it, saying which
/// version they found, without starting it again.
#[tokio::test]
async fn a_probe_remembers_an_incompatible_codex_until_it_changes() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    std::fs::create_dir(dir.join("state")).unwrap();
    let repo = checkout(&dir);
    let auth = dir.join("auth.json");
    sign_in(&auth, "account", "token-1");
    let executable = fake_codex(&dir, "codex", "0.178.0", "default");
    let codex = driver(&dir, &executable, &auth);
    let target = review(&repo);
    let refused = "Codex 0.167.2 is required for the read-only profile; this one reports `0.178.0`";

    for _ in 0..2 {
        let probe = codex.probe(&target).await;
        assert_eq!((probe.available, probe.reason.as_deref()), (false, Some(refused)));
    }
    assert_eq!(starts(&dir, "codex"), 1);

    changed_at(&executable, 1_000_000);
    let changed = codex.probe(&target).await;
    assert_eq!((changed.available, changed.reason.as_deref()), (false, Some(refused)));
    assert_eq!(starts(&dir, "codex"), 2);
}

/// Dispatches a review of `workspace` to `codex` on the profile revision a
/// probe bound.
async fn dispatch(codex: &CodexDriver, workspace: &Path, profile_rev: &str) -> DriverOutcome {
    let key = AttemptKey { run_id: "run".into(), attempt_id: "attempt".into(), fence: 1 };
    let decision = RoutingDecision {
        policy_version: 1,
        host: "local".into(),
        advice: None,
        selected: Some("codex".into()),
        reason: "user_preference".into(),
        candidates: vec![],
        workspace: Some(workspace.to_owned()),
        profile_rev: Some(profile_rev.into()),
    };
    let package = Package { prompt: "Review the checkout.".into(), sources: vec![], epoch: 0 };
    let (events, _host) = tokio::sync::mpsc::channel(8);
    let reach = crate::harness::permission::Reach { write: false, shell: false, web: false };
    let input = DriverInput::Disclosed { package: &package, resume: None, reach };
    let mode = miumiu_contracts::permission::EffectiveMode { interaction: miumiu_contracts::permission::InteractionMode::Plan, ..Default::default() };
    let turn = DriverTurn { key: &key, decision: &decision, input, stop: CancellationToken::new(), events, mode };
    codex.run(turn).await.unwrap()
}

/// An attempt on `workspace` that a previous daemon dispatched to Codex on
/// `profile_rev` and saw accepted, its native state under `dir/state`.
fn accepted(dir: &Path, workspace: &Path, profile_rev: &str) -> AttemptRecord {
    let storage_id = "a".repeat(64);
    std::fs::create_dir_all(dir.join("state/harness-native").join(&storage_id).join("empty-workspace")).unwrap();
    let native = NativeBinding { native_thread_id: "thread".into(), turn_id: "turn".into(), profile_rev: profile_rev.into(), storage_id };
    AttemptRecord {
        schema_version: 1,
        key: AttemptKey { run_id: "run".into(), attempt_id: "attempt".into(), fence: 1 },
        session_id: "session".into(),
        previous: None,
        work: None,
        work_report_applicable: None,
        phase: AttemptPhase::Running,
        decision: RoutingDecision {
            policy_version: 1,
            host: "local".into(),
            advice: None,
            selected: Some("codex".into()),
            reason: "user_preference".into(),
            candidates: vec![],
            workspace: Some(workspace.to_owned()),
            profile_rev: Some(profile_rev.into()),
        },
        scope: AttemptScope {
            workspace: Some(workspace.to_owned()),
            mode: EffectiveMode { interaction: InteractionMode::Plan, ..Default::default() },
            ..Default::default()
        },
        native: Some(native),
        acknowledged: false,
        control_revision: 1,
        created_at_ms: 0,
        updated_at_ms: 0,
        report: None,
        artifacts: vec![],
        pending_actions: vec![],
        completed_effects: 0,
        recent_effects: vec![],
        approvals: vec![],
        handoff: None,
        stop_requested: false,
        model_calls: 0,
        model_tokens: Some(0),
        open_model_requests: 0,
        child_spend: crate::harness::ledger::Spend::zero(),
    }
}

/// A probe's pass vouches for more than the executable: the handshake also
/// checks the configuration the host puts around it, which can change while
/// the executable stays. Probes keep the pass until a process of that
/// executable fails to start an attempt or to read a thread; the next probe
/// then shakes hands again and refuses the Codex, so routing stops choosing
/// it, and accepts it again once the host layer is gone.
#[tokio::test]
async fn a_codex_that_fails_to_start_is_checked_again_by_the_next_probe() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    std::fs::create_dir(dir.join("state")).unwrap();
    let repo = checkout(&dir);
    let auth = dir.join("auth.json");
    sign_in(&auth, "account", "token-1");
    let codex = driver(&dir, &fake_codex(&dir, "codex", PINNED, "default"), &auth);
    let target = review(&repo);
    let probe = || codex.probe(&target);
    let layered = "Codex config includes an unverified host layer";
    let host_layer = dir.join("codex.layer");

    let bound = probe().await;
    assert!(bound.available, "{:?}", bound.reason);
    std::fs::write(&host_layer, "").unwrap();
    let kept = probe().await;
    assert!(kept.available, "{:?}", kept.reason);
    assert_eq!(starts(&dir, "codex"), 1);

    let dispatched = dispatch(&codex, &repo, &bound.profile_rev).await;
    assert!(matches!(&dispatched, DriverOutcome::NotStarted { reason } if reason == layered), "{dispatched:?}");
    let refused = probe().await;
    assert_eq!((refused.available, refused.reason.as_deref()), (false, Some(layered)));
    assert_eq!(starts(&dir, "codex"), 3);

    std::fs::remove_file(&host_layer).unwrap();
    let back = probe().await;
    assert!(back.available, "{:?}", back.reason);
    std::fs::write(&host_layer, "").unwrap();
    assert!(codex.observe(&accepted(&dir, &repo, &back.profile_rev)).await.is_none());
    let refused = probe().await;
    assert_eq!((refused.available, refused.reason.as_deref()), (false, Some(layered)));
    assert_eq!(starts(&dir, "codex"), 6);
}

/// The SDK in the adapter directory is told from its manifest, before Node
/// starts, as a version a probe keeps: the manifest `npm install` writes may
/// name another release than the pinned one, and the adapter, which checks
/// it too, exits without answering. Only a version is kept; a manifest that
/// does not parse is an ordinary failure.
#[test]
fn the_claude_sdk_version_is_read_from_its_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let sdk = dir.path();
    let manifest = sdk.join(claude::MANIFEST);
    std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
    let install = |version: &str| {
        let package = serde_json::json!({"name": "@anthropic-ai/claude-agent-sdk", "version": version});
        std::fs::write(&manifest, package.to_string()).unwrap();
    };

    install("0.3.322");
    claude::installed(sdk).unwrap();
    install("0.3.346");
    let refused = claude::installed(sdk).unwrap_err();
    assert!(refused.downcast_ref::<Incompatible>().is_some(), "{refused:?}");
    assert_eq!(
        refused.to_string(),
        "Claude Agent SDK 0.3.322 is required for the read-only profile; this one reports `0.3.346`"
    );
    std::fs::write(&manifest, "{").unwrap();
    let unreadable = claude::installed(sdk).unwrap_err();
    assert!(unreadable.downcast_ref::<Incompatible>().is_none(), "{unreadable:?}");
}
