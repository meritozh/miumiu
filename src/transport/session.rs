#[derive(Debug, Clone)]
pub struct SessionManager {
    session_id: String,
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
        }
    }

    pub fn create_session(&mut self) -> &str {
        self.session_id = uuid::Uuid::new_v4().to_string();
        &self.session_id
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}
