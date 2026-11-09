use mmdb::context::RecordPin;
use rig_core::completion::{AssistantContent, Message, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub fn estimate_window_tokens(prefix_bytes: usize, body_bytes: usize, messages: usize) -> usize {
    prefix_bytes
        .saturating_add(body_bytes)
        .div_ceil(2)
        .saturating_add(messages.saturating_mul(32))
        .saturating_add(128)
}
/// A conservative byte-based estimate, with extra framing and safety space.
/// Catalog limits constrain the explicit cap; unknown catalog data requires it.
pub struct WindowBudget {
    pub input_tokens: usize,
    pub output_tokens: usize,
    pub checkpoint_tokens: usize,
}

impl WindowBudget {
    pub fn resolve(
        context: u32,
        input: Option<u32>,
        output: u32,
        explicit: Option<usize>,
    ) -> anyhow::Result<Self> {
        let context = match (context, explicit) {
            (0, None) => anyhow::bail!(
                "model context limit is unknown; configure an explicit context budget"
            ),
            (0, Some(cap)) => cap,
            (known, Some(cap)) => (known as usize).min(cap),
            (known, None) => known as usize,
        };
        anyhow::ensure!(
            context >= 2048,
            "context budget must be at least 2048 tokens"
        );
        let output_tokens = if output == 0 { 4096 } else { output as usize }
            .min(4096)
            .min(context / 4);
        let input_tokens = context
            .saturating_sub(output_tokens + context / 10)
            .min(input.filter(|n| *n > 0).map_or(usize::MAX, |n| n as usize));
        anyhow::ensure!(input_tokens >= 1024, "model input budget is too small");
        Ok(Self {
            input_tokens,
            output_tokens,
            checkpoint_tokens: (context / 8).clamp(256, 1536),
        })
    }

    pub fn tool_bytes(&self, calls: usize) -> usize {
        (self.input_tokens / 4 / calls.max(1)).max(128)
    }

    pub fn cost(
        history: &[Message],
        system: Option<&str>,
        tools: &[ToolDefinition],
    ) -> anyhow::Result<usize> {
        Ok(estimate_window_tokens(
            system.unwrap_or_default().len() + serde_json::to_vec(tools)?.len(),
            serde_json::to_vec(history)?.len(),
            history.len(),
        ))
    }
}

/// Keep the reference intact even when the model receives only an excerpt.
/// The full tool result was already committed before this function is called.
pub fn bounded_tool_output(output: &str, max_bytes: usize) -> String {
    if output.len() <= max_bytes {
        return output.to_owned();
    }
    let parsed: Value = serde_json::from_str(output).unwrap_or(Value::Null);
    if let Some(text_page) = bounded_text_page(&parsed, max_bytes) {
        return text_page;
    }
    let mut end = max_bytes.saturating_sub(256).min(output.len());
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    serde_json::json!({ "excerpt": &output[..end], "truncated": true,
        "source": parsed.get("source"), "read": "Use context read with the source pin and a bounded offset/limit." }).to_string()
}

/// Shorten a decoded context page without losing its original pin or advancing
/// past text omitted from the model window. The full page is already durable.
fn bounded_text_page(value: &Value, max_bytes: usize) -> Option<String> {
    let page = value.get("result")?;
    let text = page.get("text")?.as_str()?;
    let offset = page.get("offset")?.as_u64()?;
    let total = page.get("total_bytes")?.as_u64()?;
    let _pin: RecordPin = serde_json::from_value(page.get("pin")?.clone()).ok()?;
    if offset.checked_add(text.len() as u64)? > total {
        return None;
    }
    let mut shortened = value.clone();
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    loop {
        shortened["result"]["text"] = Value::String(text[..end].to_owned());
        let next = offset + end as u64;
        shortened["result"]["next_offset"] =
            serde_json::to_value((next < total).then_some(next)).ok()?;
        let encoded = serde_json::to_string(&shortened).ok()?;
        if encoded.len() <= max_bytes && (end > 0 || text.is_empty()) {
            return Some(encoded);
        }
        if end == 0 {
            return None;
        }
        // JSON escaping can make the excess larger than the raw text. Keep a
        // smaller nonempty candidate instead of discarding the page metadata.
        end = end.saturating_sub(
            encoded
                .len()
                .saturating_sub(max_bytes)
                .clamp(1, end.div_ceil(2)),
        );
        while !text.is_char_boundary(end) {
            end -= 1;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointSummary {
    pub goal: String,
    pub constraints: Vec<String>,
    pub progress: Vec<String>,
    pub next_step: String,
}

/// A bounded recovery input made from available originals. It is never a
/// replacement summary: the model must save/read-confirm its checkpoint before
/// this input can replace the old working window. Protocol pairs stay together.
pub fn recovery_view(
    history: &[Message],
    max_bytes: usize,
    session: &str,
    latest_user: Option<&RecordPin>,
) -> anyhow::Result<Vec<Message>> {
    let notice = Message::user(format!("Recover this continuous session from its original history. Earlier content is omitted from this bounded input. Use context history/search/read to recover missing goals, constraints and facts; never repeat an action to recover a missing result. Session: {session}. Latest user source: {}.", serde_json::to_string(&latest_user)?));
    let mut used = serde_json::to_vec(&notice)?.len();
    let mut groups = Vec::new();
    let mut index = 0;
    while index < history.len() {
        let start = index;
        let tool_calls = matches!(&history[index], Message::Assistant { content, .. } if content.iter().any(|content| matches!(content, AssistantContent::ToolCall(_))));
        index += 1;
        if tool_calls
            && index < history.len()
            && matches!(&history[index], Message::User { content } if content.iter().any(|part| matches!(part, rig_core::message::UserContent::ToolResult(_))))
        {
            index += 1;
        }
        groups.push(&history[start..index]);
    }
    let mut selected = Vec::new();
    for group in groups.into_iter().rev() {
        let bytes = serde_json::to_vec(group)?.len();
        if used.saturating_add(bytes) <= max_bytes {
            used += bytes;
            selected.push(group);
        }
    }
    selected.reverse();
    let mut result = vec![notice];
    result.extend(selected.into_iter().flatten().cloned());
    anyhow::ensure!(
        serde_json::to_vec(&result)?.len() <= max_bytes + 64,
        "recovery notice exceeds the window budget"
    );
    Ok(result)
}
