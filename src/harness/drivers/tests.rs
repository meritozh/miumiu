//! The version gate the Claude reviewer reads from its SDK's manifest. The
//! Codex driver's tests are in `codex/tests.rs`, the ACP driver's in
//! `acp/tests.rs`.
use super::{claude, Incompatible};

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
