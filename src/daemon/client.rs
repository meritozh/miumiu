use crate::agent::types::AgentEvent;

pub async fn parse_sse(body: &[u8]) -> anyhow::Result<Vec<AgentEvent>> {
    let text = String::from_utf8_lossy(body);
    let mut events = Vec::new();
    let mut current_event_type = String::new();
    let mut current_data = String::new();

    for line in text.lines() {
        match line {
            _ if line.is_empty() && !current_data.is_empty() => {
                let event = parse_agent_event(&current_event_type, &current_data);
                events.push(event);
                current_event_type.clear();
                current_data.clear();
            }
            _ => match (line.strip_prefix("event: "), line.strip_prefix("data: ")) {
                (Some(event_type), _) => {
                    current_event_type = event_type.trim().to_string();
                }
                (_, Some(data)) => {
                    current_data = data.trim().to_string();
                }
                _ => {}
            },
        }
    }

    Ok(events)
}

fn parse_agent_event(event_type: &str, data: &str) -> AgentEvent {
    match event_type {
        "text_delta" => AgentEvent::TextDelta {
            delta: data.to_string(),
        },
        "tool_start" => {
            let parsed: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
            AgentEvent::ToolStart {
                tool_name: parsed["tool_name"].as_str().unwrap_or("").to_string(),
                tool_call_id: parsed["tool_call_id"].as_str().unwrap_or("").to_string(),
            }
        }
        "tool_end" => {
            let parsed: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
            AgentEvent::ToolEnd {
                tool_name: parsed["tool_name"].as_str().unwrap_or("").to_string(),
                tool_call_id: parsed["tool_call_id"].as_str().unwrap_or("").to_string(),
                result: parsed["result"].as_str().unwrap_or("").to_string(),
            }
        }
        "done" => AgentEvent::Done {
            stop_reason: crate::llm::types::StopReason::from_anthropic(data),
        },
        "error" => AgentEvent::Error {
            message: data.to_string(),
        },
        _ => AgentEvent::TextDelta {
            delta: data.to_string(),
        },
    }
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

pub async fn post_chat_turn(port: u16, message: &str) -> anyhow::Result<reqwest::Response> {
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/chat");
    let resp = client
        .post(&url)
        .json(&serde_json::json!({ "message": message }))
        .send()
        .await?;
    Ok(resp)
}
