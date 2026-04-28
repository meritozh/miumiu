use crate::agent::core::Agent;
use crate::hooks::engine::HookEngine;
use crate::house::broker::House;
use crate::house::types::HousePolicy;
use crate::llm::router::LlmRouter;
use crate::memory::db::Database;
use crate::memory::paths::RuntimePaths;
use crate::memory::store::MemoryStore;
use crate::tools::agent_bridge;
use crate::tools::builtins;
use crate::tools::registry::ToolRegistry;
use std::sync::Arc;

pub struct ChatRuntime {
    pub agent: Arc<Agent>,
    pub store: Arc<MemoryStore>,
    pub router: Arc<LlmRouter>,
}

impl ChatRuntime {
    pub async fn start(paths: &RuntimePaths) -> anyhow::Result<Self> {
        let config = match crate::runtime::config::load_config(paths)? {
            crate::runtime::config::LoadConfigResult::Ok(c) => c,
            crate::runtime::config::LoadConfigResult::StubWritten { .. } => {
                anyhow::bail!("config stub written — please edit config.json with your API keys");
            }
        };

        let db = Database::open(&paths.memory_db).await?;
        crate::memory::schema::init_schema(&db).await?;
        let store = Arc::new(MemoryStore::new(db));
        let router = Arc::new(LlmRouter::new(&config.llm)?);

        let hook_engine = Arc::new(HookEngine::new());
        let policies = vec![HousePolicy {
            agent_type: "main".to_string(),
            allowed_domains: vec![
                "read".into(),
                "write".into(),
                "query".into(),
                "carrier".into(),
            ],
            max_tickets_per_turn: None,
        }];
        let house = Arc::new(House::new(policies, hook_engine.clone()));

        let mut registry = ToolRegistry::new(house, hook_engine);
        builtins::register_builtin_interfaces(&mut registry);
        builtins::register_builtin_implementations(&mut registry);

        let tool_names: Vec<String> = registry
            .list_available()
            .iter()
            .map(|iface| iface.name.clone())
            .collect();

        let agent_tools = agent_bridge::to_agent_tools(&registry);
        let system_prompt = String::new();
        let mut agent = Agent::new(router.clone(), agent_tools, &system_prompt);

        let registry = Arc::new(registry);
        for tool_name in tool_names {
            let reg = registry.clone();
            let name = tool_name.clone();
            agent.register_handler(&tool_name, move |input| {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let context = serde_json::json!({"agentType": "main"});
                        let result = reg.execute(&name, input, &context).await?;
                        if result.success {
                            Ok(result.output)
                        } else {
                            Err(anyhow::anyhow!(
                                "{}",
                                result.error.unwrap_or_else(|| "tool error".into())
                            ))
                        }
                    })
                })
            });
        }

        let agent = Arc::new(agent);

        Ok(Self {
            agent,
            store,
            router,
        })
    }

    pub async fn run_turn(&self, user_input: &str) -> anyhow::Result<()> {
        self.agent.prompt(user_input).await
    }

    pub async fn dispose(self) -> anyhow::Result<()> {
        Ok(())
    }
}
