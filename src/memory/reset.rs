//! Explicit, recoverable reset of the authoritative context store, including original history.
//!
//! A preview is intentionally an in-memory capability: callers must display
//! its exact target and digest, collect the digest from the operator, and
//! commit with the same value while the store is closed. The old era is moved
//! to a quarantine path by mmdb and is never deleted here.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use mmdb::context::CONTEXT_STORE_FORMAT_ID;
use mmdb::store_format::{commit_reset, ResetCommitReceipt, ResetPlan, ResetSafety, StoreEraId};

use crate::memory::paths::RuntimePaths;
use crate::memory::system::reconcile_runtime_memory_era;
use crate::runtime::store::runtime_store_format;

const RESET_PREVIEW_TTL: Duration = Duration::from_secs(5 * 60);

/// Read-only evidence for one exact memory-store reset.
#[derive(Clone, Debug)]
pub struct MemoryResetPreview {
    plan: ResetPlan,
    new_store_era_id: StoreEraId,
    runtime_store_root: PathBuf,
}

impl MemoryResetPreview {
    pub fn canonical_root(&self) -> &Path {
        self.plan.targets()[0].canonical_path()
    }

    pub fn old_store_era_id(&self) -> &StoreEraId {
        self.plan.targets()[0].store_era_id()
    }

    pub fn new_store_era_id(&self) -> &StoreEraId {
        &self.new_store_era_id
    }

    pub fn entry_count(&self) -> u64 {
        self.plan.targets()[0].entry_count()
    }

    pub fn total_file_bytes(&self) -> u64 {
        self.plan.targets()[0].total_file_bytes()
    }

    pub fn confirmation_digest(&self) -> &str {
        self.plan.digest().as_str()
    }

    pub fn expires_at_unix_ms(&self) -> u64 {
        self.plan.expires_at_unix_ms()
    }
}

/// Inspect the exact context root without opening or changing it.
pub fn preview_memory_reset(
    paths: &RuntimePaths,
    workspace_roots: &[PathBuf],
) -> anyhow::Result<MemoryResetPreview> {
    let safety = ResetSafety::for_current_process(workspace_roots.to_vec())?;
    let plan = ResetPlan::build(
        &[PathBuf::from(&paths.memory_store_dir)],
        CONTEXT_STORE_FORMAT_ID,
        SystemTime::now(),
        RESET_PREVIEW_TTL,
        &safety,
    )?;
    let new_store_era_id = StoreEraId::new();
    Ok(MemoryResetPreview {
        plan,
        new_store_era_id,
        runtime_store_root: PathBuf::from(&paths.runtime_store_dir),
    })
}

/// Commit a previewed reset. The caller must have closed every handle to the
/// context store before calling this function.
pub fn commit_memory_reset(
    preview: &MemoryResetPreview,
    presented_digest: &str,
    workspace_roots: &[PathBuf],
) -> anyhow::Result<ResetCommitReceipt> {
    anyhow::ensure!(
        presented_digest == preview.confirmation_digest(),
        "confirmation digest did not match; memory was not reset"
    );
    // Validate and lease runtime state before semantic commit. From this point
    // onward a returned error still means no semantic reset was attempted.
    let runtime = preview
        .runtime_store_root
        .exists()
        .then(|| {
            mmdb::StateStore::open_path(&preview.runtime_store_root, 0, &runtime_store_format())
        })
        .transpose()?;
    if let Some(runtime) = runtime.as_ref() {
        crate::work::validate_existing_storage(runtime)?;
    }
    let receipt = commit_reset(
        &preview.plan,
        presented_digest,
        preview.new_store_era_id.clone(),
        workspace_roots,
    )?;
    if let Some(runtime) = runtime.as_ref() {
        if let Err(error) =
            reconcile_runtime_memory_era(runtime, receipt.new_store_era_id().as_str())
        {
            // The semantic receipt is authoritative: do not turn a committed
            // reset into an unknown-result error. AssistantMemory's first
            // operation retries this reconciliation from the durable era marker.
            tracing::warn!(
                error = %error,
                memory_era_id = %receipt.new_store_era_id(),
                "context reset committed; runtime projection cleanup is deferred to bootstrap"
            );
        }
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mmdb::native_memory::MemoryDatabase;
    use mmdb::StateStore;

    fn reset_fixture() -> (tempfile::TempDir, RuntimePaths, String) {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let paths = RuntimePaths::resolve(root.join("client").to_str().unwrap());
        std::fs::create_dir_all(&paths.state_dir).unwrap();
        let old_era = MemoryDatabase::create_context(&paths.memory_store_dir)
            .unwrap()
            .era_id()
            .to_string();
        (temp, paths, old_era)
    }

    #[test]
    fn preview_and_commit_enforce_work_format_and_digest_and_retire_runtime_state() {
        let (_temp, paths, old_era) = reset_fixture();
        let state =
            StateStore::open_path(&paths.runtime_store_dir, 0, &runtime_store_format()).unwrap();
        state
            .put(
                "runtime.work_v1",
                "meta/schema",
                serde_json::json!({"version":u32::MAX,"owner":"local-user"}),
            )
            .unwrap();
        drop(state);

        let preview = preview_memory_reset(&paths, &[]).unwrap();
        let error = commit_memory_reset(&preview, preview.confirmation_digest(), &[]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("work schema 4294967295 is unsupported"),
            "{error}"
        );
        assert_eq!(
            MemoryDatabase::open_context(&paths.memory_store_dir)
                .unwrap()
                .era_id()
                .to_string(),
            old_era
        );

        let (_temp2, paths, old_era) = reset_fixture();
        let runtime =
            StateStore::open_path(&paths.runtime_store_dir, 0, &runtime_store_format()).unwrap();
        for (ns, key, value) in [
            ("assistant_memory.outbox.v1", &b"old-run"[..], serde_json::json!({"era": "old"})),
            (
                "assistant_memory.evidence_sources.v1",
                b"old-evidence",
                serde_json::json!({"sessionId": "session-1"}),
            ),
            ("runtime.conversation_turns", b"session-1/old-run", serde_json::json!({"status": "completed"})),
            ("runtime.workflow_runs", b"workflow-1", serde_json::json!({"status": "completed"})),
        ] {
            runtime.put(ns, key, value).unwrap();
        }
        drop(runtime);

        let preview = preview_memory_reset(&paths, &[]).unwrap();
        assert_eq!(preview.old_store_era_id().as_str(), old_era);
        assert_eq!(preview.canonical_root(), Path::new(&paths.memory_store_dir));
        assert!(preview.entry_count() > 0 && !preview.confirmation_digest().is_empty());
        assert!(commit_memory_reset(&preview, "not-the-digest", &[]).is_err());

        let new_era = preview.new_store_era_id().as_str().to_string();
        let receipt = commit_memory_reset(&preview, preview.confirmation_digest(), &[]).unwrap();
        assert_eq!(receipt.old_store_era_id(), preview.old_store_era_id());
        assert_eq!(receipt.new_store_era_id(), preview.new_store_era_id());
        assert!(receipt.quarantine_path().is_dir());
        assert_eq!(
            MemoryDatabase::open_context(&paths.memory_store_dir)
                .unwrap()
                .era_id()
                .to_string(),
            new_era
        );

        let runtime =
            StateStore::open_path(&paths.runtime_store_dir, 0, &runtime_store_format()).unwrap();
        assert!(runtime.get("assistant_memory.outbox.v1", b"old-run").unwrap().is_none());
        assert!(runtime
            .get("assistant_memory.evidence_sources.v1", b"old-evidence")
            .unwrap()
            .is_none());
        assert!(runtime
            .get("runtime.conversation_turns", b"session-1/old-run")
            .unwrap()
            .is_some());
        assert!(runtime.get("runtime.workflow_runs", b"workflow-1").unwrap().is_some());
        let marker = runtime
            .get("assistant_memory.era.v1", b"active")
            .unwrap()
            .expect("reset records the active semantic era");
        assert_eq!(marker.value["memoryEraId"], new_era);
    }
}
