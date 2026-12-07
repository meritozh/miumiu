//! Bounded reference expansion. Human text stays separate from model context.
pub(crate) const MAX_FILE_REFERENCES: usize = 6;
const MAX_FILE_CONTEXT_BYTES: usize = 128 * 1024;

pub(crate) async fn build_file_reference_prefix(
    daemon: &crate::daemon::client::DaemonClient,
    session_id: &str,
    user_input: &str,
) -> String {
    let references = extract_file_references(user_input);
    if references.is_empty() {
        return String::new();
    }

    let mut blocks = Vec::new();
    for path in references {
        let input = serde_json::json!({ "path": path });
        let operation_id = uuid::Uuid::new_v4().to_string();
        match daemon
            .post_json::<crate::daemon::protocol::ToolExecuteResponse, _>(
                "/v1/tools/execute",
                &crate::daemon::protocol::ToolExecuteRequest {
                    operation_id: operation_id.clone(),
                    session_id: session_id.to_string(),
                    tool: "read".to_string(),
                    input,
                },
            )
            .await
        {
            Ok(response) if response.result.success => {
                let result = response.result;
                let content = result.output["content"].as_str().unwrap_or_default();
                let (content, capped) = truncate_utf8_bytes(content, MAX_FILE_CONTEXT_BYTES);
                let truncated = capped || result.output["truncated"].as_bool().unwrap_or(false);
                let truncated_attr = if truncated {
                    r#" truncated="true""#
                } else {
                    ""
                };
                blocks.push(format!(
                    r#"<file path="{}"{truncated_attr}>
{content}
</file>"#,
                    escape_xml_attr(&path),
                ));
            }
            Ok(response) => {
                let error = response
                    .result
                    .error
                    .unwrap_or_else(|| "read failed".to_string());
                blocks.push(format!(
                    r#"<file path="{}" error="{}" operation="{}" />"#,
                    escape_xml_attr(&path),
                    escape_xml_attr(&error),
                    response.operation_id,
                ));
            }
            Err(error) => blocks.push(format!(
                r#"<file path="{}" error="{}" operation="{}" />"#,
                escape_xml_attr(&path),
                escape_xml_attr(&error.to_string()),
                operation_id,
            )),
        }
    }

    format!("Referenced files:\n{}", blocks.join("\n\n"))
}

pub(crate) fn extract_file_references(input: &str) -> Vec<String> {
    let mut references = Vec::new();
    for token in input.split_whitespace() {
        let Some(raw) = token.strip_prefix('@') else {
            continue;
        };
        let path = normalize_file_reference(raw);
        if path.is_empty()
            || !looks_like_file_reference(&path)
            || references.iter().any(|existing| existing == &path)
        {
            continue;
        }
        references.push(path);
        if references.len() >= MAX_FILE_REFERENCES {
            break;
        }
    }
    references
}

fn normalize_file_reference(raw: &str) -> String {
    let trimmed = raw
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
        .trim_end_matches([',', '.', ';', ':', ')', ']', '}']);
    strip_line_suffix(trimmed).to_string()
}

fn strip_line_suffix(path: &str) -> &str {
    match path.rsplit_once(':') {
        Some((base, line)) if !base.is_empty() && line.chars().all(|c| c.is_ascii_digit()) => base,
        _ => path,
    }
}

fn looks_like_file_reference(path: &str) -> bool {
    path.contains('/') || path.contains('.')
}

pub(crate) fn truncate_utf8_bytes(content: &str, max_bytes: usize) -> (&str, bool) {
    if content.len() <= max_bytes {
        return (content, false);
    }

    // ponytail: fixed prompt cap; replace with token budgeting if this gets too blunt.
    let mut end = max_bytes;
    while !content.is_char_boundary(end) {
        end -= 1;
    }
    (&content[..end], true)
}

pub(crate) fn escape_xml_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
