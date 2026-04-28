use crate::agent::types::AgentEvent;

pub async fn parse_sse(body: &[u8]) -> anyhow::Result<Vec<AgentEvent>> {
    let text = String::from_utf8_lossy(body);
    let mut events = Vec::new();
    let mut current_event_type = String::new();
    let mut current_data = String::new();

    for line in text.lines() {
        if let Some(event_type) = line.strip_prefix("event: ") {
            current_event_type = event_type.trim().to_string();
        } else if let Some(data) = line.strip_prefix("data: ") {
            current_data = data.trim().to_string();
        } else if line.is_empty() && !current_data.is_empty() {
            let event = match current_event_type.as_str() {
                "text_delta" => AgentEvent::TextDelta { delta: current_data.clone() },
                "tool_start" => {
                    let parsed: serde_json::Value = serde_json::from_str(&current_data)
                        .unwrap_or_default();
                    AgentEvent::ToolStart {
                        tool_name: parsed["tool_name"].as_str().unwrap_or("").to_string(),
                        tool_call_id: parsed["tool_call_id"].as_str().unwrap_or("").to_string(),
                    }
                }
                "tool_end" => {
                    let parsed: serde_json::Value = serde_json::from_str(&current_data)
                        .unwrap_or_default();
                    AgentEvent::ToolEnd {
                        tool_name: parsed["tool_name"].as_str().unwrap_or("").to_string(),
                        tool_call_id: parsed["tool_call_id"].as_str().unwrap_or("").to_string(),
                        result: parsed["result"].as_str().unwrap_or("").to_string(),
                    }
                }
                "done" => AgentEvent::Done { stop_reason: current_data.clone() },
                "error" => AgentEvent::Error { message: current_data.clone() },
                _ => AgentEvent::TextDelta { delta: current_data.clone() },
            };
            events.push(event);
            current_event_type.clear();
            current_data.clear();
        }
    }
    Ok(events)
}

pub async fn poll_health(port: u16, timeout_ms: u64) -> bool {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/health");
    match tokio::time::timeout(
        std::time::Duration::from_millis(timeout_ms),
        client.get(&url).send(),
    )
    .await
    {
        Ok(Ok(resp)) => resp.status().is_success(),
        _ => false,
    }
}

pub async fn post_new_session(port: u16) -> anyhow::Result<bool> {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/chat/new");
    let resp = client.post(&url).send().await?;
    Ok(resp.status().is_success())
}

pub async fn post_chat_turn(
    port: u16,
    message: &str,
) -> anyhow::Result<reqwest::Response> {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/chat");
    let resp = client
        .post(&url)
        .json(&serde_json::json!({ "message": message }))
        .send()
        .await?;
    Ok(resp)
}
