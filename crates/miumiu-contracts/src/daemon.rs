//! Shared daemon HTTP wire constants, local capability reading, and setup types.

use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use serde::{Deserialize, Serialize};

pub const DAEMON_API_VERSION: u32 = 2;
pub const DAEMON_API_VERSION_HEADER: &str = "x-miumiu-api-version";
pub const DAEMON_REQUEST_ID_HEADER: &str = "x-miumiu-request-id";
pub const DAEMON_HEALTH_NONCE_HEADER: &str = "x-miumiu-health-nonce";
pub const DAEMON_IDENTITY_PROOF_HEADER: &str = "x-miumiu-identity-proof";
pub const MEMORY_OPERATOR_CAPABILITY_HEADER: &str = "x-miumiu-memory-capability";

const MAX_CAPABILITY_BYTES: u64 = 256;

/// Validates a caller-supplied nonce sent on `GET /health` to verify daemon identity.
pub fn is_valid_health_nonce(nonce: &str) -> bool {
    (16..=128).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Computes a keyed BLAKE3 proof binding the daemon's private capability,
/// API version, data root, and the caller's fresh nonce.
pub fn daemon_identity_proof(
    capability: &str,
    api_version: u32,
    data_root: &str,
    nonce: &str,
) -> String {
    let key = blake3::derive_key("miumiu daemon identity proof v1", capability.as_bytes());
    let mut hasher = blake3::Hasher::new_keyed(&key);
    hasher.update(&api_version.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(data_root.as_bytes());
    hasher.update(b"\0");
    hasher.update(nonce.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Verifies a daemon identity proof returned from `GET /health` against the
/// local `0600` capability, expected API version, and data root.
pub fn verify_daemon_identity_proof(
    capability: &str,
    api_version: u32,
    data_root: &str,
    nonce: &str,
    presented: &str,
) -> bool {
    if !is_valid_health_nonce(nonce) || presented.len() != 64 {
        return false;
    }
    let expected = daemon_identity_proof(capability, api_version, data_root, nonce);
    blake3::hash(expected.as_bytes()) == blake3::hash(presented.as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupProviderOption {
    pub id: String,
    pub label: String,
    pub uses_subscription: bool,
    pub default_base_url: String,
    pub default_model: String,
}

/// Reads and validates the per-install local capability token from `path`.
pub fn read_capability(path: &Path) -> anyhow::Result<String> {
    let mut open_options = OpenOptions::new();
    open_options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = open_options.open(path).with_context(|| {
        format!(
            "cannot open memory operator capability `{}`",
            path.display()
        )
    })?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file(),
        "memory operator capability is not a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            metadata.permissions().mode() & 0o777 == 0o600,
            "memory operator capability must have mode 0600"
        );
    }
    anyhow::ensure!(
        metadata.len() > 0 && metadata.len() <= MAX_CAPABILITY_BYTES,
        "memory operator capability has an invalid length"
    );
    let mut value = String::new();
    file.take(MAX_CAPABILITY_BYTES + 1)
        .read_to_string(&mut value)?;
    let value = value.trim();
    anyhow::ensure!(
        (32..=128).contains(&value.len())
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')),
        "memory operator capability has an invalid format"
    );
    Ok(value.to_string())
}

static UNREAPED_DAEMON_CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Reaps any fallback child handles that could not be handed off to a background reaper thread.
pub fn reap_spawned_children() {
    let mut guard = UNREAPED_DAEMON_CHILDREN
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
}

/// RAII handle for a detached daemon child process.
///
/// Dropping a child that is still running spawns a lightweight background reaper thread
/// (with a fallback list drained by [`reap_spawned_children`]) so an exited daemon does not
/// linger as a zombie and keep `kill(pid, 0)` returning alive during restarts.
pub struct SpawnedDaemonChild(Option<Child>);

impl SpawnedDaemonChild {
    pub fn new(child: Child) -> Self {
        Self(Some(child))
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let Some(child) = self.0.as_mut() else {
            return Ok(None);
        };
        let status = child.try_wait()?;
        if status.is_some() {
            self.0 = None;
        }
        Ok(status)
    }
}

impl Drop for SpawnedDaemonChild {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take() else {
            return;
        };
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        let pid = child.id();
        let slot = Arc::new(Mutex::new(Some(child)));
        let thread_slot = Arc::clone(&slot);
        if std::thread::Builder::new()
            .name(format!("miumiu-reap-{pid}"))
            .spawn(move || {
                if let Some(mut child) = thread_slot
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    let _ = child.wait();
                }
            })
            .is_err()
        {
            if let Some(child) = slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                UNREAPED_DAEMON_CHILDREN
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(child);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_identity_proof_binds_capability_version_root_and_nonce() {
        let cap = "0123456789abcdef0123456789abcdef.0123456789abcdef0123456789abcdef";
        let root = "/tmp/miumiu-root";
        let nonce = "nonce_0123456789abcdef";
        let proof = daemon_identity_proof(cap, DAEMON_API_VERSION, root, nonce);
        assert_eq!(proof.len(), 64);
        assert!(verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            "wrong-cap-0123456789abcdef0123456789abcdef",
            DAEMON_API_VERSION,
            root,
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION + 1,
            root,
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            "/tmp/other-root",
            nonce,
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            "other_nonce_0123456789",
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            "short",
            &proof
        ));
        assert!(!verify_daemon_identity_proof(
            cap,
            DAEMON_API_VERSION,
            root,
            "bad nonce with spaces!!",
            &proof
        ));
    }
}
