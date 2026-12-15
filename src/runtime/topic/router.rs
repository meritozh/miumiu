//! Lightweight inbound topic pre-router with deterministic zero-LLM fast paths,
//! bounded 4 KiB prompt budget, provider trust boundary enforcement, 3s timeout,
//! and deterministic fallback.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use async_trait::async_trait;
use miumiu_contracts::llm::{ChatMessage, ChatRequest, RouteConfig, TaskType};
use miumiu_contracts::topic::{
    TopicRecord, TopicRouteDecision, TopicRouteKind, TopicRouteSource, TopicStatus,
};
use miumiu_core::TopicId;
use serde::{Deserialize, Serialize};

use crate::llm::registry::Registry;
use crate::llm::router::LlmRouter;
use crate::llm::router::LlmRouterTrait;

use super::registry::{format_title_from_input, truncate_utf8_bytes, TopicRegistry};

pub const MAX_ROUTER_INPUT_BYTES: usize = 4096;
pub const MAX_CANDIDATE_TOPICS: usize = 16;
pub const MAX_CANDIDATE_CARD_BYTES: usize = 200;
pub const MAX_USER_TEXT_BYTES: usize = 1024;
pub const MAX_RECENT_TURNS: usize = 3;
pub const ROUTER_MAX_TOKENS: u32 = 160;
pub const ROUTER_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopicCandidateSummary {
    pub topic_id: TopicId,
    pub title: String,
    pub status: TopicStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub has_pending_attention: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_prompt: Option<String>,
    pub linked_work_count: usize,
    pub is_focus: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentTurnExcerpt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<TopicId>,
    pub user: String,
    pub assistant: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicRouterInput {
    pub session_id: String,
    pub candidates: Vec<TopicCandidateSummary>,
    pub projects: Vec<String>,
    pub recent_turns: Vec<RecentTurnExcerpt>,
    pub user_text: String,
    pub rendered_prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RawTopicClassification {
    Continue {
        #[serde(default)]
        topic_id: Option<TopicId>,
        #[serde(default)]
        referenced_topic_ids: Vec<TopicId>,
    },
    Switch {
        topic_id: TopicId,
        #[serde(default)]
        referenced_topic_ids: Vec<TopicId>,
    },
    NewTopic {
        title: String,
        #[serde(default)]
        project_id: Option<String>,
        #[serde(default)]
        referenced_topic_ids: Vec<TopicId>,
    },
    Ambiguous {
        candidates: Vec<TopicId>,
    },
}

#[derive(Debug, Clone)]
pub struct TopicRouteRequest {
    pub session_id: String,
    pub user_text: String,
    pub explicit_topic_id: Option<TopicId>,
    pub reply_to_item_id: Option<String>,
    pub projects: Vec<String>,
    pub recent_turns: Vec<RecentTurnExcerpt>,
}

/// Variable seam for lightweight inbound topic classification.
/// Exactly two implementations exist: `LlmTopicClassifier` (production) and
/// `RuleTopicClassifier` (offline deterministic test double).
#[async_trait]
pub trait TopicClassifier: Send + Sync {
    async fn classify(&self, prompt: TopicRouterInput) -> Result<RawTopicClassification>;
}

const ROUTER_SYSTEM_PROMPT: &str = "\
You are a lightweight inbound topic classifier for a multi-topic single-session chat.\n\
Given candidate topics, registered project names, recent brief turns (no tool output), and the current user message, output ONLY one JSON object matching one of:\n\
- {\"action\":\"continue\",\"topic_id\":\"<uuid>\",\"referenced_topic_ids\":[]}\n\
- {\"action\":\"switch\",\"topic_id\":\"<uuid>\",\"referenced_topic_ids\":[]}\n\
- {\"action\":\"new_topic\",\"title\":\"<short title>\",\"project_id\":null,\"referenced_topic_ids\":[]}\n\
- {\"action\":\"ambiguous\",\"candidates\":[\"<uuid1>\",\"<uuid2>\"]}\n\
Rules:\n\
1. Use \"ambiguous\" when multiple topics are awaiting user reply and the user message is a short unanchored reply (e.g. \"yes\", \"agreed\", \"go ahead\") that could plausibly belong to more than one waiting topic.\n\
2. Use \"switch\" if the user clearly resumes a non-focus or suspended topic.\n\
3. Use \"new_topic\" only when the user starts a distinct subject.\n\
4. Include any cross-referenced sibling topic IDs in \"referenced_topic_ids\".\n\
5. Output raw JSON only with no explanation.";

/// Selects the model route task for topic classification while enforcing the
/// provider trust boundary (`TaskType::TopicRouter` -> `TaskType::General`,
/// falling back to `TaskType::Chat` if the chosen route crosses an untrusted
/// provider outside `chat.provider` U `llm.memoryInference.trustedProviders`).
pub fn select_trusted_router_task(registry: &Registry) -> TaskType {
    let candidate_task = if registry.route_for(TaskType::TopicRouter).is_some() {
        TaskType::TopicRouter
    } else {
        TaskType::General
    };
    let Some(candidate_route) = registry.route_for(candidate_task) else {
        return TaskType::Chat;
    };
    let Some(chat_route) = registry.route_for(TaskType::Chat) else {
        return candidate_task;
    };
    let mut allowed: BTreeSet<String> = registry
        .trusted_memory_providers()
        .into_iter()
        .map(|p| p.as_route_name().to_string())
        .collect();
    allowed.insert(chat_route.provider);
    if route_chain_trusted(&candidate_route, &allowed) {
        candidate_task
    } else {
        TaskType::Chat
    }
}

fn route_chain_trusted(route: &RouteConfig, allowed: &BTreeSet<String>) -> bool {
    if !allowed.contains(&route.provider) {
        return false;
    }
    match &route.fallback {
        Some(fallback) => route_chain_trusted(fallback, allowed),
        None => true,
    }
}

pub struct LlmTopicClassifier {
    router: Arc<LlmRouter>,
}

impl LlmTopicClassifier {
    pub fn new(router: Arc<LlmRouter>) -> Arc<Self> {
        Arc::new(Self { router })
    }
}

#[async_trait]
impl TopicClassifier for LlmTopicClassifier {
    async fn classify(&self, prompt: TopicRouterInput) -> Result<RawTopicClassification> {
        let task_type = select_trusted_router_task(self.router.registry());
        let request = ChatRequest {
            messages: vec![ChatMessage::User(prompt.rendered_prompt)],
            task_type,
            system_prompt: Some(ROUTER_SYSTEM_PROMPT.to_string()),
            max_tokens: Some(ROUTER_MAX_TOKENS),
            temperature: Some(0.0),
            tools: Vec::new(),
            reasoning_effort: None,
        };
        let reply = self.router.chat(request).await?;
        let raw = reply.content.unwrap_or_default();
        parse_raw_classification(&raw)
    }
}

fn parse_raw_classification(raw: &str) -> Result<RawTopicClassification> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    if let Ok(parsed) = serde_json::from_str::<RawTopicClassification>(stripped) {
        return Ok(parsed);
    }
    if let (Some(start), Some(end)) = (stripped.find('{'), stripped.rfind('}')) {
        if start < end {
            return Ok(serde_json::from_str(&stripped[start..=end])?);
        }
    }
    bail!("topic router returned invalid JSON classification")
}

/// Deterministic offline test double for `TopicClassifier`.
pub struct RuleTopicClassifier {
    handler: Arc<
        dyn Fn(TopicRouterInput) -> futures::future::BoxFuture<'static, Result<RawTopicClassification>>
            + Send
            + Sync,
    >,
}

impl RuleTopicClassifier {
    pub fn new(
        handler: impl Fn(TopicRouterInput) -> Result<RawTopicClassification> + Send + Sync + 'static,
    ) -> Arc<Self> {
        let handler = Arc::new(handler);
        Arc::new(Self {
            handler: Arc::new(move |input| {
                let handler = Arc::clone(&handler);
                Box::pin(async move { handler(input) })
            }),
        })
    }

    pub fn async_fn<F, Fut>(handler: F) -> Arc<Self>
    where
        F: Fn(TopicRouterInput) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<RawTopicClassification>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        Arc::new(Self {
            handler: Arc::new(move |input| {
                let handler = Arc::clone(&handler);
                Box::pin(async move { handler(input).await })
            }),
        })
    }
}

#[async_trait]
impl TopicClassifier for RuleTopicClassifier {
    async fn classify(&self, prompt: TopicRouterInput) -> Result<RawTopicClassification> {
        (self.handler)(prompt).await
    }
}

pub struct TopicRouter {
    registry: Arc<TopicRegistry>,
    classifier: Option<Arc<dyn TopicClassifier>>,
    timeout: Duration,
}

impl TopicRouter {
    pub fn new(
        registry: Arc<TopicRegistry>,
        classifier: Option<Arc<dyn TopicClassifier>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            classifier,
            timeout: ROUTER_TIMEOUT,
        })
    }

    pub fn with_timeout(
        registry: Arc<TopicRegistry>,
        classifier: Option<Arc<dyn TopicClassifier>>,
        timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            classifier,
            timeout,
        })
    }

    pub fn registry(&self) -> &Arc<TopicRegistry> {
        &self.registry
    }

    pub async fn route(&self, req: TopicRouteRequest) -> Result<TopicRouteDecision> {
        let snapshot = self.registry.list_topics(&req.session_id)?;

        // Fast path 1: explicit topic_id anchor (0 LLM calls).
        if let Some(explicit_id) = req.explicit_topic_id {
            if !snapshot.topics.iter().any(|t| t.topic_id == explicit_id) {
                bail!(
                    "topic '{explicit_id}' does not belong to session '{}'",
                    req.session_id
                );
            }
            let kind = if snapshot.focus_topic_id == Some(explicit_id) {
                TopicRouteKind::Continue
            } else {
                TopicRouteKind::Switch
            };
            self.registry
                .touch_topic(&req.session_id, explicit_id, TopicRouteSource::ExplicitAnchor)?;
            return Ok(TopicRouteDecision {
                focus_topic_id: explicit_id,
                referenced_topic_ids: Vec::new(),
                kind,
                source: TopicRouteSource::ExplicitAnchor,
            });
        }

        // Fast path 2: explicit reply_to_item_id anchor (0 LLM calls).
        if let Some(item_id) = req.reply_to_item_id.as_deref() {
            if let Some(target_id) = self.registry.lookup_item_topic(&req.session_id, item_id)? {
                if snapshot.topics.iter().any(|t| t.topic_id == target_id) {
                    let kind = if snapshot.focus_topic_id == Some(target_id) {
                        TopicRouteKind::Continue
                    } else {
                        TopicRouteKind::Switch
                    };
                    self.registry.touch_topic(
                        &req.session_id,
                        target_id,
                        TopicRouteSource::ExplicitAnchor,
                    )?;
                    return Ok(TopicRouteDecision {
                        focus_topic_id: target_id,
                        referenced_topic_ids: Vec::new(),
                        kind,
                        source: TopicRouteSource::ExplicitAnchor,
                    });
                }
            }
        }

        // Fast path 3: cold start (0 LLM calls).
        if snapshot.topics.is_empty() {
            let title = format_title_from_input(&req.user_text);
            let created = self.registry.create_topic(
                &req.session_id,
                title.clone(),
                None,
                None,
                TopicRouteSource::ColdStart,
            )?;
            return Ok(TopicRouteDecision {
                focus_topic_id: created.topic_id,
                referenced_topic_ids: Vec::new(),
                kind: TopicRouteKind::NewTopic {
                    title: created.title,
                    project_id: None,
                },
                source: TopicRouteSource::ColdStart,
            });
        }

        // Lightweight pre-routing classifier path.
        let Some(classifier) = &self.classifier else {
            return self.fallback_decision(&req.session_id, snapshot.focus_topic_id, &snapshot.topics);
        };
        let input = build_router_input(
            &req.session_id,
            snapshot.focus_topic_id,
            &snapshot.topics,
            &req.projects,
            &req.recent_turns,
            &req.user_text,
        );
        let classified = match tokio::time::timeout(self.timeout, classifier.classify(input)).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                tracing::warn!(session = %req.session_id, error = %error, "topic pre-router failed; falling back to focus topic");
                return self.fallback_decision(
                    &req.session_id,
                    snapshot.focus_topic_id,
                    &snapshot.topics,
                );
            }
            Err(_) => {
                tracing::warn!(session = %req.session_id, "topic pre-router timed out; falling back to focus topic");
                return self.fallback_decision(
                    &req.session_id,
                    snapshot.focus_topic_id,
                    &snapshot.topics,
                );
            }
        };

        self.apply_classification(&req, snapshot.focus_topic_id, &snapshot.topics, classified)
    }

    fn apply_classification(
        &self,
        req: &TopicRouteRequest,
        prev_focus: Option<TopicId>,
        topics: &[TopicRecord],
        classified: RawTopicClassification,
    ) -> Result<TopicRouteDecision> {
        let valid_ids: HashSet<TopicId> = topics.iter().map(|t| t.topic_id).collect();
        let sanitize_refs = |refs: Vec<TopicId>, focus: TopicId| -> Vec<TopicId> {
            let mut seen = HashSet::from([focus]);
            refs.into_iter()
                .filter(|id| valid_ids.contains(id) && seen.insert(*id))
                .collect()
        };

        match classified {
            RawTopicClassification::Continue {
                topic_id,
                referenced_topic_ids,
            } => {
                let target = topic_id
                    .filter(|id| valid_ids.contains(id))
                    .or_else(|| prev_focus.filter(|id| valid_ids.contains(id)))
                    .or_else(|| most_recent_topic(topics));
                let Some(target_id) = target else {
                    return self.fallback_decision(&req.session_id, prev_focus, topics);
                };
                self.registry
                    .touch_topic(&req.session_id, target_id, TopicRouteSource::ModelRouter)?;
                Ok(TopicRouteDecision {
                    focus_topic_id: target_id,
                    referenced_topic_ids: sanitize_refs(referenced_topic_ids, target_id),
                    kind: TopicRouteKind::Continue,
                    source: TopicRouteSource::ModelRouter,
                })
            }
            RawTopicClassification::Switch {
                topic_id,
                referenced_topic_ids,
            } => {
                if !valid_ids.contains(&topic_id) {
                    return self.fallback_decision(&req.session_id, prev_focus, topics);
                }
                self.registry
                    .touch_topic(&req.session_id, topic_id, TopicRouteSource::ModelRouter)?;
                let kind = if prev_focus == Some(topic_id) {
                    TopicRouteKind::Continue
                } else {
                    TopicRouteKind::Switch
                };
                Ok(TopicRouteDecision {
                    focus_topic_id: topic_id,
                    referenced_topic_ids: sanitize_refs(referenced_topic_ids, topic_id),
                    kind,
                    source: TopicRouteSource::ModelRouter,
                })
            }
            RawTopicClassification::NewTopic {
                title,
                project_id,
                referenced_topic_ids,
            } => {
                let valid_project = project_id
                    .filter(|pid| req.projects.iter().any(|known| known == pid));
                let title = if title.trim().is_empty() {
                    format_title_from_input(&req.user_text)
                } else {
                    title
                };
                let created = self.registry.create_topic(
                    &req.session_id,
                    title,
                    valid_project.clone(),
                    None,
                    TopicRouteSource::ModelRouter,
                )?;
                Ok(TopicRouteDecision {
                    focus_topic_id: created.topic_id,
                    referenced_topic_ids: sanitize_refs(referenced_topic_ids, created.topic_id),
                    kind: TopicRouteKind::NewTopic {
                        title: created.title,
                        project_id: valid_project,
                    },
                    source: TopicRouteSource::ModelRouter,
                })
            }
            RawTopicClassification::Ambiguous { candidates } => {
                let mut seen = HashSet::new();
                let valid_candidates: Vec<TopicId> = candidates
                    .into_iter()
                    .filter(|id| valid_ids.contains(id) && seen.insert(*id))
                    .collect();
                if valid_candidates.len() < 2 {
                    return self.fallback_decision(&req.session_id, prev_focus, topics);
                }
                let focus_topic_id = prev_focus
                    .filter(|id| valid_candidates.contains(id))
                    .unwrap_or(valid_candidates[0]);
                let referenced_topic_ids = valid_candidates
                    .iter()
                    .copied()
                    .filter(|id| *id != focus_topic_id)
                    .collect();
                Ok(TopicRouteDecision {
                    focus_topic_id,
                    referenced_topic_ids,
                    kind: TopicRouteKind::Ambiguous {
                        candidates: valid_candidates,
                    },
                    source: TopicRouteSource::ModelRouter,
                })
            }
        }
    }

    fn fallback_decision(
        &self,
        session_id: &str,
        prev_focus: Option<TopicId>,
        topics: &[TopicRecord],
    ) -> Result<TopicRouteDecision> {
        let target = prev_focus
            .filter(|id| topics.iter().any(|t| t.topic_id == *id))
            .or_else(|| most_recent_topic(topics));
        let Some(focus_topic_id) = target else {
            let created = self.registry.create_topic(
                session_id,
                "New Topic".to_string(),
                None,
                None,
                TopicRouteSource::Fallback,
            )?;
            return Ok(TopicRouteDecision {
                focus_topic_id: created.topic_id,
                referenced_topic_ids: Vec::new(),
                kind: TopicRouteKind::NewTopic {
                    title: created.title,
                    project_id: None,
                },
                source: TopicRouteSource::Fallback,
            });
        };
        self.registry
            .touch_topic(session_id, focus_topic_id, TopicRouteSource::Fallback)?;
        Ok(TopicRouteDecision {
            focus_topic_id,
            referenced_topic_ids: Vec::new(),
            kind: TopicRouteKind::Continue,
            source: TopicRouteSource::Fallback,
        })
    }
}

fn most_recent_topic(topics: &[TopicRecord]) -> Option<TopicId> {
    topics
        .iter()
        .max_by_key(|t| {
            let active_rank = match t.status {
                TopicStatus::WaitingUser => 3,
                TopicStatus::Active => 2,
                TopicStatus::Suspended => 1,
                TopicStatus::Resolved => 0,
            };
            (active_rank, t.last_turn_seq, t.updated_at_ts)
        })
        .map(|t| t.topic_id)
}

pub fn build_router_input(
    session_id: &str,
    focus_topic_id: Option<TopicId>,
    topics: &[TopicRecord],
    projects: &[String],
    recent_turns: &[RecentTurnExcerpt],
    user_text: &str,
) -> TopicRouterInput {
    let mut ranked: Vec<&TopicRecord> = topics.iter().collect();
    ranked.sort_by(|a, b| {
        let rank = |t: &TopicRecord| -> (u8, u8, u64) {
            let is_focus = u8::from(focus_topic_id == Some(t.topic_id));
            let status_rank = match t.status {
                TopicStatus::WaitingUser => 3,
                TopicStatus::Active => 2,
                TopicStatus::Suspended => 1,
                TopicStatus::Resolved => 0,
            };
            (status_rank, is_focus, t.last_turn_seq)
        };
        rank(b).cmp(&rank(a))
    });
    ranked.truncate(MAX_CANDIDATE_TOPICS);

    let candidates: Vec<TopicCandidateSummary> = ranked
        .into_iter()
        .map(|t| TopicCandidateSummary {
            topic_id: t.topic_id,
            title: truncate_utf8_bytes(&t.title, 64).to_string(),
            status: t.status,
            project_id: t.project_id.clone(),
            has_pending_attention: t.pending_attention.is_some(),
            pending_prompt: t
                .pending_attention
                .as_ref()
                .map(|a| truncate_utf8_bytes(&a.prompt, 64).to_string()),
            linked_work_count: t.linked_works.len(),
            is_focus: focus_topic_id == Some(t.topic_id),
        })
        .collect();

    let bounded_user = truncate_utf8_bytes(user_text.trim(), MAX_USER_TEXT_BYTES).to_string();
    let bounded_turns: Vec<RecentTurnExcerpt> = recent_turns
        .iter()
        .rev()
        .take(MAX_RECENT_TURNS)
        .rev()
        .map(|t| RecentTurnExcerpt {
            topic_id: t.topic_id,
            user: truncate_utf8_bytes(&t.user, 160).to_string(),
            assistant: truncate_utf8_bytes(&t.assistant, 160).to_string(),
        })
        .collect();
    let bounded_projects: Vec<String> = projects
        .iter()
        .take(16)
        .map(|p| truncate_utf8_bytes(p, 48).to_string())
        .collect();

    let rendered_prompt = render_router_prompt(
        &candidates,
        &bounded_projects,
        &bounded_turns,
        &bounded_user,
    );

    TopicRouterInput {
        session_id: session_id.to_string(),
        candidates,
        projects: bounded_projects,
        recent_turns: bounded_turns,
        user_text: bounded_user,
        rendered_prompt,
    }
}

fn render_router_prompt(
    candidates: &[TopicCandidateSummary],
    projects: &[String],
    recent_turns: &[RecentTurnExcerpt],
    user_text: &str,
) -> String {
    let mut user_section = String::from("\nUser message:\n");
    user_section.push_str(user_text);

    // Reserve exact budget for the user message section so it is never dropped.
    let prefix_budget = MAX_ROUTER_INPUT_BYTES.saturating_sub(user_section.len());
    let mut out = String::new();

    append_bounded(&mut out, "Candidate topics:\n", prefix_budget);
    for c in candidates {
        let status = match c.status {
            TopicStatus::Active => "active",
            TopicStatus::WaitingUser => "waiting_user",
            TopicStatus::Suspended => "suspended",
            TopicStatus::Resolved => "resolved",
        };
        let mut card = format!(
            "- id={} focus={} status={} title=\"{}\"",
            c.topic_id, c.is_focus, status, c.title
        );
        if let Some(proj) = &c.project_id {
            card.push_str(&format!(" project={proj}"));
        }
        if c.linked_work_count > 0 {
            card.push_str(&format!(" works={}", c.linked_work_count));
        }
        if let Some(prompt) = &c.pending_prompt {
            card.push_str(&format!(" pending=\"{prompt}\""));
        }
        let mut bounded_card = truncate_utf8_bytes(&card, MAX_CANDIDATE_CARD_BYTES.saturating_sub(1)).to_string();
        bounded_card.push('\n');
        if !append_bounded(&mut out, &bounded_card, prefix_budget) {
            break;
        }
    }

    if !projects.is_empty() {
        let proj_line = format!("\nProjects: {}\n", projects.join(", "));
        append_bounded(&mut out, &proj_line, prefix_budget);
    }

    if !recent_turns.is_empty() {
        append_bounded(&mut out, "\nRecent turns:\n", prefix_budget);
        for turn in recent_turns {
            let topic_tag = turn
                .topic_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "none".into());
            let line = format!(
                "- [topic:{topic_tag}] U: {} | A: {}\n",
                turn.user.replace('\n', " "),
                turn.assistant.replace('\n', " ")
            );
            if !append_bounded(&mut out, &line, prefix_budget) {
                break;
            }
        }
    }

    out.push_str(&user_section);
    debug_assert!(out.len() <= MAX_ROUTER_INPUT_BYTES);
    out
}

fn append_bounded(buf: &mut String, piece: &str, max_bytes: usize) -> bool {
    if buf.len() + piece.len() > max_bytes {
        return false;
    }
    buf.push_str(piece);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::registry::Registry;
    use crate::runtime::store::RuntimeStore;
    use miumiu_contracts::llm::{
        Capabilities, LlmConfig, MemoryInferenceConfig, Modalities, Modality, ModelInfo,
        ModelLimit, ProviderId, RouteConfig,
    };
    use miumiu_contracts::topic::TopicAttention;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_registry() -> (tempfile::TempDir, Arc<TopicRegistry>) {
        let tmp = tempfile::tempdir().unwrap();
        let store = RuntimeStore::open(tmp.path().join("state")).unwrap();
        let reg = TopicRegistry::new(store.shared_state());
        (tmp, reg)
    }

    fn req(session_id: &str, text: &str) -> TopicRouteRequest {
        TopicRouteRequest {
            session_id: session_id.into(),
            user_text: text.into(),
            explicit_topic_id: None,
            reply_to_item_id: None,
            projects: vec!["repo-a".into(), "repo-b".into()],
            recent_turns: Vec::new(),
        }
    }

    #[tokio::test]
    async fn cold_start_and_explicit_anchors_use_zero_llm_calls() {
        let (_tmp, registry) = test_registry();
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let classifier = RuleTopicClassifier::new(move |_| {
            calls_clone.fetch_add(1, Ordering::SeqCst);
            Ok(RawTopicClassification::Continue {
                topic_id: None,
                referenced_topic_ids: vec![],
            })
        });
        let router = TopicRouter::new(Arc::clone(&registry), Some(classifier));

        // 1. Cold start creates first topic with 0 LLM calls.
        let d1 = router.route(req("s1", "Fix memory leak in parser\nsecond line")).await.unwrap();
        assert_eq!(d1.source, TopicRouteSource::ColdStart);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let topic1 = d1.focus_topic_id;
        let stored = registry.get_topic("s1", topic1).unwrap().unwrap();
        assert_eq!(stored.title, "Fix memory leak in parser");

        // Create a second topic and suspend the first to verify rehydration via explicit anchors.
        let topic2 = registry
            .create_topic("s1", "Add dark mode".into(), None, None, TopicRouteSource::ModelRouter)
            .unwrap()
            .topic_id;
        registry
            .patch_topic(
                "s1",
                topic1,
                super::super::registry::TopicPatch {
                    status: Some(TopicStatus::Suspended),
                    ..Default::default()
                },
            )
            .unwrap();
        registry.bind_item("s1", "run-1:0", topic1).unwrap();

        // 2. Explicit reply_to_item_id rehydrates suspended topic1 with 0 LLM calls.
        let mut r2 = req("s1", "Here is the stack trace");
        r2.reply_to_item_id = Some("run-1:0".into());
        let d2 = router.route(r2).await.unwrap();
        assert_eq!(d2.source, TopicRouteSource::ExplicitAnchor);
        assert_eq!(d2.focus_topic_id, topic1);
        assert_eq!(d2.kind, TopicRouteKind::Switch);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            registry.get_topic("s1", topic1).unwrap().unwrap().status,
            TopicStatus::Active
        );

        // 3. Explicit topic_id switches directly with 0 LLM calls.
        let mut r3 = req("s1", "Continue UI work");
        r3.explicit_topic_id = Some(topic2);
        let d3 = router.route(r3).await.unwrap();
        assert_eq!(d3.source, TopicRouteSource::ExplicitAnchor);
        assert_eq!(d3.focus_topic_id, topic2);
        assert_eq!(d3.kind, TopicRouteKind::Switch);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn model_router_handles_continue_switch_new_topic_rehydrate_and_ambiguous() {
        let (_tmp, registry) = test_registry();
        let t1 = registry
            .create_topic("s1", "Database migration".into(), None, None, TopicRouteSource::ColdStart)
            .unwrap()
            .topic_id;
        let t2 = registry
            .create_topic("s1", "UI redesign".into(), Some("repo-b".into()), None, TopicRouteSource::ModelRouter)
            .unwrap()
            .topic_id;

        // Suspend t1 and add pending attention to test rehydration and ambiguity.
        registry
            .patch_topic(
                "s1",
                t1,
                super::super::registry::TopicPatch {
                    status: Some(TopicStatus::Suspended),
                    ..Default::default()
                },
            )
            .unwrap();

        let classifier = RuleTopicClassifier::new(move |input| {
            assert!(input.rendered_prompt.len() <= MAX_ROUTER_INPUT_BYTES);
            if input.user_text.contains("migration") {
                Ok(RawTopicClassification::Switch {
                    topic_id: t1,
                    referenced_topic_ids: vec![t2],
                })
            } else if input.user_text.contains("new billing") {
                Ok(RawTopicClassification::NewTopic {
                    title: "Billing webhook".into(),
                    project_id: Some("repo-a".into()),
                    referenced_topic_ids: vec![t1],
                })
            } else if input.user_text == "同意" {
                Ok(RawTopicClassification::Ambiguous {
                    candidates: vec![t1, t2],
                })
            } else {
                Ok(RawTopicClassification::Continue {
                    topic_id: Some(t2),
                    referenced_topic_ids: vec![],
                })
            }
        });
        let router = TopicRouter::new(Arc::clone(&registry), Some(classifier));

        // Continue
        let d_cont = router.route(req("s1", "tweak header spacing")).await.unwrap();
        assert_eq!(d_cont.focus_topic_id, t2);
        assert_eq!(d_cont.kind, TopicRouteKind::Continue);
        assert_eq!(d_cont.source, TopicRouteSource::ModelRouter);

        // Switch + rehydrate suspended topic + cross-reference
        let d_switch = router.route(req("s1", "back to the migration script")).await.unwrap();
        assert_eq!(d_switch.focus_topic_id, t1);
        assert_eq!(d_switch.referenced_topic_ids, vec![t2]);
        assert_eq!(d_switch.kind, TopicRouteKind::Switch);
        assert_eq!(
            registry.get_topic("s1", t1).unwrap().unwrap().status,
            TopicStatus::Active
        );

        // New topic with valid project
        let d_new = router.route(req("s1", "start new billing integration")).await.unwrap();
        assert!(matches!(
            d_new.kind,
            TopicRouteKind::NewTopic { ref title, ref project_id }
                if title == "Billing webhook" && project_id.as_deref() == Some("repo-a")
        ));
        assert_eq!(d_new.referenced_topic_ids, vec![t1]);

        // Ambiguous with two waiting topics does not blindly overwrite focus
        registry
            .set_pending_attention(
                "s1",
                t1,
                Some(TopicAttention {
                    work_id: None,
                    attention_version: None,
                    delivery_version: None,
                    prompt: "Approve migration?".into(),
                }),
                None,
            )
            .unwrap();
        registry
            .set_pending_attention(
                "s1",
                t2,
                Some(TopicAttention {
                    work_id: None,
                    attention_version: None,
                    delivery_version: None,
                    prompt: "Approve UI palette?".into(),
                }),
                None,
            )
            .unwrap();
        let d_amb = router.route(req("s1", "同意")).await.unwrap();
        assert_eq!(
            d_amb.kind,
            TopicRouteKind::Ambiguous {
                candidates: vec![t1, t2]
            }
        );
        assert_eq!(d_amb.source, TopicRouteSource::ModelRouter);
        assert_eq!(d_amb.focus_topic_id, t1);
        assert_eq!(d_amb.referenced_topic_ids, vec![t2]);
    }

    #[tokio::test]
    async fn timeout_and_error_fall_back_deterministically_to_focus_topic() {
        let (_tmp, registry) = test_registry();
        let focus = registry
            .create_topic("s1", "Focus topic".into(), None, None, TopicRouteSource::ColdStart)
            .unwrap()
            .topic_id;

        // Timeout fallback
        let slow = RuleTopicClassifier::async_fn(|_| async {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(RawTopicClassification::NewTopic {
                title: "Too late".into(),
                project_id: None,
                referenced_topic_ids: vec![],
            })
        });
        let router = TopicRouter::with_timeout(
            Arc::clone(&registry),
            Some(slow),
            Duration::from_millis(20),
        );
        let d = router.route(req("s1", "hello")).await.unwrap();
        assert_eq!(d.source, TopicRouteSource::Fallback);
        assert_eq!(d.focus_topic_id, focus);
        assert_eq!(d.kind, TopicRouteKind::Continue);

        // Error fallback
        let failing = RuleTopicClassifier::new(|_| bail!("provider 503"));
        let router = TopicRouter::new(Arc::clone(&registry), Some(failing));
        let d2 = router.route(req("s1", "hello again")).await.unwrap();
        assert_eq!(d2.source, TopicRouteSource::Fallback);
        assert_eq!(d2.focus_topic_id, focus);
    }

    #[test]
    fn active_cap_and_idle_turns_auto_suspend_unprotected_topics_only() {
        let (_tmp, registry) = test_registry();
        let mut ids = Vec::new();
        for i in 0..10 {
            let t = registry
                .create_topic("s1", format!("Topic {i}"), None, None, TopicRouteSource::ModelRouter)
                .unwrap();
            ids.push(t.topic_id);
        }
        let snap = registry.list_topics("s1").unwrap();
        let active_count = snap
            .topics
            .iter()
            .filter(|t| t.status == TopicStatus::Active)
            .count();
        assert_eq!(active_count, super::super::registry::MAX_ACTIVE_TOPICS);
        // Oldest two ordinary topics were auto-suspended.
        assert_eq!(
            registry.get_topic("s1", ids[0]).unwrap().unwrap().status,
            TopicStatus::Suspended
        );
        assert_eq!(
            registry.get_topic("s1", ids[1]).unwrap().unwrap().status,
            TopicStatus::Suspended
        );

        // A topic with a linked work is protected from idle auto-suspension.
        let protected = ids[2];
        let unprotected = ids[3];
        registry
            .link_work("s1", protected, miumiu_core::WorkId::new())
            .unwrap();
        let focus = *ids.last().unwrap();
        for _ in 0..super::super::registry::AUTO_SUSPEND_IDLE_TURNS {
            registry
                .touch_topic("s1", focus, TopicRouteSource::ModelRouter)
                .unwrap();
        }
        assert_eq!(
            registry.get_topic("s1", protected).unwrap().unwrap().status,
            TopicStatus::Active
        );
        assert_eq!(
            registry.get_topic("s1", unprotected).unwrap().unwrap().status,
            TopicStatus::Suspended
        );
    }

    #[test]
    fn active_topics_board_and_router_input_enforce_byte_bounds() {
        let (_tmp, registry) = test_registry();
        let mut ids = Vec::new();
        for i in 0..20 {
            let t = registry
                .create_topic(
                    "s1",
                    format!("Long topic title number {i} {}", "x".repeat(40)),
                    Some(format!("project-{i}")),
                    None,
                    TopicRouteSource::ModelRouter,
                )
                .unwrap();
            if i % 2 == 0 {
                registry
                    .set_pending_attention(
                        "s1",
                        t.topic_id,
                        Some(TopicAttention {
                            work_id: None,
                            attention_version: None,
                            delivery_version: None,
                            prompt: format!("Waiting decision {i} {}", "y".repeat(60)),
                        }),
                        None,
                    )
                    .unwrap();
            }
            ids.push(t.topic_id);
        }
        let snap = registry.list_topics("s1").unwrap();
        let board = super::super::registry::render_active_topics_board(
            &snap.topics,
            ids[0],
            &HashMap::new(),
            super::super::registry::MAX_ACTIVE_TOPICS_BOARD_BYTES,
        )
        .unwrap();
        assert!(board.len() <= super::super::registry::MAX_ACTIVE_TOPICS_BOARD_BYTES);

        let huge_turns: Vec<RecentTurnExcerpt> = (0..10)
            .map(|i| RecentTurnExcerpt {
                topic_id: Some(ids[i]),
                user: "u".repeat(500),
                assistant: "a".repeat(500),
            })
            .collect();
        let input = build_router_input(
            "s1",
            Some(ids[0]),
            &snap.topics,
            &(0..20).map(|i| format!("project-{i}")).collect::<Vec<_>>(),
            &huge_turns,
            &"z".repeat(4000),
        );
        assert!(input.candidates.len() <= MAX_CANDIDATE_TOPICS);
        assert!(input.recent_turns.len() <= MAX_RECENT_TURNS);
        assert!(input.user_text.len() <= MAX_USER_TEXT_BYTES);
        assert!(input.rendered_prompt.len() <= MAX_ROUTER_INPUT_BYTES);
    }

    #[test]
    fn router_task_selection_respects_fallback_and_provider_trust_boundary() {
        let model = |provider: ProviderId, id: &str| ModelInfo {
            id: id.into(),
            provider,
            name: id.into(),
            family: None,
            limit: ModelLimit {
                context: 128_000,
                output: 4096,
                input: None,
            },
            capabilities: Capabilities {
                tools: true,
                reasoning: false,
                attachment: false,
                modalities: Modalities {
                    input: vec![Modality::Text],
                    output: vec![Modality::Text],
                },
            },
            cost: None,
        };
        let catalog = vec![
            model(ProviderId::OpenAi, "gpt-4o"),
            model(ProviderId::OpenAi, "gpt-4o-mini"),
            model(ProviderId::Anthropic, "claude-haiku"),
        ];
        let route = |p: &str, m: &str| RouteConfig {
            provider: p.into(),
            model: m.into(),
            fallback: None,
            reasoning_effort: None,
        };

        // 1. TopicRouter absent -> falls back to General when same provider as Chat.
        let cfg1 = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::from([
                (TaskType::Chat, route("openai", "gpt-4o")),
                (TaskType::General, route("openai", "gpt-4o-mini")),
            ]),
            enabled_providers: None,
            disabled_providers: vec![],
            memory_inference: MemoryInferenceConfig::default(),
        };
        let reg1 = Registry::build(catalog.clone(), &cfg1).unwrap();
        assert_eq!(select_trusted_router_task(&reg1), TaskType::General);

        // 2. TopicRouter on untrusted provider -> falls back to Chat.
        let cfg2 = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::from([
                (TaskType::Chat, route("openai", "gpt-4o")),
                (TaskType::TopicRouter, route("anthropic", "claude-haiku")),
            ]),
            enabled_providers: None,
            disabled_providers: vec![],
            memory_inference: MemoryInferenceConfig::default(),
        };
        let reg2 = Registry::build(catalog.clone(), &cfg2).unwrap();
        assert_eq!(select_trusted_router_task(&reg2), TaskType::Chat);

        // 3. TopicRouter on explicitly trusted provider -> uses TopicRouter.
        let cfg3 = LlmConfig {
            providers: HashMap::new(),
            routing: HashMap::from([
                (TaskType::Chat, route("openai", "gpt-4o")),
                (TaskType::TopicRouter, route("anthropic", "claude-haiku")),
            ]),
            enabled_providers: None,
            disabled_providers: vec![],
            memory_inference: MemoryInferenceConfig {
                trusted_providers: vec![ProviderId::Anthropic],
            },
        };
        let reg3 = Registry::build(catalog, &cfg3).unwrap();
        assert_eq!(select_trusted_router_task(&reg3), TaskType::TopicRouter);
    }
}
