use crate::llm::router::{LlmRouter, LlmRouterTrait};
use crate::llm::types::{ChatMessage, ChatRequest, TaskType};
use mmdb::core::Error;
use mmdb::{AgentClient, AgentRequest, AgentResponse, AgentRole, ClientFuture};
use std::sync::Arc;

const DREAM_PROMPT: &str = "\
You maintain an agent memory graph. Return only one JSON object with exactly \
these fields: nodes, edges, supersede, explanation. Every new node must cite \
source ids from the request. Node kind must be Fact or Entity. Text content is \
encoded as {\"Text\":\"...\"}. Do not modify raw episodes or invent evidence.";

const LAWYER_PROMPT: &str = "\
You adjudicate retrieved agent memories. Return only one JSON object with these \
fields: accepted_candidate_ids, rejected_candidate_ids, final_order, annotations, \
cited_evidence_ids, unresolved_conflicts, proposals. Use only ids and revisions \
present in the supplied evidence. Use an empty proposals array unless a change \
is clearly required.";

pub const CLIENT_ID: &str = "miumiu_memory_agents";

pub struct MemoryAgentClient {
    router: Arc<LlmRouter>,
}

impl MemoryAgentClient {
    pub fn new(router: Arc<LlmRouter>) -> Self {
        Self { router }
    }
}

impl AgentClient for MemoryAgentClient {
    fn call<'a>(&'a self, request: AgentRequest) -> ClientFuture<'a, AgentResponse> {
        Box::pin(async move {
            let system_prompt = match request.role {
                AgentRole::Dreamer => DREAM_PROMPT,
                AgentRole::Lawyer => LAWYER_PROMPT,
            };
            let response = self
                .router
                .chat(ChatRequest {
                    messages: vec![
                        ChatMessage::System(system_prompt.to_string()),
                        ChatMessage::User(request.payload.to_string()),
                    ],
                    task_type: TaskType::General,
                    system_prompt: None,
                    max_tokens: Some(4000),
                    temperature: Some(0.0),
                    tools: Vec::new(),
                })
                .await
                .map_err(|error| Error::Storage(format!("memory agent request failed: {error}")))?;
            let text = response
                .content
                .ok_or_else(|| Error::InvalidArgument("memory agent returned no text".into()))?;
            let payload = serde_json::from_str(strip_json_fence(&text)).map_err(|error| {
                Error::InvalidArgument(format!("memory agent returned invalid JSON: {error}"))
            })?;
            Ok(AgentResponse { payload })
        })
    }
}

fn strip_json_fence(text: &str) -> &str {
    let text = text.trim();
    let text = text.strip_prefix("```json").unwrap_or(text);
    let text = text.strip_prefix("```").unwrap_or(text);
    text.strip_suffix("```").unwrap_or(text).trim()
}

#[cfg(test)]
mod tests {
    use super::strip_json_fence;

    #[test]
    fn strips_optional_json_fence() {
        assert_eq!(
            strip_json_fence("```json\n{\"ok\":true}\n```"),
            "{\"ok\":true}"
        );
        assert_eq!(strip_json_fence("{\"ok\":true}"), "{\"ok\":true}");
    }
}
