//! Secret redaction for graph payloads: public API responses, planner prompts and diagnostics.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

const REDACTED: &str = "[REDACTED]";

#[derive(Clone, Copy, Default)]
pub(crate) struct RedactOpts<'a> {
    pub in_schema: bool,
    pub public: Option<(fn(&str) -> String, fn(&str) -> String)>,
    pub sensitive_strings: Option<&'a BTreeSet<String>>,
    pub zero_typed: bool,
    pub sensitive_context: bool,
}

/// Unified secret redaction for public API payloads, schemas, diagnostics, and graphs.
pub(crate) fn redact_public_json(
    value: &mut Value,
    sanitize_error: fn(&str) -> String,
    redact_tokens: fn(&str) -> String,
) {
    redact_json(
        value,
        RedactOpts {
            public: Some((sanitize_error, redact_tokens)),
            ..Default::default()
        },
    );
}

pub(crate) fn redact_with_secrets(
    value: &mut Value,
    sensitive_strings: &BTreeSet<String>,
    zero_typed: bool,
) {
    redact_json(
        value,
        RedactOpts {
            sensitive_strings: Some(sensitive_strings),
            zero_typed,
            ..Default::default()
        },
    );
}

fn redact_json(value: &mut Value, opts: RedactOpts<'_>) {
    match value {
        Value::Object(object) if opts.in_schema => {
            if let Some(Value::Object(properties)) = object.get_mut("properties") {
                for (name, schema) in properties {
                    if is_secret_key(name) {
                        if let Value::Object(obj) = schema {
                            for key in ["default", "const", "enum", "example", "examples"] {
                                obj.remove(key);
                            }
                            obj.insert("writeOnly".to_string(), Value::Bool(true));
                        }
                    }
                    redact_json(schema, opts);
                }
            }
            for (key, child) in object {
                if key != "properties" {
                    let next_schema = !matches!(
                        key.as_str(),
                        "default" | "const" | "enum" | "example" | "examples"
                    );
                    redact_json(
                        child,
                        RedactOpts {
                            in_schema: next_schema,
                            ..opts
                        },
                    );
                }
            }
        }
        Value::Object(object) => {
            for (key, child) in object {
                if let Some((err_fn, _)) = opts.public {
                    if key.to_ascii_lowercase().ends_with("schema") {
                        redact_json(
                            child,
                            RedactOpts {
                                in_schema: true,
                                ..opts
                            },
                        );
                        continue;
                    }
                    if key == "toolSchemaHashes" {
                        continue;
                    }
                    if key.eq_ignore_ascii_case("error") {
                        if let Value::String(error) = child {
                            *error = err_fn(error);
                            continue;
                        }
                    }
                    if key.eq_ignore_ascii_case("diagnostics") {
                        if let Value::Array(items) = child {
                            for item in items {
                                if let Value::String(msg) = item {
                                    *msg = err_fn(msg);
                                }
                            }
                            continue;
                        }
                    }
                }
                if opts.sensitive_context || is_secret_key(key) {
                    if opts.zero_typed {
                        *child = match child {
                            Value::Null => Value::Null,
                            Value::Bool(_) => Value::Bool(false),
                            Value::Number(_) => Value::from(0),
                            Value::String(_) => Value::String(REDACTED.to_string()),
                            Value::Array(_) => Value::Array(Vec::new()),
                            Value::Object(_) => Value::Object(Map::new()),
                        };
                    } else {
                        *child = Value::String(REDACTED.to_string());
                    }
                } else {
                    redact_json(
                        child,
                        RedactOpts {
                            in_schema: false,
                            ..opts
                        },
                    );
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json(item, opts);
            }
        }
        Value::String(text) => {
            if let Some((_, tok_fn)) = opts.public {
                let redacted = tok_fn(text);
                if redacted.contains("<redacted>") {
                    *text = redacted;
                    return;
                }
            }
            if opts.sensitive_context
                || opts.sensitive_strings.is_some_and(|s| s.contains(text))
                || looks_like_credential(text)
            {
                *text = REDACTED.to_string();
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub(crate) fn collect_sensitive_strings(
    value: &Value,
    sensitive_context: bool,
    output: &mut BTreeSet<String>,
) {
    match value {
        Value::Object(object) => {
            for (key, child) in object {
                collect_sensitive_strings(child, sensitive_context || is_secret_key(key), output);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_sensitive_strings(item, sensitive_context, output);
            }
        }
        Value::String(text) if sensitive_context || looks_like_credential(text) => {
            output.insert(text.clone());
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

pub(crate) fn is_secret_key(key: &str) -> bool {
    let normalized = key
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    matches!(
        normalized.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "token"
            | "accesstoken"
            | "refreshtoken"
            | "apikey"
            | "authorization"
            | "cookie"
            | "sessioncookie"
            | "privatekey"
            | "clientsecret"
            | "accesskey"
            | "secretkey"
            | "credential"
            | "credentials"
    ) || normalized.ends_with("password")
        || normalized.ends_with("passwd")
        || normalized.ends_with("secret")
        || normalized.ends_with("token")
        || normalized.ends_with("apikey")
        || normalized.ends_with("privatekey")
        || normalized.ends_with("clientsecret")
}

fn looks_like_credential(text: &str) -> bool {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("bearer ")
        || lower.contains("basic ")
        || lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("xox")
        || trimmed.starts_with("AIza")
        || trimmed.contains("-----BEGIN PRIVATE KEY-----")
    {
        return true;
    }
    let jwt_like = trimmed.len() >= 32
        && trimmed.split('.').count() == 3
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    let entropy_like = trimmed.len() >= 32
        && !trimmed.chars().any(char::is_whitespace)
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '+' | '/' | '='))
        && trimmed.chars().any(|ch| ch.is_ascii_lowercase())
        && trimmed.chars().any(|ch| ch.is_ascii_uppercase())
        && trimmed.chars().any(|ch| ch.is_ascii_digit());
    jwt_like || entropy_like
}
