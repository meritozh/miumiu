//! Model-facing context tool: read-only access to this owner's original
//! history (schema validation, strict normalization, single-pass MMDB reads).
//! Memories are not readable here; recall puts them ahead of the request.
use super::*;
use crate::tools::types::{
    DerivedToolOutput, MemoryExposureContract, Tool, ToolEffectContract, ToolHandler,
    ToolInvocationContext,
};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

/// What the tool says instead of an original whose session expired.
const EXPIRED_ORIGINAL: &str = "原文已过期";

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    SearchHistory { query: HistoryQuery },
    History { session: String, after: u64, limit: usize },
    Inspect { pin: RecordPin },
    Read { pin: RecordPin, offset: u64, limit: usize },
}

fn object(fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    let properties: Map<String, Value> = fields.into_iter().map(|(k, v)| (k.into(), v)).collect();
    let required: Vec<_> = properties.keys().cloned().collect();
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}
fn reference(name: &str) -> Value { json!({"$ref": format!("#/$defs/{name}")}) }
fn nullable(value: Value) -> Value { json!({"anyOf":[value,{"type":"null"}]}) }
fn integer(min: u64, max: u64) -> Value { json!({"type":"integer","minimum":min,"maximum":max}) }
fn op(command: &str, fields: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    object(std::iter::once(("command", json!({"type":"string","enum":[command]}))).chain(fields))
}

/// The JSON shape of a [`RecordPin`] a model may hand back: history and
/// checkpoint records only. Work's context tool takes the same shape.
pub(crate) fn record_pin_schema() -> Value {
    let text = json!({"type":"string"});
    object([
        (
            "record",
            object([
                ("era", text.clone()),
                ("owner", text.clone()),
                ("kind", json!({"type":"string","enum":["history","checkpoint"]})),
                ("id", text),
            ]),
        ),
        ("revision", integer(1, u64::MAX)),
    ])
}

pub(super) fn input_schema() -> Value {
    let text = json!({"type":"string"});
    let pin = reference("RecordPin");
    let mut history_cursor_fields = vec![
        ("query_digest", json!({"type":"array","items":integer(0,255),"minItems":32,"maxItems":32})),
        ("key", json!({"type":"array","items":integer(0, 255)})),
    ];
    history_cursor_fields.push(("offset", integer(0, u64::MAX)));
    let definitions = json!({
        "RecordPin": record_pin_schema(),
        "HistoryQuery": object([
            ("text", text.clone()), ("session", nullable(text.clone())), ("topic_id", nullable(text.clone())), ("cursor", nullable(object(history_cursor_fields))),
            ("max_events", integer(1,4096)), ("max_bytes", integer(1,16*1024*1024)), ("limit", integer(1,100)),
        ]),
    });
    let operations = vec![
        op("search_history", [("query", reference("HistoryQuery"))]),
        op("history", [("session", text), ("after", integer(0, u64::MAX)), ("limit", integer(1, 100))]),
        op("inspect", [("pin", pin.clone())]),
        op("read", [("pin", pin), ("offset", integer(0, u64::MAX)), ("limit", integer(4, 65536))]),
    ];
    let mut schema = object([("request", json!({"anyOf": operations}))]);
    schema["$defs"] = definitions;
    schema
}

/// Validates a model envelope (`{"request": ...}`) against the schema and
/// unwraps it. Direct native harness calls pass the command itself.
pub(super) fn normalize(input: &Value) -> anyhow::Result<Value> {
    let Some(request) = input.get("request") else {
        return Ok(input.clone());
    };
    static VALIDATOR: OnceLock<jsonschema::Validator> = OnceLock::new();
    let validator = VALIDATOR.get_or_init(|| {
        jsonschema::validator_for(&input_schema()).expect("context tool schema must be valid")
    });
    if let Err(error) = validator.validate(input) {
        anyhow::bail!("invalid context request at {}: {error}", error.instance_path);
    }
    Ok(request.clone())
}

/// Memories reach a model only through recall, never as a tool result.
fn refuse_memory(pin: &RecordPin) -> ContextResult<()> {
    if pin.record.kind == RecordKind::Memory {
        return Err(ContextError::InvalidInput(
            "memories are not readable through the context tool".into(),
        ));
    }
    Ok(())
}

/// An expired session's original reads as a note saying so, not as an error.
fn expired(pin: RecordPin) -> ContextResult<(Value, Vec<RecordPin>)> {
    let value = json!({ "pin": pin, "expired": true, "text": EXPIRED_ORIGINAL });
    Ok((value, Vec::new()))
}

fn to_value(value: impl Serialize) -> ContextResult<Value> {
    serde_json::to_value(value).map_err(|e| ContextError::InvalidInput(e.to_string()))
}

fn execute(store: &ContextStore<'_>, command: Command) -> ContextResult<(Value, Vec<RecordPin>)> {
    match command {
        Command::SearchHistory { query } => Ok((to_value(store.search_history(query)?)?, Vec::new())),
        Command::History { session, after, limit } => {
            Ok((to_value(store.history(&session, after, limit)?)?, Vec::new()))
        }
        Command::Inspect { pin } => {
            refuse_memory(&pin)?;
            let record = match store.read(&pin) {
                Ok(record) => record,
                Err(ContextError::Expired(_)) => return expired(pin),
                Err(error) => return Err(error),
            };
            // A history record's metadata outlives its original; say the original is gone.
            let gone = match record.header.history.as_ref() {
                Some(history) => matches!(store.session_state(&history.session)?, SessionState::Expired { .. }),
                None => false,
            };
            let mut value = to_value(record)?;
            if gone {
                value["expired"] = json!(true);
                value["original"] = json!(EXPIRED_ORIGINAL);
            }
            Ok((value, vec![pin]))
        }
        Command::Read { pin, offset, limit } => {
            refuse_memory(&pin)?;
            if !(4..=65536).contains(&limit) {
                return Err(ContextError::InvalidInput("text page limit must be 4..=65536 bytes".into()));
            }
            let from = offset.saturating_sub(3);
            let page = match store.read_payload(&pin, from, limit + 6) {
                Ok(page) => page,
                Err(ContextError::Expired(_)) => return expired(pin),
                Err(error) => return Err(error),
            };
            let mut value = to_value(super::read::text_page(page, from, offset, limit)?)?;
            value["pin"] = to_value(&pin)?;
            Ok((value, vec![pin]))
        }
    }
}

struct ContextTool(Arc<ContextCoordinator>);

#[async_trait::async_trait]
impl ToolHandler for ContextTool {
    async fn execute_with_sources(
        &self,
        input: &Value,
        invocation: &ToolInvocationContext,
    ) -> anyhow::Result<DerivedToolOutput> {
        let run = invocation
            .run
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("context requires a harness run identity"))?;
        let command: Command = serde_json::from_value(normalize(input)?)?;
        let (value, sources) = self
            .0
            .call(self.0.access(Some(run), Actor::Assistant), move |store| execute(store, command))
            .await?;
        anyhow::ensure!(
            sources.len() < MAX_CONTEXT_SOURCES,
            "context result needs too many source dependencies; request a smaller page"
        );
        Ok(DerivedToolOutput { value, sources })
    }

    async fn execute(&self, input: &Value, invocation: &ToolInvocationContext) -> anyhow::Result<Value> {
        Ok(self.execute_with_sources(input, invocation).await?.value)
    }
}

impl ContextCoordinator {
    pub fn tool(self: &Arc<Self>) -> Tool {
        Tool {
            name: "context".into(),
            description: "Look up this user's original conversation history. Supply one request with its command and arguments. search_history finds records containing a text, across sessions or in one; history lists one session's records in order; inspect returns one record by its exact pin; read returns a record's original bytes as UTF-8 text with its byte offset, next_offset and total_bytes, so continue with the same pin and the returned next_offset (limit 4..65536 bytes). Use search_history for a detail missing from the conversation, then read its pin. Use only exact RecordPins returned by tools; never invent pins. Copy cursors from the preceding result; never construct them. Set unused optional fields to null. An original whose session has expired reads as 原文已过期. Nothing here saves anything.".into(),
            input_schema: input_schema(),
            output_schema: serde_json::json!({}),
            feature: crate::features::FeatureId::new(crate::features::KNOWLEDGE_MEMORY).expect("static feature id"),
            effect: ToolEffectContract::read_only(),
            memory_exposure: MemoryExposureContract::none(),
            distillable: false,
            handler: Arc::new(ContextTool(self.clone())),
        }
    }
}
