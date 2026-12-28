use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

#[derive(Debug)]
pub(super) struct ApiError(pub StatusCode, pub Value);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

impl ApiError {
    pub(super) fn status(code: StatusCode, msg: impl Into<String>) -> Self {
        Self(code, json!({ "ok": false, "error": msg.into() }))
    }
    pub(super) fn bad_request(msg: impl Into<String>) -> Self {
        Self::status(StatusCode::BAD_REQUEST, msg)
    }
    pub(super) fn not_found(msg: impl Into<String>) -> Self {
        Self::status(StatusCode::NOT_FOUND, msg)
    }
    pub(super) fn internal(operation: &str, error: &anyhow::Error) -> Self {
        tracing::error!(operation, "daemon operation failed: {error}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "ok": false, "operation": operation, "error": sanitize_error(error) }),
        )
    }
}
pub(super) fn sanitize_error(err: &impl std::fmt::Display) -> String {
    sanitize_error_str(&err.to_string())
}

fn sanitize_error_str(err: &str) -> String {
    let mut out = String::with_capacity(err.len());
    let mut chars = err.chars().peekable();
    while let Some(c) = chars.next() {
        let is_path = c == '/' || (c == '~' && chars.peek() == Some(&'/'));
        if is_path {
            while let Some(&nc) = chars.peek() {
                if matches!(nc, ' ' | '\n' | '\t' | ',' | ')' | ']') {
                    break;
                }
                chars.next();
            }
            out.push_str("<path>");
        } else {
            out.push(c);
        }
    }
    let sanitized = redact_secret_tokens(&out);
    if sanitized.is_empty() {
        "internal error".to_string()
    } else {
        sanitized
    }
}

fn redact_secret_tokens(value: &str) -> String {
    let mut redact_next = false;
    value
        .split_whitespace()
        .map(|word| {
            let norm = word
                .trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']'))
                .to_ascii_lowercase();
            let secret = redact_next
                || [
                    "sk-",
                    "ghp_",
                    "github_pat_",
                    "xoxb-",
                    "xoxp-",
                    "api_key=",
                    "apikey=",
                    "access_token=",
                    "token=",
                ]
                .iter()
                .any(|prefix| norm.starts_with(prefix));
            redact_next = norm == "bearer" || norm.ends_with("authorization:");
            if secret {
                "<redacted>"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn daemon_errors_redact_bearer_tokens_and_paths() {
        let redacted = super::sanitize_error(&"Bearer top-secret-token /private/path");
        assert_eq!(redacted, "Bearer <redacted> <path>");
    }
}
