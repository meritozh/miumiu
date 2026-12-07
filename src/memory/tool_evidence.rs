//! Convert a canonical receipt to the evidence class, bounded native bytes
//! and explicit provider-facing allowlist. A tool result's presence or success
//! alone never authorizes disclosure of any argument, output or error.
use miumiu_contracts::run::ToolCallEntry;
use miumiu_core::{
    tool::{MemoryExposureContract, ToolEffectContract, ToolOutcome},
    EffectClass,
};
use mmdb::native_memory::EvidenceClass;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
// Keeping each projection view small makes the aggregate Dream request stay
// below its global bound even when both evidence and candidate pools are full.
// Native evidence remains exact and is never truncated by this adapter.
pub const MAX_PIPELINE_MODEL_TEXT_BYTES: usize = 1_024;

pub fn classify_tool_evidence(effect: ToolEffectContract, outcome: ToolOutcome) -> EvidenceClass {
    match outcome {
        ToolOutcome::RejectedBeforeDispatch | ToolOutcome::FailedNoEffect => {
            EvidenceClass::ToolObservation
        }
        ToolOutcome::Succeeded | ToolOutcome::EffectUnknown => match effect.effect_class {
            EffectClass::Pure | EffectClass::ReadOnly => EvidenceClass::ToolObservation,
            EffectClass::IdempotentWrite | EffectClass::NonIdempotentWrite => {
                EvidenceClass::ActionOutcome
            }
        },
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CanonicalToolEvidence<'a> {
    schema_version: u32,
    terminal_status: &'a str,
    tool: &'a ToolCallEntry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StoredCanonicalToolEvidence {
    schema_version: u32,
    terminal_status: String,
    tool: ToolCallEntry,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct OversizedCanonicalToolEvidence {
    schema_version: u32,
    terminal_status: String,
    tool_name: String,
    effect_class: EffectClass,
    outcome: Option<ToolOutcome>,
    status: String,
    started_at_ts: u64,
    completed_at_ts: Option<u64>,
    supports_idempotency_key: bool,
    memory_exposure: MemoryExposureContract,
    exposed: ToolMemoryExposureView,
    payload_values_withheld: bool,
    original_bytes: usize,
    payload_digest: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolInferenceView<'a> {
    schema_version: u32,
    terminal_status: &'a str,
    tool_name: &'a str,
    effect_class: EffectClass,
    outcome: Option<ToolOutcome>,
    status: &'a str,
    started_at_ts: u64,
    completed_at_ts: Option<u64>,
    supports_idempotency_key: bool,
    exposed: ToolMemoryExposureView,
    payload_values_withheld: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct ToolMemoryExposureView {
    schema_version: u32,
    contract_valid: bool,
    arguments: BTreeMap<String, serde_json::Value>,
    result: BTreeMap<String, serde_json::Value>,
    error: BTreeMap<String, serde_json::Value>,
    redacted_fields: usize,
    missing_fields: usize,
    aggregate_bytes: usize,
    truncated: bool,
}

pub fn canonical_tool_evidence_text(
    tool: &ToolCallEntry,
    terminal_status: &str,
) -> anyhow::Result<String> {
    let exposed = project_tool_memory_exposure(tool);
    let exact = serde_json::to_string(&CanonicalToolEvidence {
        schema_version: 1,
        terminal_status,
        tool,
    })?;
    if exact.len() <= mmdb::native_memory::MAX_TEXT_BYTES {
        return Ok(exact);
    }
    // RuntimeStore remains the exact canonical receipt. The native projection
    // uses a bounded envelope containing only structural metadata and the
    // contract-approved safe projection, so one oversized payload cannot
    // dead-letter the durable memory queue.
    Ok(serde_json::to_string(&OversizedCanonicalToolEvidence {
        schema_version: 1,
        terminal_status: terminal_status.to_string(),
        tool_name: tool.tool_name.clone(),
        effect_class: tool.effect_contract.effect_class,
        outcome: tool.outcome,
        status: tool.status.clone(),
        started_at_ts: tool.started_at_ts,
        completed_at_ts: tool.completed_at_ts,
        supports_idempotency_key: tool.effect_contract.supports_idempotency_key,
        memory_exposure: tool.memory_exposure.clone(),
        exposed,
        payload_values_withheld: true,
        original_bytes: exact.len(),
        payload_digest: blake3::hash(exact.as_bytes()).to_hex().to_string(),
    })?)
}

pub fn evidence_model_view(class: EvidenceClass, exact_text: &str) -> String {
    if matches!(
        class,
        EvidenceClass::ToolObservation | EvidenceClass::ActionOutcome
    ) {
        return tool_model_view(exact_text);
    }
    bounded_model_text(exact_text)
}

fn tool_model_view(exact_text: &str) -> String {
    if let Ok(stored) = serde_json::from_str::<StoredCanonicalToolEvidence>(exact_text) {
        let exposed = project_tool_memory_exposure(&stored.tool);
        return serialize_tool_model_view(ToolInferenceView {
            schema_version: stored.schema_version,
            terminal_status: &stored.terminal_status,
            tool_name: &stored.tool.tool_name,
            effect_class: stored.tool.effect_contract.effect_class,
            outcome: stored.tool.outcome,
            status: &stored.tool.status,
            started_at_ts: stored.tool.started_at_ts,
            completed_at_ts: stored.tool.completed_at_ts,
            supports_idempotency_key: stored.tool.effect_contract.supports_idempotency_key,
            exposed,
            payload_values_withheld: true,
        });
    }
    if let Ok(stored) = serde_json::from_str::<OversizedCanonicalToolEvidence>(exact_text) {
        if !stored.payload_values_withheld
            || stored.original_bytes <= mmdb::native_memory::MAX_TEXT_BYTES
            || stored.payload_digest.is_empty()
            || stored.memory_exposure.validate().is_err()
            || stored.exposed.schema_version != stored.memory_exposure.schema_version()
        {
            return "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string();
        }
        return serialize_tool_model_view(ToolInferenceView {
            schema_version: stored.schema_version,
            terminal_status: &stored.terminal_status,
            tool_name: &stored.tool_name,
            effect_class: stored.effect_class,
            outcome: stored.outcome,
            status: &stored.status,
            started_at_ts: stored.started_at_ts,
            completed_at_ts: stored.completed_at_ts,
            supports_idempotency_key: stored.supports_idempotency_key,
            exposed: stored.exposed,
            payload_values_withheld: true,
        });
    }
    "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string()
}

fn serialize_tool_model_view(view: ToolInferenceView<'_>) -> String {
    match serde_json::to_string(&view) {
        Ok(text) if text.len() <= MAX_PIPELINE_MODEL_TEXT_BYTES => text,
        Ok(_) => {
            let structural = ToolInferenceView {
                exposed: ToolMemoryExposureView {
                    schema_version: view.exposed.schema_version,
                    contract_valid: view.exposed.contract_valid,
                    redacted_fields: view.exposed.redacted_fields,
                    missing_fields: view.exposed.missing_fields,
                    truncated: true,
                    ..ToolMemoryExposureView::default()
                },
                ..view
            };
            serde_json::to_string(&structural).unwrap_or_else(|_| {
                "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string()
            })
        }
        Err(_) => "{\"schemaVersion\":1,\"payloadValuesWithheld\":true}".to_string(),
    }
}

fn project_tool_memory_exposure(tool: &ToolCallEntry) -> ToolMemoryExposureView {
    let contract = &tool.memory_exposure;
    let mut view = ToolMemoryExposureView {
        schema_version: contract.schema_version(),
        contract_valid: contract.validate().is_ok(),
        ..ToolMemoryExposureView::default()
    };
    if !view.contract_valid {
        return view;
    }

    let arguments = tool
        .arguments_json
        .as_deref()
        .and_then(parse_structured_tool_value);
    let result = tool
        .result_json
        .as_deref()
        .and_then(parse_structured_tool_value);
    let error = tool.error.as_deref().and_then(parse_structured_tool_value);
    for (source, pointers, target) in [
        (
            arguments.as_ref(),
            contract.argument_fields(),
            ExposureTarget::Arguments,
        ),
        (
            result.as_ref(),
            contract.result_fields(),
            ExposureTarget::Result,
        ),
        (
            error.as_ref(),
            contract.error_fields(),
            ExposureTarget::Error,
        ),
    ] {
        for pointer in pointers {
            if super::inference_types::label_looks_sensitive(pointer)
                || super::inference_types::text_looks_sensitive(pointer)
            {
                view.redacted_fields += 1;
                continue;
            }
            let Some(value) = source.and_then(|source| source.pointer(pointer)) else {
                view.missing_fields += 1;
                continue;
            };
            if json_value_looks_sensitive(value) {
                view.redacted_fields += 1;
                continue;
            }
            exposure_map_mut(&mut view, target).insert(pointer.clone(), value.clone());
            let aggregate_bytes = exposed_value_bytes(&view);
            if aggregate_bytes > contract.max_bytes() {
                exposure_map_mut(&mut view, target).remove(pointer);
                view.truncated = true;
                continue;
            }
            view.aggregate_bytes = aggregate_bytes;
        }
    }
    view
}

#[derive(Clone, Copy)]
enum ExposureTarget {
    Arguments,
    Result,
    Error,
}

fn exposure_map_mut(
    view: &mut ToolMemoryExposureView,
    target: ExposureTarget,
) -> &mut BTreeMap<String, serde_json::Value> {
    match target {
        ExposureTarget::Arguments => &mut view.arguments,
        ExposureTarget::Result => &mut view.result,
        ExposureTarget::Error => &mut view.error,
    }
}

fn exposed_value_bytes(view: &ToolMemoryExposureView) -> usize {
    serde_json::to_vec(&(&view.arguments, &view.result, &view.error))
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

fn parse_structured_tool_value(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str(text).ok()
}

fn json_value_looks_sensitive(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            false
        }
        serde_json::Value::String(value) => super::inference_types::text_looks_sensitive(value),
        serde_json::Value::Array(values) => values.iter().any(json_value_looks_sensitive),
        serde_json::Value::Object(values) => values.iter().any(|(key, value)| {
            super::inference_types::label_looks_sensitive(key)
                || super::inference_types::text_looks_sensitive(key)
                || json_value_looks_sensitive(value)
        }),
    }
}

pub fn bounded_model_text(text: &str) -> String {
    if text.len() <= MAX_PIPELINE_MODEL_TEXT_BYTES {
        return text.to_string();
    }
    let marker = format!("\n[truncated; original_bytes={}]", text.len());
    let mut excerpt_end = MAX_PIPELINE_MODEL_TEXT_BYTES.saturating_sub(marker.len());
    while excerpt_end > 0 && !text.is_char_boundary(excerpt_end) {
        excerpt_end -= 1;
    }
    format!("{}{}", &text[..excerpt_end], marker)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tools_without_contract_expose_no_values_and_contract_bytes_are_hard_bounded() {
        let mut tool = ToolCallEntry {
            tool_call_id: "call".into(),
            session_id: "session".into(),
            turn_id: "turn".into(),
            tool_name: "weather".into(),
            effect_contract: ToolEffectContract::read_only(),
            memory_exposure: MemoryExposureContract::none(),
            arguments_json: Some(serde_json::json!({"city": "Hangzhou"}).to_string()),
            result_json: Some(serde_json::json!({"summary": "sunny"}).to_string()),
            status: "completed".into(),
            outcome: Some(ToolOutcome::Succeeded),
            error: None,
            started_at_ts: 1,
            completed_at_ts: Some(2),
        };
        let exact = canonical_tool_evidence_text(&tool, "completed").unwrap();
        let provider_view = tool_model_view(&exact);
        assert!(!provider_view.contains("Hangzhou"));
        assert!(!provider_view.contains("sunny"));

        tool.memory_exposure = MemoryExposureContract::json_pointers(
            vec!["/city".into()],
            vec!["/summary".into()],
            vec![],
            32,
        )
        .unwrap();
        tool.arguments_json = Some(serde_json::json!({"city": "H".repeat(256)}).to_string());
        let projected = project_tool_memory_exposure(&tool);
        assert!(projected.truncated);
        assert!(projected.aggregate_bytes <= 32);
        assert!(!serde_json::to_string(&projected)
            .unwrap()
            .contains(&"H".repeat(64)));
    }
}
