use crate::kernel;
use miumiu_client::rpc::RpcError;
use miumiu_core::decide::Rejection;

impl From<kernel::Error> for RpcError {
    fn from(error: kernel::Error) -> Self {
        use kernel::Error as K;
        let message = sanitize_error(&error);
        match error {
            K::NotFound => Self::NotFound(message),
            K::Rejected(Rejection::Denied) => Self::Denied(message),
            K::Rejected(Rejection::Gone) => Self::Gone(message),
            K::Rejected(
                Rejection::Stale
                | Rejection::StaleGate
                | Rejection::Conflict
                | Rejection::Busy
                | Rejection::NotPending
                | Rejection::NotRunning,
            ) => Self::Conflict {
                message,
                revision: None,
            },
            K::Rejected(_) | K::Head(_) | K::Mode(_) => Self::InvalidInput(message),
            K::MemoryConflict { current } | K::SettingConflict { current } => Self::Conflict {
                message,
                revision: Some(current),
            },
            K::Stopped | K::RecoveryBlocked(_) => Self::Unavailable(message),
            K::Host(_) | K::Store(_) | K::Worker(_) => internal("kernel", &error),
        }
    }
}

pub(super) fn internal(operation: &str, error: &impl std::fmt::Display) -> RpcError {
    let message = sanitize_error(error);
    tracing::error!(operation, %message, "core operation failed");
    RpcError::Internal(message)
}

pub(super) fn encoding(error: serde_json::Error) -> RpcError {
    internal("encoding", &error)
}

pub(crate) fn invalid(error: impl std::fmt::Display) -> RpcError {
    RpcError::InvalidInput(sanitize_error(&error))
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
