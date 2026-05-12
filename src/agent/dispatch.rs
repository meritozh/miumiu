use crate::agent::types::AgentTool;
use async_trait::async_trait;

#[async_trait]
pub trait ToolDispatch: Send + Sync {
    fn tools(&self) -> Vec<AgentTool>;
    async fn dispatch(
        &self,
        name: &str,
        args: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value>;
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Handler =
        Arc<dyn Fn(&str, &serde_json::Value) -> anyhow::Result<serde_json::Value> + Send + Sync>;

    /// Test-only `ToolDispatch` impl. By default `dispatch` returns
    /// `Err("unknown tool: {name}")` so tests that rely on the unknown-tool
    /// error path work out of the box. Override behavior via `set_handler`.
    pub struct MockDispatch {
        tools: Vec<AgentTool>,
        handler: Mutex<Handler>,
        calls: Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl MockDispatch {
        pub fn new(tools: Vec<AgentTool>) -> Self {
            let default_handler: Handler =
                Arc::new(|name, _| Err(anyhow::anyhow!("unknown tool: {name}")));
            Self {
                tools,
                handler: Mutex::new(default_handler),
                calls: Mutex::new(Vec::new()),
            }
        }

        pub fn set_handler<F>(&self, f: F)
        where
            F: Fn(&str, &serde_json::Value) -> anyhow::Result<serde_json::Value>
                + Send
                + Sync
                + 'static,
        {
            *self.handler.lock().unwrap() = Arc::new(f);
        }

        pub fn calls(&self) -> Vec<(String, serde_json::Value)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ToolDispatch for MockDispatch {
        fn tools(&self) -> Vec<AgentTool> {
            self.tools.clone()
        }

        async fn dispatch(
            &self,
            name: &str,
            args: serde_json::Value,
        ) -> anyhow::Result<serde_json::Value> {
            self.calls
                .lock()
                .unwrap()
                .push((name.to_string(), args.clone()));
            let handler = self.handler.lock().unwrap().clone();
            handler(name, &args)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::MockDispatch;
    use super::*;

    fn sample_tool() -> AgentTool {
        AgentTool {
            name: "echo".into(),
            description: "echoes".into(),
            parameters_schema: serde_json::json!({}),
        }
    }

    #[tokio::test]
    async fn mock_dispatch_returns_configured_tools() {
        let mock = MockDispatch::new(vec![sample_tool()]);
        let tools = mock.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
    }

    #[tokio::test]
    async fn mock_dispatch_default_returns_unknown_tool_error() {
        let mock = MockDispatch::new(vec![]);
        let err = mock
            .dispatch("missing", serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown tool"));
    }

    #[tokio::test]
    async fn mock_dispatch_set_handler_overrides_default() {
        let mock = MockDispatch::new(vec![]);
        mock.set_handler(|name, args| {
            Ok(serde_json::json!({ "echoed_name": name, "echoed_args": args }))
        });
        let result = mock
            .dispatch("foo", serde_json::json!({"x": 1}))
            .await
            .unwrap();
        assert_eq!(result["echoed_name"], "foo");
        assert_eq!(result["echoed_args"], serde_json::json!({"x": 1}));
    }

    #[tokio::test]
    async fn mock_dispatch_records_calls() {
        let mock = MockDispatch::new(vec![]);
        mock.set_handler(|_, _| Ok(serde_json::Value::Null));
        let _ = mock.dispatch("a", serde_json::json!({"k": "v"})).await;
        let _ = mock.dispatch("b", serde_json::json!({})).await;
        let calls = mock.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "a");
        assert_eq!(calls[0].1, serde_json::json!({"k": "v"}));
        assert_eq!(calls[1].0, "b");
    }
}
