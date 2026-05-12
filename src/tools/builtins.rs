use crate::tools::registry::ToolRegistry;
use crate::tools::sandbox::Sandbox;
use crate::tools::types::ToolInterface;
use std::sync::Arc;

pub fn register_builtin_interfaces(registry: &mut ToolRegistry) {
    let builtins: Vec<ToolInterface> = vec![
        ToolInterface {
            name: "read".into(),
            description: "Read file contents".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
            }),
            output_schema: serde_json::json!({"type": "string"}),
            required_tickets: vec!["read".into()],
            allowed_agent_types: vec![
                crate::tools::types::AgentKind::Main,
                crate::tools::types::AgentKind::Subagent,
            ],
        },
        ToolInterface {
            name: "write".into(),
            description: "Create or overwrite files".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                },
                "required": ["path", "content"],
            }),
            output_schema: serde_json::json!({"type": "object"}),
            required_tickets: vec!["write".into()],
            allowed_agent_types: vec![
                crate::tools::types::AgentKind::Main,
                crate::tools::types::AgentKind::Subagent,
            ],
        },
        ToolInterface {
            name: "edit".into(),
            description: "Search-and-replace edits".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "oldText": { "type": "string" },
                    "newText": { "type": "string" },
                },
                "required": ["path", "oldText", "newText"],
            }),
            output_schema: serde_json::json!({"type": "object"}),
            required_tickets: vec!["read".into(), "write".into()],
            allowed_agent_types: vec![
                crate::tools::types::AgentKind::Main,
                crate::tools::types::AgentKind::Subagent,
            ],
        },
        ToolInterface {
            name: "glob".into(),
            description: "File pattern matching".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" },
                },
                "required": ["pattern"],
            }),
            output_schema: serde_json::json!({"type": "array"}),
            required_tickets: vec!["query".into()],
            allowed_agent_types: vec![
                crate::tools::types::AgentKind::Main,
                crate::tools::types::AgentKind::Subagent,
            ],
        },
        ToolInterface {
            name: "grep".into(),
            description: "Content search".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string" },
                    "path": { "type": "string" },
                },
                "required": ["pattern"],
            }),
            output_schema: serde_json::json!({"type": "array"}),
            required_tickets: vec!["query".into()],
            allowed_agent_types: vec![
                crate::tools::types::AgentKind::Main,
                crate::tools::types::AgentKind::Subagent,
            ],
        },
        ToolInterface {
            name: "web_search".into(),
            description: "Web search".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"],
            }),
            output_schema: serde_json::json!({"type": "array"}),
            required_tickets: vec!["carrier".into()],
            allowed_agent_types: vec![crate::tools::types::AgentKind::Main],
        },
        ToolInterface {
            name: "web_fetch".into(),
            description: "Fetch URL content".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"],
            }),
            output_schema: serde_json::json!({"type": "object"}),
            required_tickets: vec!["carrier".into()],
            allowed_agent_types: vec![crate::tools::types::AgentKind::Main],
        },
    ];

    for iface in builtins {
        registry.register_interface(iface);
    }
}

pub fn register_builtin_implementations(registry: &mut ToolRegistry, sandbox: Arc<Sandbox>) {
    super::implementations::file_tools::register_file_tools(registry, sandbox);
    super::implementations::search_tools::register_search_tools(registry);
}
