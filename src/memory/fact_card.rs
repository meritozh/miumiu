//! Default rendering for the scoped, ordered facts supplied by the host.
use miumiu_core::alignment::{
    AlignmentProvider, CardChange, CardFact, CardScope, FactId, OwnerTier,
};

pub struct FactCard;

impl AlignmentProvider for FactCard {
    fn card(&self, facts: &[CardFact], _: &CardScope) -> Vec<String> {
        facts.iter().map(line).collect()
    }

    fn delta(&self, changes: &[CardChange]) -> Vec<String> {
        changes
            .iter()
            .map(|change| match change {
                CardChange::Upsert(fact) => line(fact),
                CardChange::Withdrawn(id) => format!("- Withdrawn ({})", short_id(*id)),
            })
            .collect()
    }
}

fn line(fact: &CardFact) -> String {
    let tier = match fact.tier {
        OwnerTier::Stated => "stated",
        OwnerTier::Confirmed => "confirmed",
    };
    let date = chrono::DateTime::from_timestamp_millis(fact.since_ms as i64)
        .map(|time| time.date_naive().to_string())
        .unwrap_or_else(|| "unknown".into());
    format!(
        "- [{tier}] ({}) {} (since {date})",
        short_id(fact.id),
        fact.statement
    )
}

// UUIDv7 starts with the timestamp. Use the random suffix.
fn short_id(id: FactId) -> String {
    format!("{:08x}", id.as_u128() as u32)
}
