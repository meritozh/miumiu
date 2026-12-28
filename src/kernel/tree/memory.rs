//! Memory disclosures are admitted before the first generation of an Owner
//! turn. The committed cursor also covers changes elided by the byte limit.
use super::*;
use miumiu_core::{
    alignment::{CardScope, MemoryDelta},
    entry::{Author, ContextKind},
};

impl Session {
    fn owner_input(&self, turn: Turn) -> Option<Seq> {
        self.view
            .window
            .iter()
            .rev()
            .take_while(|r| r.turn == turn)
            .filter_map(|r| match r.entry {
                Entry::Input { author, .. } => Some((r.seq, author)),
                _ => None,
            })
            .last()
            .filter(|(_, author)| *author == Author::Owner)
            .map(|(seq, _)| seq)
    }

    pub(super) async fn memory_delta(&mut self, turn: Turn) -> Result<()> {
        if !self.head.spec().disclose_memory || self.owner_input(turn).is_none() {
            return Ok(());
        }
        let previous = self
            .view
            .window
            .iter()
            .rev()
            .find_map(|r| match &r.entry {
                Entry::Context {
                    kind: ContextKind::MemoryDelta,
                    text,
                } => Some(MemoryDelta::decode(text)),
                _ => None,
            })
            .transpose()
            .map_err(|_| mmdb::StoreError::Corrupt("invalid memory delta"))?;
        let basis = self.head.record().basis;
        let after = previous.map_or(basis, |delta| basis.max(delta.through()));
        let scope = CardScope {
            project: self.head.spec().project.clone(),
        };
        let provider = self.drivers.alignment.clone();
        let (delta, visibility) = self
            .reader
            .read(move |db| {
                let delta = crate::kernel::memory::delta(db, &scope, after, provider.as_ref())?;
                Ok((delta, db.visibility_epoch()?))
            })
            .await?;
        let Some(text) = delta else { return Ok(()) };
        let change = self.decide(Command::Observed(Observation {
            turn,
            event: Event::Context(ContextKind::MemoryDelta, text),
        }))?;
        let mut batch = self
            .writer
            .commit_at(vec![change], Some(visibility))
            .await?;
        self.view.apply(batch.pop().expect("single delta commit"))?;
        Ok(())
    }
}
