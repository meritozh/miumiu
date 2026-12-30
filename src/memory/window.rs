//! A proposal can cite only the visible log of this chat, never a copied
//! fork prefix, a pending turn, a private reasoning block or a draft.
use super::distill::{DistillRecord, DistillSource};
use crate::kernel::{Kernel, SessionSummary};
use miumiu_core::{
    decide::TurnState,
    entry::{
        Actor, Answer, Author, Entry, Execution, ModelItem, Outcome, Part, Record, ToolResult,
    },
    session::{AttemptNo, CallId, Seq},
};

const RECORD_BYTES: usize = 8 * 1024;
const WINDOW_BYTES: usize = 32 * 1024;
const MAX_RECORDS: usize = 128;
const PAGE: u64 = 64;

#[derive(Default)]
pub(super) struct Window {
    pub through: Seq,
    pub records: Vec<(Seq, DistillRecord)>,
    bytes: usize,
}

/// Candidates stay provisional until the matching TurnEnd. Even a turn
/// larger than the prompt budget can be consumed over successive rounds.
#[derive(Default)]
struct Turn {
    tool: Option<(CallId, AttemptNo, String)>,
    candidates: Window,
    full: bool,
}

impl Window {
    pub async fn read(
        kernel: &Kernel,
        session: &SessionSummary,
        from: Seq,
        mut min_turns: u32,
        distillable: impl Fn(&str) -> bool,
    ) -> anyhow::Result<Self> {
        let spec = &session.head.spec;
        let start = from
            .max(spec.visible_from.saturating_sub(1))
            .max(spec.forked_from.map_or(0, |(_, at)| at));
        let mut window = Window {
            through: start,
            ..Self::default()
        };
        let mut turn = Turn::default();
        let active = matches!(
            session.state,
            Some(TurnState::Running | TurnState::Stopping)
        );
        let closed = session.last_turn.saturating_sub(u64::from(active));
        let mut after = start;
        while after < session.through {
            let end = session.through.min(after.saturating_add(PAGE));
            let page = kernel
                .history(spec.id, end.checked_add(1), (end - after) as usize)
                .await?;
            for row in page.records {
                if row.turn > closed {
                    return Ok(window);
                }
                let Entry::TurnEnd { outcome, .. } = row.entry else {
                    turn.observe(row, &window, &distillable);
                    continue;
                };
                // Turn numbers are contiguous. The first end in this
                // range also counts a partially processed long turn.
                if closed.saturating_sub(row.turn) + 1 < u64::from(min_turns) {
                    return Ok(Self {
                        through: from,
                        ..Self::default()
                    });
                }
                min_turns = 0;
                if !window.finish(std::mem::take(&mut turn), outcome, row.seq) {
                    return Ok(window);
                }
            }
            after = end;
        }
        // Mode changes and late verdicts can follow the final TurnEnd.
        // They carry no evidence and must not indefinitely block expiry.
        window.through = after;
        Ok(window)
    }

    fn finish(&mut self, turn: Turn, outcome: Outcome, end: Seq) -> bool {
        if outcome == Outcome::Completed {
            self.bytes += turn.candidates.bytes;
            self.records.extend(turn.candidates.records);
            if turn.full {
                // Stop at the last included source, before any pending
                // intent for the next (serially dispatched) tool result.
                self.through = self.records.last().expect("one record always fits").0;
                return false;
            }
        }
        self.through = end;
        true
    }
}

impl Turn {
    fn observe(&mut self, row: Record, prior: &Window, distillable: &impl Fn(&str) -> bool) {
        if self.full {
            return;
        }
        let seq = row.seq;
        let Some(record) = self.evidence(row, distillable) else {
            return;
        };
        if record.text.trim().is_empty() {
            return;
        }
        if prior.bytes + self.candidates.bytes + record.text.len() > WINDOW_BYTES
            || prior.records.len() + self.candidates.records.len() >= MAX_RECORDS
        {
            self.full = true;
            return;
        }
        self.candidates.bytes += record.text.len();
        self.candidates.records.push((seq, record));
    }

    fn evidence(
        &mut self,
        row: Record,
        distillable: &impl Fn(&str) -> bool,
    ) -> Option<DistillRecord> {
        let (source, mut text) = match row.entry {
            Entry::Input {
                author: Author::Owner,
                parts,
                ..
            } => {
                let text = parts
                    .into_iter()
                    .filter_map(|part| match part {
                        Part::Text(text) => Some(text),
                        Part::Media { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (DistillSource::User, text)
            }
            Entry::Verdict {
                by: Actor::Owner,
                answer: Answer::DeclineWithReason(reason),
                ..
            } => (DistillSource::User, reason),
            Entry::Model { items, .. } => {
                if items
                    .iter()
                    .any(|item| matches!(item, ModelItem::ToolCall { .. }))
                {
                    return None;
                }
                let text = items
                    .into_iter()
                    .filter_map(|item| match item {
                        ModelItem::Text(text) => Some(text),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                (DistillSource::Assistant, text)
            }
            Entry::Intent(intent) => {
                let policy = intent.policy;
                self.tool = (policy.execution == Execution::Builtin
                    && policy.permitted
                    && distillable(&policy.tool))
                .then_some((intent.call, intent.attempt, policy.tool));
                return None;
            }
            Entry::Outcome {
                call,
                attempt,
                result: ToolResult::Ok(output),
            } => {
                let (_, _, name) = self
                    .tool
                    .take()
                    .filter(|(id, n, _)| (*id, *n) == (call, attempt))?;
                (DistillSource::Tool { name }, output.text().to_owned())
            }
            _ => return None,
        };
        let at = i64::try_from(row.at_ms)
            .ok()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC)
            .with_timezone(&chrono::Local)
            .fixed_offset();
        text.truncate(text.floor_char_boundary(RECORD_BYTES));
        Some(DistillRecord { source, at, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miumiu_core::session::GateId;

    #[test]
    fn only_owner_decline_reasons_are_user_evidence() {
        let at_ms = 1_767_000_000_000;
        let evidence = |by, answer| {
            let entry = Entry::Verdict {
                gate: GateId(uuid::Uuid::nil()),
                by,
                answer,
            };
            Turn::default().evidence(
                Record { seq: 1, turn: 1, at_ms, entry },
                &|_| false,
            )
        };
        let reason = Answer::DeclineWithReason("read only".into());
        let record = evidence(Actor::Owner, reason.clone()).unwrap();
        assert_eq!(record.at.timestamp_millis(), at_ms as i64);
        assert_eq!(record.source, DistillSource::User);
        assert_eq!(record.text, "read only");
        assert!(evidence(Actor::Owner, Answer::Decline).is_none());
        assert!(evidence(Actor::Kernel, reason).is_none());
    }
}
