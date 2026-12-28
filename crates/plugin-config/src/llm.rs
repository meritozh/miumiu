//! `LlmConfig` JSON parsing and per-task routing validation.
//!
//! Per-task route resolution (config → registry) lives in
//! the runtime model registry. This module is now just
//! a thin parser + required-task-type sanity check.

use miumiu_core::llm::{LlmConfig, REQUIRED_TASK_TYPES};

pub fn load_llm_config(raw: &serde_json::Value) -> anyhow::Result<LlmConfig> {
    let llm = raw
        .get("llm")
        .ok_or_else(|| anyhow::anyhow!("Config missing 'llm' section"))?;

    let config: LlmConfig = serde_json::from_value(llm.clone())?;
    if !config.routing.is_empty() {
        for task_type in REQUIRED_TASK_TYPES {
            if !config.routing.contains_key(&task_type) {
                let name = serde_json::to_value(task_type)?
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string();
                anyhow::bail!("Config llm.routing missing required task type: '{}'", name);
            }
        }
    }

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_can_be_empty_or_include_both_required_tasks() {
        use serde_json::json;
        assert!(load_llm_config(&json!({})).is_err());
        assert!(load_llm_config(&json!({"llm":{"routing":{}}}))
            .unwrap()
            .routing
            .is_empty());
        let mut raw = json!({"llm": {
            "routing": {"chat":{"model":"a/b","reasoningEffort":"xhigh"}, "general":{"model":"c"}},
            "memoryInference":{"trustedOwners":["c"]}
        }});
        let config = load_llm_config(&raw).unwrap();
        assert_eq!(config.memory_inference.trusted_owners, ["c"]);
        raw["llm"]["routing"]
            .as_object_mut()
            .unwrap()
            .remove("chat");
        assert!(load_llm_config(&raw)
            .unwrap_err()
            .to_string()
            .contains("chat"));
    }

    #[test]
    fn legacy_fields_are_rejected() {
        use serde_json::json;
        for llm in [
            json!({"providers": {}}),
            json!({"memoryInference":{"trustedProviders":[]}}),
            json!({"routing":{"chat":{"model":"m","provider":"p"},"general":{"model":"m"}}}),
        ] {
            assert!(load_llm_config(&json!({"llm":llm})).is_err());
        }
    }
}
