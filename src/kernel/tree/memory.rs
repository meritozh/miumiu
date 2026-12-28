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

impl Tree {
    pub(super) async fn dispatch_memory(
        &mut self,
        id: SessionId,
        turn: Turn,
        dispatch: builtin::Dispatch,
    ) -> Result<Next> {
        use crate::kernel::memory::ModelMemory;
        use miumiu_core::{decide::Completion, memory::tools::MemoryCall};

        let session = &self.sessions[&id];
        if !session.head.spec().disclose_memory {
            return Err(Rejection::Denied.into());
        }
        let name = &dispatch.intent.policy.tool;
        let Ok(call) = MemoryCall::parse(name, dispatch.arguments.clone()) else {
            return Ok(Next::Refused("invalid memory tool arguments"));
        };
        self.commit_dispatch(id, turn, Event::Intent(dispatch.intent.clone()))
            .await?;
        let session = self.sessions.get_mut(&id).unwrap();
        let intent = &dispatch.intent;
        let observed = |completion| Observation {
            turn,
            event: Event::Tool {
                call: intent.call,
                attempt: intent.attempt,
                completion,
            },
        };
        if dispatch.check(&session.view, &self.drivers).is_err() {
            session.observed(observed(Completion::Interrupted)).await?;
            return Ok(Next::Recorded);
        }
        let memory = ModelMemory::for_turn(
            &session.reader,
            &session.writer,
            session.head.spec(),
            session.owner_input(turn),
            self.drivers.clock.now_ms(),
        )?;
        let visibility = *session.writer.visibility.borrow();
        let read = !matches!(call, MemoryCall::Remember { .. });
        let result = match call {
            MemoryCall::Recall { query, class } => memory.recall(query, class).await,
            MemoryCall::Zoom { fact_id, page } => memory.zoom(fact_id, page).await,
            MemoryCall::Remember { statement, class } => memory.remember(statement, class).await,
        };
        let completion = match result {
            Ok(text) => Completion::Ok(text),
            Err(Error::NotFound) => Completion::Err("NotFound".into()),
            Err(Error::Rejected(_)) => Completion::Err("memory request refused".into()),
            Err(error) => return Err(error),
        };
        // A purge racing a read may not publish stale evidence to the log.
        // A completed write publishes only a proposal ID, never its text.
        let change = session.decide(Command::Observed(observed(completion)))?;
        match session
            .writer
            .commit_at(vec![change], read.then_some(visibility))
            .await
        {
            Ok(mut batch) => session
                .view
                .apply(batch.pop().expect("single memory result"))?,
            Err(Error::Rejected(Rejection::Stale)) => {
                session
                    .observed(observed(Completion::Err(
                        "memory visibility changed".into(),
                    )))
                    .await?;
            }
            Err(error) => return Err(error),
        }
        Ok(Next::Recorded)
    }
}
