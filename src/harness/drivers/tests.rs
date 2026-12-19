//! The Codex reviewer through its driver interface, against a stand-in for
//! `codex app-server` that answers MiuMiu's handshake.
use super::{codex, CodexDriver, CodexInstall};
use crate::harness::{driver::ProbeTarget, HarnessDriver};
use crate::tools::pinned_checkout::tests::git;
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// A stand-in for `codex app-server` at `dir/name`, of Codex `version`. Of
/// the pinned version it passes the read-only handshake and reports `model`
/// in the configuration it applied, which is where a real Codex release
/// shows its own defaults. It logs each start to `dir/name.starts`, and
/// exits at once while `dir/name.down` exists.
fn fake_codex(dir: &Path, name: &str, version: &str, model: &str) -> PathBuf {
    let features: serde_json::Map<_, _> = codex::DISABLED.iter().map(|f| (f.to_string(), false.into())).collect();
    let config = serde_json::json!({"id": 2, "result": {"layers": [], "config": {
        "approval_policy": "never", "default_permissions": "miumiu_review", "web_search": "disabled",
        "mcp_servers": {}, "features": features,
        "permissions": {"miumiu_review": {"network": {"enabled": false}}}, "model": model,
    }}});
    let path = dir.join(name);
    let script = format!(
        r#"#!/bin/sh
echo started >> '{log}'
[ -e '{down}' ] && exit 1
read -r _
printf '{{"id":1,"result":{{"userAgent":"miumiu/{version} (stand-in)","codexHome":"%s"}}}}\n' "$CODEX_HOME"
read -r _
read -r _
printf '%s\n' '{config}'
read -r _
printf '%s\n' '{{"id":3,"result":{{"data":[],"nextCursor":null}}}}'
read -r _
printf '%s\n' '{{"id":4,"result":{{"data":[{{"id":"miumiu_review","allowed":true}}]}}}}'
cat > /dev/null
"#,
        log = dir.join(format!("{name}.starts")).display(),
        down = dir.join(format!("{name}.down")).display(),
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
    ProbeTarget { profile: None, workspace: Some(workspace), is_work: false, read_only: true, approve_writes: false, pinned_checkout: None }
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
/// without the executable, the sign-in and the checkout, it reads on every
/// probe, and a handshake that failed before Codex told its version is
/// tried again on the next one.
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
