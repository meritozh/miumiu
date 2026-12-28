use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::Response,
};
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
