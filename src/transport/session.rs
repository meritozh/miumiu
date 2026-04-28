use std::collections::HashMap;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
    pub timestamp: i64,
}

pub struct SessionManager {
    session_id: String,
    histories: HashMap<String, Vec<ChatMessage>>,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            session_id: uuid::Uuid::new_v4().to_string(),
            histories: HashMap::new(),
        }
    }

    pub fn create_session(&mut self) -> &str {
        self.session_id = uuid::Uuid::new_v4().to_string();
        &self.session_id
    }

    pub fn reset(&mut self) {
        self.session_id = uuid::Uuid::new_v4().to_string();
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn append_message(&mut self, session_id: &str, role: &str, content: &str) {
        let msg = ChatMessage {
            role: role.to_string(),
            content: content.to_string(),
            timestamp: chrono::Utc::now().timestamp_millis(),
        };
        self.histories
            .entry(session_id.to_string())
            .or_default()
            .push(msg);
    }

    pub fn get_history(&self, session_id: &str) -> &[ChatMessage] {
        self.histories
            .get(session_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }
}
