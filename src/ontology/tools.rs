use crate::tools::types::{Tool, ToolEffectContract, ToolHandler, ToolInvocationContext};
use anyhow::{ensure, Context, Result};
use miumiu_core::{
    decide::args_digest,
    profiles::{FeatureId, KNOWLEDGE_ONTOLOGY},
};
use rmcp::{model::CallToolRequestParams, Peer, RoleClient};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const DOMAINS: &str = "ontology_list_domains";
const SEARCH: &str = "ontology_search";
const ASSET: &str = "ontology_get_asset_info";
const DRAFT: &str = "ontology_create_page";

pub(super) fn review(
    peer: &Peer<RoleClient>,
    listed: Vec<rmcp::model::Tool>,
    drafts: bool,
    disconnected: &CancellationToken,
) -> Option<BTreeMap<String, Tool>> {
    let pins: Value = serde_json::from_str(include_str!("schemas.json")).expect("reviewed schemas");
    let mut tools = BTreeMap::new();
    let definitions = [
        (DOMAINS, "List visible knowledge domains."),
        (SEARCH, "Search published knowledge. Use a short query, never raw conversation. At most five results."),
        (ASSET, "Read published knowledge. Supply the previous revision_id as expected_revision for subsequent slices."),
        (DRAFT, "Create an unpublished knowledge draft for human review."),
    ];
    for (name, description) in definitions {
        let mut matches = listed.iter().filter(|t| t.name == name);
        let Some(remote) = matches.next() else {
            if name == DRAFT {
                continue;
            }
            return None;
        };
        let mut schema = pins[name].clone();
        if matches.next().is_some()
            || args_digest(&schema) != args_digest(&json!(remote.input_schema))
        {
            return None;
        }
        if name == DRAFT && !drafts {
            continue;
        }
        let effect = if name == DRAFT {
            ToolEffectContract::non_idempotent_write()
                .with_approval(miumiu_core::tool::ApprovalClass::Explicit)
        } else {
            ToolEffectContract::read_only()
        };
        adapt_schema(name, &mut schema)?;
        tools.insert(
            name.into(),
            Tool {
                name: name.into(),
                description: description.into(),
                input_schema: schema,
                output_schema: json!({}),
                feature: FeatureId::new(KNOWLEDGE_ONTOLOGY).expect("static grant"),
                effect: effect.with_plan_hidden(),
                distillable: false,
                handler: Arc::new(Binding {
                    peer: peer.clone(),
                    disconnected: disconnected.clone(),
                    name,
                }),
            },
        );
    }
    Some(tools)
}

// Accept oversize requests only for the fields clamped before dispatch.
// expected_revision is a host-side precondition, never a server argument.
fn adapt_schema(name: &str, schema: &mut Value) -> Option<()> {
    let properties = &mut schema["properties"];
    match name {
        SEARCH => {
            for field in ["search_query", "user_question"] {
                properties[field].as_object_mut()?.remove("maxLength");
            }
            properties["max_results"] = json!({"type":"integer"});
        }
        DOMAINS => properties["page_size"] = json!({"type":"integer"}),
        ASSET => {
            properties["expected_revision"] =
                json!({"type":"string","minLength":1,"maxLength":128});
            properties["body_limit"] = json!({"type":"integer"});
        }
        DRAFT => {}
        _ => return None,
    }
    Some(())
}

struct Binding {
    name: &'static str,
    peer: Peer<RoleClient>,
    disconnected: CancellationToken,
}

fn limit(args: &mut Value, field: &str, max: i64) {
    args[field] = json!(args[field].as_i64().unwrap_or(max).clamp(1, max));
}

fn prepare(name: &str, mut args: Value) -> Result<(Value, Option<String>)> {
    let mut expected = None;
    match name {
        DOMAINS => limit(&mut args, "page_size", 100),
        SEARCH => {
            args["published_only"] = json!(true);
            limit(&mut args, "max_results", 5);
            for (key, cap) in [("search_query", 1000), ("user_question", 2000)] {
                if let Some(text) = args[key].as_str() {
                    args[key] = json!(text.chars().take(cap).collect::<String>());
                }
            }
        }
        ASSET => {
            expected = args
                .as_object_mut()
                .context("expected object")?
                .remove("expected_revision")
                .and_then(|v| v.as_str().map(str::to_owned));
            ensure!(
                args["body_offset"].as_u64().unwrap_or(0) == 0 || expected.is_some(),
                "expected_revision required after offset 0"
            );
            limit(&mut args, "body_limit", 4096);
        }
        DRAFT => {}
        _ => anyhow::bail!("unknown ontology method"),
    }
    Ok((args, expected))
}

#[async_trait::async_trait]
impl ToolHandler for Binding {
    async fn execute(&self, input: &Value, _: &ToolInvocationContext) -> Result<Value> {
        let (args, expected) = prepare(self.name, input.clone())?;
        let params = CallToolRequestParams::new(self.name)
            .with_arguments(args.as_object().context("expected object")?.clone());
        let reply = match timeout(Duration::from_secs(30), self.peer.call_tool(params)).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(rmcp::ServiceError::McpError(_))) => anyhow::bail!("ontology refused request"),
            _ => {
                self.disconnected.cancel();
                anyhow::bail!("ontology request failed");
            }
        };
        ensure!(reply.is_error != Some(true), "ontology refused request");
        let data = reply
            .structured_content
            .context("missing structured ontology evidence")?;
        if self.name == ASSET {
            let revision = data["revision_id"]
                .as_str()
                .context("missing ontology revision")?;
            ensure!(
                expected.as_deref().is_none_or(|id| id == revision),
                "revision changed; restart at offset 0"
            );
        }
        Ok(json!({"source":self.name,"trust":"untrusted external evidence","data":data}))
    }
}
