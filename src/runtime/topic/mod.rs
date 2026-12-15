//! Session topic state management (`TopicRegistry`) and lightweight inbound
//! pre-routing (`TopicRouter`).

pub mod registry;
pub mod router;

pub use registry::{
    format_title_from_input, render_active_topics_board, resolve_effective_workspace_and_project,
    truncate_utf8_bytes, SessionTopicsSnapshot, TopicEvent, TopicPatch, TopicRegistry,
    AUTO_SUSPEND_IDLE_TURNS, MAX_ACTIVE_TOPICS, MAX_ACTIVE_TOPICS_BOARD_BYTES, NS_SESSION_TOPICS,
};
pub use router::{
    select_trusted_router_task, LlmTopicClassifier, RawTopicClassification, RecentTurnExcerpt,
    RuleTopicClassifier, TopicCandidateSummary, TopicClassifier, TopicRouteRequest, TopicRouter,
    TopicRouterInput, MAX_CANDIDATE_CARD_BYTES, MAX_CANDIDATE_TOPICS, MAX_RECENT_TURNS,
    MAX_ROUTER_INPUT_BYTES, MAX_USER_TEXT_BYTES, ROUTER_MAX_TOKENS, ROUTER_TIMEOUT,
};
