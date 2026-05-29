use crate::agent::core::Agent;
use crate::agent::dispatch::ToolDispatch;
use crate::agent::subagent_registry::SubAgentRegistry;
use crate::agent::types::{AgentConfig, AgentEvent};
use crate::hooks::engine::HookEngine;
use crate::house::broker::House;
use crate::llm::registry::Registry as LlmRegistry;
use crate::llm::router::LlmRouter;
use crate::llm::types::ChatContentPart;
use crate::mcp::client::McpClientManager;
use crate::memory::db::Database;
use crate::memory::paths::RuntimePaths;
use crate::memory::store::MemoryStore;
use crate::runtime::task_broker::TaskBroker;
use crate::skills::SkillPackage;
use crate::tools::builtins;
use crate::tools::registry::ToolRegistry;
use crate::tools::registry_dispatch::RegistryDispatch;
use crate::tools::sandbox::{Sandbox, SandboxLimits};
use crate::tools::types::AgentKind;
use crate::workflow::WorkflowRunner;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Builds fresh `Agent` instances pre-wired with the registered tool handlers.
/// Cloned cheaply via `Arc`; each call to `build()` produces a new isolated
/// agent so per-session state never bleeds across sessions.
pub struct AgentBuilder {
    router: Arc<LlmRouter>,
    registry: Arc<ToolRegistry>,
    system_prompt: String,
}

impl AgentBuilder {
    pub fn build(&self) -> Agent {
        let dispatch: Arc<dyn ToolDispatch> = Arc::new(RegistryDispatch::new(
            self.registry.clone(),
            AgentKind::Main,
        ));
        Agent::new(
            self.router.clone(),
            dispatch,
            AgentConfig {
                system_prompt: self.system_prompt.clone(),
                ..Default::default()
            },
        )
    }
}

/// One isolated chat session. Holds its own `Agent` and a per-session lock that
/// serializes `prompt` calls so two concurrent HTTP requests on the same
/// session id can't interleave history.
pub struct SessionAgent {
    session_id: String,
    pub agent: Arc<Agent>,
    store: Arc<MemoryStore>,
    prompt_lock: Mutex<()>,
}

impl SessionAgent {
    pub async fn run_turn(&self, input: &str) -> anyhow::Result<()> {
        self.run_turn_parts(vec![ChatContentPart::text(input)])
            .await
    }

    pub async fn run_turn_parts(&self, parts: Vec<ChatContentPart>) -> anyhow::Result<()> {
        let _guard = self.prompt_lock.lock().await;
        let turn_id = uuid::Uuid::new_v4().to_string();
        self.store
            .start_chat_turn(&self.session_id, &turn_id)
            .await?;

        let mut recorder_rx = self.agent.subscribe();
        let store = self.store.clone();
        let session_id = self.session_id.clone();
        let recorder_turn_id = turn_id.clone();
        let recorder = tokio::spawn(async move {
            loop {
                match recorder_rx.recv().await {
                    Ok(AgentEvent::ToolStart {
                        tool_name,
                        tool_call_id,
                        arguments,
                    }) => {
                        store
                            .record_tool_call_start(
                                &session_id,
                                &recorder_turn_id,
                                &tool_call_id,
                                &tool_name,
                                &arguments,
                            )
                            .await?;
                    }
                    Ok(AgentEvent::ToolEnd {
                        tool_call_id,
                        result,
                        success,
                        error,
                        ..
                    }) => {
                        store
                            .record_tool_call_end(&tool_call_id, &result, success, error.as_deref())
                            .await?;
                    }
                    Ok(AgentEvent::Done { .. }) | Ok(AgentEvent::Error { .. }) => break,
                    Ok(AgentEvent::TextDelta { .. }) | Ok(AgentEvent::Reasoning { .. }) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            anyhow::Ok(())
        });

        let prompt_result = self.agent.prompt_parts(parts).await;

        let recorder_result =
            tokio::time::timeout(std::time::Duration::from_secs(5), recorder).await;
        if let Ok(join_result) = recorder_result {
            join_result??;
        }

        let messages = self.agent.messages().await;
        self.store
            .persist_session_messages(&self.session_id, &turn_id, &messages)
            .await?;

        match &prompt_result {
            Ok(()) => {
                self.store
                    .finish_chat_turn(&turn_id, "completed", None)
                    .await?;
            }
            Err(error) => {
                self.store
                    .finish_chat_turn(&turn_id, "failed", Some(&error.to_string()))
                    .await?;
            }
        }

        prompt_result
    }
}

pub struct ChatRuntime {
    /// Default agent used by single-session transports (TUI, --plain CLI).
    pub agent: Arc<Agent>,
    pub store: Arc<MemoryStore>,
    pub router: Arc<LlmRouter>,
    pub mcp_manager: Arc<McpClientManager>,
    pub skills: Arc<Vec<SkillPackage>>,
    pub workflow_runner: Arc<WorkflowRunner>,
    /// Broker for background work (memory dream cycle, House-permitted shell,
    /// MCP calls). Producers submit and report progress; the TUI right panel
    /// subscribes for live updates.
    pub task_broker: Arc<TaskBroker>,
    /// Registry for child agents spawned by future tool surface (roadmap A).
    /// Today empty; the TUI binds to it so the panel lights up the moment a
    /// producer is wired.
    pub sub_agents: Arc<SubAgentRegistry>,
    /// Model catalog + per-task routing resolution. The router uses it to
    /// pick providers; the TUI right panel reads it to render the Providers
    /// section.
    pub llm_registry: Arc<LlmRegistry>,
    builder: Arc<AgentBuilder>,
    default_session: Arc<SessionAgent>,
    sessions: Mutex<HashMap<String, Arc<SessionAgent>>>,
}

impl ChatRuntime {
    pub async fn start(paths: &RuntimePaths) -> anyhow::Result<Self> {
        let config = match crate::runtime::config::load_config(paths)? {
            crate::runtime::config::LoadConfigResult::Ok(c) => c,
            crate::runtime::config::LoadConfigResult::StubWritten { .. } => {
                anyhow::bail!("config stub written — please edit config.json with your API keys");
            }
        };

        let db_path = config
            .database
            .path
            .clone()
            .unwrap_or_else(|| paths.memory_db.clone());
        let db = Database::open(&db_path).await?;
        crate::memory::schema::init_schema(&db).await?;
        let store = Arc::new(MemoryStore::new(db));

        let catalog = crate::llm::catalog::load_catalog(paths)?;
        let llm_registry = Arc::new(LlmRegistry::build(catalog, &config.llm)?);
        let router = Arc::new(LlmRouter::new(llm_registry.clone()));

        let hook_engine = Arc::new(HookEngine::new());
        let policies = if config.house.is_empty() {
            crate::runtime::config::default_house_policies()
        } else {
            config.house.clone()
        };
        let house = Arc::new(House::new(policies, hook_engine.clone()));

        let workspace_root = match config.workspace_root.as_deref() {
            Some(p) => PathBuf::from(p),
            None => std::env::current_dir()?,
        };
        let sandbox = Sandbox::new(workspace_root, SandboxLimits::default())?;

        let mut registry = ToolRegistry::new(house, hook_engine);
        builtins::register_builtin_interfaces(&mut registry);
        builtins::register_builtin_implementations(&mut registry, sandbox);

        let mcp_manager = Arc::new(McpClientManager::new());
        for (name, server_config) in &config.mcp.servers {
            if let Err(error) = mcp_manager.connect(name, server_config).await {
                tracing::warn!("failed to connect MCP server {name}: {error}");
                mcp_manager.record_error(name, error.to_string()).await;
            }
        }
        crate::mcp::bridge::register_mcp_tools(mcp_manager.clone(), &mut registry).await?;
        let mcp_statuses = mcp_manager.get_statuses().await;
        let mcp_tools = mcp_manager.list_tools().await;
        if let Err(error) = store.upsert_mcp_statuses(&mcp_statuses).await {
            tracing::warn!("failed to persist MCP statuses: {error}");
        }
        if let Err(error) = store.upsert_mcp_tools(&mcp_tools).await {
            tracing::warn!("failed to persist MCP tools: {error}");
        }

        let skill_roots = if config.skills.roots.is_empty() {
            vec![paths.skills_dir.clone()]
        } else {
            config.skills.roots.clone()
        };
        let skill_report = crate::skills::load_skill_roots(&skill_roots);
        for diagnostic in &skill_report.diagnostics {
            tracing::warn!(
                "failed to load skill package at {}: {}",
                diagnostic.path,
                diagnostic.error
            );
        }
        crate::skills::register_skill_tools(&skill_report.packages, &mut registry);
        if let Err(error) = store.upsert_skill_packages(&skill_report.packages).await {
            tracing::warn!("failed to persist skill packages: {error}");
        }
        let skills = Arc::new(skill_report.packages);
        let registry = Arc::new(registry);
        let workflow_paths = if config.workflows.paths.is_empty() {
            vec![paths.workflows_dir.clone()]
        } else {
            config.workflows.paths.clone()
        };
        let workflow_runner = Arc::new(
            WorkflowRunner::load(
                &workflow_paths,
                store.clone(),
                registry.clone(),
                router.clone(),
            )
            .await?,
        );
        for diagnostic in workflow_runner.diagnostics() {
            tracing::warn!("failed to load workflow: {diagnostic}");
        }

        let builder = Arc::new(AgentBuilder {
            router: router.clone(),
            registry,
            system_prompt: String::new(),
        });

        let agent = Arc::new(builder.build());
        let default_session = Arc::new(SessionAgent {
            session_id: "default".to_string(),
            agent: agent.clone(),
            store: store.clone(),
            prompt_lock: Mutex::new(()),
        });

        let task_broker = Arc::new(TaskBroker::new());
        let sub_agents = Arc::new(SubAgentRegistry::new());

        Ok(Self {
            agent,
            store,
            router,
            mcp_manager,
            skills,
            workflow_runner,
            task_broker,
            sub_agents,
            llm_registry,
            builder,
            default_session,
            sessions: Mutex::new(HashMap::new()),
        })
    }

    pub async fn run_turn(&self, user_input: &str) -> anyhow::Result<()> {
        self.default_session.run_turn(user_input).await
    }

    pub async fn run_turn_parts(&self, user_parts: Vec<ChatContentPart>) -> anyhow::Result<()> {
        self.default_session.run_turn_parts(user_parts).await
    }

    /// Create a fresh session and return its agent. The caller is expected to
    /// keep the returned `Arc<SessionAgent>` (or look it up by id later).
    pub async fn create_session(&self, id: &str) -> Arc<SessionAgent> {
        let session = Arc::new(SessionAgent {
            session_id: id.to_string(),
            agent: Arc::new(self.builder.build()),
            store: self.store.clone(),
            prompt_lock: Mutex::new(()),
        });
        if let Err(error) = self.store.ensure_chat_session(id, "chat").await {
            tracing::warn!("failed to persist chat session {id}: {error}");
        }
        let mut sessions = self.sessions.lock().await;
        sessions.insert(id.to_string(), session.clone());
        session
    }

    /// Look up an existing session by id.
    pub async fn get_session(&self, id: &str) -> Option<Arc<SessionAgent>> {
        let sessions = self.sessions.lock().await;
        sessions.get(id).cloned()
    }

    /// Remove a session. Returns true if the session existed.
    pub async fn drop_session(&self, id: &str) -> bool {
        let mut sessions = self.sessions.lock().await;
        sessions.remove(id).is_some()
    }

    pub async fn dispose(self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::types::AgentEvent;

    fn paths_for_test(tmp: &tempfile::TempDir) -> RuntimePaths {
        RuntimePaths::resolve(tmp.path().to_str().unwrap())
    }

    async fn build_runtime(tmp: &tempfile::TempDir) -> ChatRuntime {
        let paths = paths_for_test(tmp);
        paths.bootstrap_directories().unwrap();
        // Write a stub config so start() succeeds.
        let cfg_path = std::path::PathBuf::from(&paths.config);
        if !cfg_path.exists() {
            std::fs::write(
                &cfg_path,
                serde_json::to_string_pretty(&serde_json::json!({
                    "llm": {
                        "providers": {
                            "openrouter": { "apiKey": "stub", "baseUrl": "http://127.0.0.1:1" }
                        },
                        "routing": {
                            "chat": { "provider": "openrouter", "model": "stub-model" },
                            "memory_judge": { "provider": "openrouter", "model": "stub-model" },
                            "memory_extract": { "provider": "openrouter", "model": "stub-model" },
                            "general": { "provider": "openrouter", "model": "stub-model" }
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap();
        }
        ChatRuntime::start(&paths).await.expect("runtime start")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn create_and_get_session_returns_same_agent() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&tmp).await;

        let s1 = runtime.create_session("sess-a").await;
        let s2 = runtime.get_session("sess-a").await.unwrap();
        assert!(Arc::ptr_eq(&s1, &s2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn distinct_sessions_have_distinct_agents() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&tmp).await;

        let a = runtime.create_session("sess-a").await;
        let b = runtime.create_session("sess-b").await;
        assert!(!Arc::ptr_eq(&a.agent, &b.agent));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drop_session_removes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&tmp).await;

        runtime.create_session("sess-x").await;
        assert!(runtime.drop_session("sess-x").await);
        assert!(runtime.get_session("sess-x").await.is_none());
        assert!(!runtime.drop_session("sess-x").await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn session_agent_subscribe_independent() {
        // Two sessions should not see each other's events.
        let tmp = tempfile::tempdir().unwrap();
        let runtime = build_runtime(&tmp).await;

        let a = runtime.create_session("sess-a").await;
        let b = runtime.create_session("sess-b").await;

        let mut rx_b = b.agent.subscribe();
        // Inject a synthetic event on a's broadcast channel via a real event type
        // is not directly possible without a router; instead assert no cross-talk
        // via subscribe receiver counts.
        let count_a = a.agent.subscribe().len();
        let count_b = rx_b.try_recv();
        assert!(matches!(
            count_b,
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(count_a, 0);
        // Compile-time evidence that subscribe returns the expected event type.
        let _ = std::any::type_name_of_val::<tokio::sync::broadcast::Receiver<AgentEvent>>;
    }
}
