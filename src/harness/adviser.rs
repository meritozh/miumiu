//! Optional bounded advice. Only the host can select an already eligible profile.
use super::{routing::HarnessRouter, RoutingDecision};
use crate::{
    llm::types::{ChatMessage, ChatRequest, TaskType},
    runtime::execution::{ExecutionHandle, ModelCallKind},
};
use anyhow::Result;
use mmdb::StateMutation;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

const NS: &str = "runtime.harness_advice_v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Suggestion {
    candidate_id: String,
    reason: String,
}

impl HarnessRouter {
    pub(super) async fn advise(
        &self,
        run: &str,
        decision: &mut RoutingDecision,
        lease: Option<&ExecutionHandle>,
        bounded: bool,
    ) -> Result<()> {
        let Some(c) = self.components.get().filter(|c| c.advise) else {
            return Ok(());
        };
        if bounded || matches!(decision.reason.as_str(), "fixed" | "user_preference") {
            return Ok(());
        }
        let eligible = decision
            .candidates
            .iter()
            .filter(|c| c.available)
            .map(|c| {
                json!({
                    "id":c.profile_id,"capabilities":c.capabilities,"cost":null,"latency":null
                })
            })
            .collect::<Vec<_>>();
        if eligible.len() < 2 {
            return Ok(());
        }
        let category = if lease.is_some() {
            "background_work"
        } else if eligible
            .iter()
            .all(|c| c["capabilities"]["read_only"] == true)
        {
            "repository_review"
        } else {
            "conversation"
        };
        let summary = json!({"task_category":category,"eligible":eligible});
        let digest = blake3::hash(&serde_json::to_vec(&summary)?)
            .to_hex()
            .to_string();
        let key = format!("{run}/{digest}");
        let before = json!({"state":"requested","input_digest":digest,"usage":null});
        let pending = StateMutation::Put {
            key: key.as_bytes().to_vec(),
            value: before,
            expected_revision: Some(0),
        };
        let fact = match self.state.apply(NS, vec![pending]) {
            Ok(()) => {
                let request=ChatRequest{task_type:TaskType::General,messages:vec![ChatMessage::User(summary.to_string())],
                    system_prompt:Some("Choose one eligible harness. Return only a JSON object with candidate_id and a short reason.".into()),max_tokens:Some(128),temperature:Some(0.),tools:vec![],reasoning_effort:None};
                let response = tokio::time::timeout(Duration::from_secs(8), async {
                    if let Some(lease) = lease {
                        c.model
                            .work_chat(
                                lease,
                                ModelCallKind::Planner,
                                format!("harness-advice-{run}"),
                                request,
                            )
                            .await
                    } else {
                        c.model.suggest_harness(request).await
                    }
                })
                .await;
                let (suggestion, usage) = match response {
                    Ok(Ok(reply)) if reply.tool_calls.is_empty() => (
                        reply
                            .content
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<Suggestion>(s).ok()),
                        reply.usage,
                    ),
                    _ => (None, None),
                };
                let selection = suggestion
                    .filter(|s| {
                        s.reason.len() <= 512
                            && !s.reason.trim().is_empty()
                            && decision
                                .candidates
                                .iter()
                                .any(|c| c.available && c.profile_id == s.candidate_id)
                    })
                    .map(|s| json!({"candidate_id":s.candidate_id,"reason":s.reason}));
                let fact = json!({"state":"finished","input_digest":digest,"selection":selection,"usage":usage});
                self.state.apply(
                    NS,
                    vec![StateMutation::Put {
                        key: key.as_bytes().to_vec(),
                        value: fact.clone(),
                        expected_revision: Some(1),
                    }],
                )?;
                fact
            }
            Err(mmdb::core::Error::StateRevisionConflict { .. }) => self
                .state
                .get(NS, &key)?
                .map(|row| row.value)
                .unwrap_or(Value::Null),
            Err(e) => return Err(e.into()),
        };
        if let Some(candidate) = fact["selection"]["candidate_id"].as_str().and_then(|id| {
            decision
                .candidates
                .iter()
                .find(|c| c.available && c.profile_id == id)
        }) {
            decision.selected = Some(candidate.profile_id.clone());
            decision.profile_rev = Some(candidate.profile_rev.clone());
            decision.reason = "agent_suggestion".into();
        }
        decision.advice = Some(fact);
        Ok(())
    }
}
