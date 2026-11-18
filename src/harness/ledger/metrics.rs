//! Aggregate only fixed host labels. A retried transaction discards its tentative
//! counters along with its event writes. No provider strings or IDs become labels.
use super::*;
use std::collections::BTreeMap;

const SHARDS: u8 = 16;
const PREFIX: &str = "metrics/v1/";

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct FirstEventLatency {
    pub samples: u64,
    pub total_ms: u64,
    pub max_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct HarnessCounters {
    pub routed_by_reason: BTreeMap<String, u64>,
    pub blocked_by_reason: BTreeMap<String, u64>,
    pub outcomes: BTreeMap<String, u64>,
    pub controls: BTreeMap<String, u64>,
    pub completed_handoffs: u64,
    /// Dispatch intent to the first durable driver acknowledgement.
    pub first_event_latency: FirstEventLatency,
}

#[derive(Debug, Serialize)]
pub struct HarnessMetrics {
    pub recorded_at_ms: i64,
    pub counters: HarnessCounters,
    pub active_leases: usize,
    pub active_lease_scan_complete: bool,
}

fn count(values: &mut BTreeMap<String, u64>, label: &str) {
    let n = values.entry(label.into()).or_default();
    *n = n.saturating_add(1);
}

fn reason(value: &Value) -> &str {
    match value.get("reason").and_then(Value::as_str) {
        Some(
            v @ ("fixed"
            | "agent_suggestion"
            | "user_preference"
            | "recent_success"
            | "builtin_default"
            | "eligible_profile"
            | "no_eligible_profile"
            | "unknown_profile"
            | "workspace_unavailable"
            | "insufficient_isolation"
            | "budget_unenforceable"
            | "scope_unavailable"
            | "unavailable"
            | "workspace_busy"
            | "session_busy"),
        ) => v,
        _ => "other",
    }
}

impl HarnessCounters {
    fn merge(&mut self, other: Self) {
        for (target, source) in [
            (&mut self.routed_by_reason, other.routed_by_reason),
            (&mut self.blocked_by_reason, other.blocked_by_reason),
            (&mut self.outcomes, other.outcomes),
            (&mut self.controls, other.controls),
        ] {
            for (key, n) in source {
                let value = target.entry(key).or_default();
                *value = value.saturating_add(n);
            }
        }
        let t = &mut self.first_event_latency;
        let s = other.first_event_latency;
        t.samples = t.samples.saturating_add(s.samples);
        t.total_ms = t.total_ms.saturating_add(s.total_ms);
        t.max_ms = t.max_ms.max(s.max_ms);
        self.completed_handoffs = self
            .completed_handoffs
            .saturating_add(other.completed_handoffs);
    }
}

impl Transaction<'_> {
    pub(super) fn count_event(&mut self, event: &AttemptEvent) {
        if event.source_event_id.is_some() {
            return;
        }
        let p = &event.payload;
        match event.kind.as_str() {
            "routing_blocked" => count(
                &mut self
                    .metrics
                    .get_or_insert_with(Default::default)
                    .blocked_by_reason,
                reason(p),
            ),
            "dispatch_intent" => {
                let counters = self.metrics.get_or_insert_with(Default::default);
                count(&mut counters.routed_by_reason, reason(&p["decision"]));
                if event.key.as_ref().is_some_and(|k| k.fence > 1) {
                    counters.completed_handoffs += 1;
                }
            }
            "attempt_outcome" => {
                if let Some(phase @ ("settled" | "failed" | "cancelled" | "needs_reconciliation")) =
                    p["phase"].as_str()
                {
                    count(
                        &mut self.metrics.get_or_insert_with(Default::default).outcomes,
                        phase,
                    );
                }
            }
            "control_receipt" => {
                let Some(kind @ ("cancel" | "handoff" | "reconcile" | "approve" | "deny")) =
                    p.pointer("/action/kind").and_then(Value::as_str)
                else {
                    return;
                };
                let Some(
                    status @ ("accepted" | "already_resolved" | "stale_fence" | "scope_changed"
                    | "blocked"),
                ) = p.pointer("/receipt/status").and_then(Value::as_str)
                else {
                    return;
                };
                count(
                    &mut self.metrics.get_or_insert_with(Default::default).controls,
                    &format!("{kind}.{status}"),
                );
            }
            _ => {}
        }
    }
    pub(super) fn count_first_event(&mut self, at: i64, started: i64) {
        let ms = u64::try_from(at.saturating_sub(started)).unwrap_or(0);
        self.metrics
            .get_or_insert_with(Default::default)
            .first_event_latency = FirstEventLatency {
            samples: 1,
            total_ms: ms,
            max_ms: ms,
        };
    }
    pub(super) fn flush_metrics(&mut self) -> Result<()> {
        let Some(delta) = self.metrics.take() else {
            return Ok(());
        };
        let shard = blake3::hash(self.run.run_id.as_bytes()).as_bytes()[0] % SHARDS;
        let name = format!("{PREFIX}{shard:02}");
        let (mut counts, revision) =
            get::<HarnessCounters>(&self.ledger.state, &name)?.unwrap_or_default();
        counts.merge(delta);
        self.writes.push(put(name, &counts, revision)?);
        Ok(())
    }
}

impl AttemptLedger {
    pub fn metrics(&self) -> Result<HarnessMetrics> {
        let mut counters = HarnessCounters::default();
        for shard in 0..SHARDS {
            if let Some((row, _)) =
                get::<HarnessCounters>(&self.state, &format!("{PREFIX}{shard:02}"))?
            {
                counters.merge(row);
            }
        }
        let mut cursor = None;
        let mut active_leases = 0;
        for _ in 0..16 {
            let page = self
                .state
                .scan_page_after(NS, "open/", cursor.as_deref(), 64, 256)?;
            active_leases += page.entries.len();
            cursor = page.next_after;
            if cursor.is_none() {
                break;
            }
        }
        Ok(HarnessMetrics {
            recorded_at_ms: now(),
            counters,
            active_leases,
            active_lease_scan_complete: cursor.is_none(),
        })
    }
}
