//! Chat proposals retain the human time unit until they enter the work domain.
use super::{object, without_null_fields, IntakeProposal};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Map, Value};

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Unit {
    Milliseconds,
    Seconds,
    Minutes,
    Hours,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActiveTime {
    amount: u64,
    unit: Unit,
}

impl ActiveTime {
    fn milliseconds(self) -> Result<u64> {
        let multiplier = match self.unit {
            Unit::Milliseconds => 1,
            Unit::Seconds => 1_000,
            Unit::Minutes => 60_000,
            Unit::Hours => 3_600_000,
        };
        self.amount
            .checked_mul(multiplier)
            .context("active-time budget exceeds the millisecond limit")
    }
}

pub(super) fn schema() -> Value {
    object(
        json!({"amount":{"type":"integer","minimum":0},"unit":{"enum":["milliseconds","seconds","minutes","hours"]}}),
        &["amount", "unit"],
    )
}

pub(super) fn decode_proposal(input: Value) -> Result<IntakeProposal> {
    let mut input = without_null_fields(input);
    if let Some(items) = input.get_mut("items").and_then(Value::as_array_mut) {
        for item in items {
            if let Some(budget) = item
                .pointer_mut("/action/spec/budget")
                .and_then(Value::as_object_mut)
            {
                normalize(budget, false)?;
            }
            if let Some(patch) = item
                .pointer_mut("/action/amendment")
                .and_then(Value::as_object_mut)
            {
                normalize(patch, true)?;
            }
        }
    }
    Ok(serde_json::from_value(input)?)
}

fn normalize(fields: &mut Map<String, Value>, amendment: bool) -> Result<()> {
    let Some(mut time) = fields.remove("max_active_time") else {
        return Ok(());
    };
    // A previously issued millisecond-only proposal may be replayed unchanged.
    ensure!(
        !fields.contains_key("max_active_ms"),
        "specify only one active-time budget"
    );
    if !amendment || time["kind"] == "set" {
        let value = if amendment {
            &mut time["value"]
        } else {
            &mut time
        };
        let duration: ActiveTime = serde_json::from_value(value.take())?;
        *value = json!(duration.milliseconds()?);
    }
    fields.insert("max_active_ms".into(), time);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create(budget: Value) -> Value {
        json!({"items":[{"basis":"600 seconds","action":{"kind":"create","spec":{"goal":"research","requirements":["report"],"budget":budget}}}]})
    }

    #[test]
    fn explicit_seconds_and_legacy_milliseconds_freeze_the_same_proposal() {
        let seconds = create(json!({"max_active_time":{"amount":600,"unit":"seconds"}}));
        let legacy = create(json!({"max_active_ms":600000}));
        assert_eq!(
            serde_json::to_vec(&decode_proposal(seconds).unwrap()).unwrap(),
            serde_json::to_vec(&decode_proposal(legacy).unwrap()).unwrap()
        );
        for budget in [
            json!({"max_active_time":{"amount":u64::MAX,"unit":"seconds"}}),
            json!({"max_active_time":{"amount":600,"unit":"seconds"},"max_active_ms":600}),
        ] {
            assert!(decode_proposal(create(budget)).is_err());
        }
    }

    #[test]
    fn amendment_converts_only_the_requested_time_limit() {
        let input = json!({"items":[{"basis":"ten minutes","action":{"kind":"follow_up","purpose":"instruction","resume":true,"amendment":{"base_spec_revision":1,"max_active_time":{"kind":"set","value":{"amount":10,"unit":"minutes"}}}}}]});
        let actual = serde_json::to_value(decode_proposal(input).unwrap()).unwrap();
        let patch = &actual["items"][0]["action"]["amendment"];
        assert_eq!(patch["max_active_ms"], json!({"kind":"set","value":600000}));
        assert_eq!(patch["max_tokens"], json!({"kind":"keep"}));
    }
}
