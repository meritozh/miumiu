use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::Context;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::Response,
};
use miumiu_contracts::daemon::read_capability;
use miumiu_contracts::daemon::{
    capability_matches, daemon_identity_proof, is_valid_health_nonce, DAEMON_API_VERSION_HEADER,
    DAEMON_HEALTH_NONCE_HEADER, DAEMON_IDENTITY_PROOF_HEADER, MEMORY_OPERATOR_CAPABILITY_HEADER,
};
use std::net::SocketAddr;

#[derive(Clone)]
pub(super) struct AuthState {
    pub(super) version: u32,
    pub(super) general_token: Option<String>,
    pub(super) memory_operator_capability: String,
    pub(super) data_root: String,
}

fn requires_daemon_api_version(path: &str) -> bool {
    path.starts_with("/v2/")
        || path.starts_with("/v1/")
        || path.starts_with("/context/")
        || path.starts_with("/memory/")
        || path.starts_with("/chat")
}

/// Require the per-install capability for private control and memory routes,
/// validate versioned control requests, then apply the optional bearer token.
pub(super) async fn auth_middleware(
    State(auth): State<AuthState>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let path = req.uri().path().to_owned();
    if path == "/health" {
        let nonce = req
            .headers()
            .get(DAEMON_HEALTH_NONCE_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|n| is_valid_health_nonce(n))
            .map(str::to_owned);
        let mut response = next.run(req).await;
        if let Some(nonce) = nonce {
            let proof = daemon_identity_proof(
                &auth.memory_operator_capability,
                auth.version,
                &auth.data_root,
                &nonce,
            );
            response.headers_mut().insert(
                DAEMON_IDENTITY_PROOF_HEADER,
                HeaderValue::from_str(&proof).expect("hex proof"),
            );
        }
        return Ok(response);
    }

    let presented = req
        .headers()
        .get(MEMORY_OPERATOR_CAPABILITY_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !capability_matches(&auth.memory_operator_capability, presented) {
        tracing::warn!(%path, "local daemon capability rejected");
        return Err(StatusCode::UNAUTHORIZED);
    }
    if requires_daemon_api_version(&path)
        && req
            .headers()
            .get(DAEMON_API_VERSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u32>().ok())
            != Some(auth.version)
    {
        return Err(StatusCode::UPGRADE_REQUIRED);
    }

    if let Some(expected) = auth.general_token.as_ref() {
        let authorized = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|t| t == expected);
        if !authorized {
            let client_ip = req
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|p| p.0.ip().to_string())
                .unwrap_or_else(|| "unknown-peer".into());
            tracing::warn!(client = %client_ip, %path, "auth failure: invalid or missing bearer token");
            return Err(StatusCode::UNAUTHORIZED);
        }
    }
    Ok(next.run(req).await)
}

pub(super) fn load_or_create_capability(path: &Path) -> anyhow::Result<String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| anyhow::anyhow!("memory operator capability path has no parent"))?;
    std::fs::create_dir_all(parent).with_context(|| {
        format!(
            "cannot create memory operator capability directory `{}`",
            parent.display()
        )
    })?;
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("memory operator capability path has no file name"))?
        .to_string_lossy();
    let staging = parent.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4().simple()
    ));
    let capability = format!(
        "{}.{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let mut staged = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&staging)
        .with_context(|| format!("cannot stage capability beside `{}`", path.display()))?;
    staged.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    staged.write_all(capability.as_bytes())?;
    staged.write_all(b"\n")?;
    staged.sync_all()?;
    drop(staged);

    match std::fs::hard_link(&staging, path) {
        Ok(()) => {
            std::fs::remove_file(&staging)?;
            std::fs::File::open(parent)?.sync_all()?;
            Ok(capability)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(&staging)?;
            read_capability(path)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&staging);
            Err(error).with_context(|| {
                format!(
                    "cannot install memory operator capability `{}`",
                    path.display()
                )
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_is_stable_private_and_rejects_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("memory-operator.capability");
        assert!(read_capability(&path).is_err());
        assert!(!path.exists(), "a read-only client must not mint authority");
        let first = load_or_create_capability(&path).unwrap();
        let second = load_or_create_capability(&path).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let symlink = temp.path().join("symlink.capability");
        std::os::unix::fs::symlink(&path, &symlink).unwrap();
        assert!(read_capability(&symlink).is_err());
    }
}
