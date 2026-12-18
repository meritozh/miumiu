use crate::{OperationId, TemporalFacts};
use super::storage::*;
use super::*;

impl ContextStore<'_> {
    pub fn availability_epoch(&self) -> ContextResult<u64> {
        let _guard = self.db.write_lock.lock();
        self.availability_epoch_locked()
    }

    pub(crate) fn availability_epoch_locked(&self) -> ContextResult<u64> {
        Ok(self
            .get_meta(&meta_key(
                TAG_AVAILABILITY_EPOCH,
                &owner_key(&self.access.owner),
            ))?
            .unwrap_or(0))
    }

    pub(crate) fn checkpoint_redaction_epoch_locked(&self) -> ContextResult<u64> {
        Ok(self
            .get_meta(&meta_key(
                TAG_REDACTION_EPOCH,
                &owner_key(&self.access.owner),
            ))?
            .unwrap_or(0))
    }

    pub(crate) fn advance_availability_epoch(
        &self,
        batch: &mut fjall::Batch,
    ) -> ContextResult<u64> {
        let next = self
            .availability_epoch_locked()?
            .checked_add(1)
            .ok_or(ContextError::BudgetExceeded)?;
        batch.insert(
            &self.parts.meta,
            meta_key(TAG_AVAILABILITY_EPOCH, &owner_key(&self.access.owner)),
            encode(&next)?,
        );
        Ok(next)
    }

    pub(crate) fn invalidate_checkpoint_payloads(
        &self,
        batch: &mut fjall::Batch,
        epoch: u64,
    ) -> ContextResult<()> {
        batch.insert(
            &self.parts.meta,
            meta_key(TAG_REDACTION_EPOCH, &owner_key(&self.access.owner)),
            encode(&epoch)?,
        );
        Ok(())
    }

    /// Checkpoints are immutable recovery records, fixed to committed history.
    /// A correction invalidates older checkpoints for current recovery while
    /// exact historical reads remain available. Purge or history withdrawal
    /// also hides older payloads, including unlisted inputs to a summary.
    pub fn save_checkpoint(
        &self,
        operation: OperationId,
        input: CheckpointInput,
    ) -> ContextResult<WriteReceipt> {
        validate_name(&input.session, "checkpoint session")?;
        validate_name(&input.run, "checkpoint run")?;
        if let CheckpointScope::Topic { topic_id } = &input.scope {
            validate_name(topic_id, "checkpoint topic")?;
        }
        if self
            .access
            .session
            .as_ref()
            .is_some_and(|session| *session != input.session)
            || self
                .access
                .run
                .as_ref()
                .is_some_and(|run| *run != input.run)
            || (self.access.parent_run.is_some() && !matches!(input.scope, CheckpointScope::Run))
        {
            return Err(ContextError::AccessDenied);
        }
        let bytes = encode(&input.payload)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(ContextError::InvalidInput(
                "checkpoint exceeds 128 KiB".into(),
            ));
        }
        let _guard = self.db.write_lock.lock();
        let digest = self.digest("save-checkpoint", &input)?;
        if let Some(receipt) = self.replay(operation, digest)? {
            return Ok(receipt);
        }
        self.require_active_session_locked(&input.session)?;
        if self.availability_epoch_locked()? != input.expected_availability_epoch {
            return Err(ContextError::InvalidInput(
                "context changed while checkpoint was being generated".into(),
            ));
        }
        let key = checkpoint_key(&self.access.owner, &input.session, &input.scope, &input.run);
        let previous: Option<RecordPin> = self.get_meta(&key)?;
        if previous != input.expected_previous {
            return Err(ContextError::InvalidInput(
                "checkpoint parent changed".into(),
            ));
        }
        let window = if let Some(previous) = &previous {
            self.header_locked(previous)?
                .checkpoint
                .ok_or_else(|| ContextError::Corrupt("checkpoint metadata missing".into()))?
                .window
                .checked_add(1)
                .ok_or(ContextError::BudgetExceeded)?
        } else {
            1
        };
        let anchor = self.history_anchor_locked(&input.session, input.history_sequence)?;
        let mut sources = input.sources;
        if !sources.contains(&anchor.pin) {
            sources.push(anchor.pin);
        }
        self.validate_sources(&anchor.scope, &sources, InformationKind::Inference, None)?;
        let pin = self.fresh_pin(RecordKind::Checkpoint);
        let session_index =
            super::sessions::session_checkpoint_key(&self.access.owner, &input.session, &pin.record);
        let header = self.build_header(
            pin.clone(),
            anchor.scope,
            None,
            sources,
            InformationKind::Inference,
            TemporalFacts::observed_at(crate::now_ms()),
            bytes.len() as u64,
            self.content_digest(&bytes),
            None,
            None,
            Some(CheckpointMetadata {
                scope: input.scope,
                session: input.session,
                run: input.run,
                window,
                history_sequence: input.history_sequence,
                previous,
                availability_epoch: self.availability_epoch_locked()?,
            }),
        );
        let mut batch = self.db.durable_batch();
        self.put_payload(&mut batch, &pin, &bytes);
        self.put_header(&mut batch, &header)?;
        batch.insert(&self.parts.meta, key, encode(&pin)?);
        // Lets a sweep find every checkpoint of the session, not just the latest.
        batch.insert(&self.parts.meta, session_index, encode(&pin.record)?);
        self.commit_operation(
            batch,
            operation,
            digest,
            WriteReceipt {
                pin,
                history_sequence: Some(input.history_sequence),
            },
        )
    }

    pub fn latest_checkpoint(&self, session: &str) -> ContextResult<Option<RecordHeader>> {
        self.latest_checkpoint_for(session, CheckpointScope::Session, "")
    }

    /// A run-local summary cannot advance another model window's session cursor.
    pub fn latest_run_checkpoint(
        &self,
        session: &str,
        run: &str,
    ) -> ContextResult<Option<RecordHeader>> {
        self.latest_checkpoint_for(session, CheckpointScope::Run, run)
    }

    pub fn latest_topic_checkpoint(
        &self,
        session: &str,
        topic_id: &str,
    ) -> ContextResult<Option<RecordHeader>> {
        validate_name(topic_id, "topic")?;
        self.latest_checkpoint_for(
            session,
            CheckpointScope::Topic {
                topic_id: topic_id.to_string(),
            },
            "",
        )
    }

    fn latest_checkpoint_for(
        &self,
        session: &str,
        scope: CheckpointScope,
        run: &str,
    ) -> ContextResult<Option<RecordHeader>> {
        validate_name(session, "session")?;
        if matches!(scope, CheckpointScope::Run) {
            validate_name(run, "run")?;
        }
        let _guard = self.db.write_lock.lock();
        let key = checkpoint_key(&self.access.owner, session, &scope, run);
        self.get_meta::<RecordPin>(&key)?
            .map(|pin| self.header_locked(&pin))
            .transpose()
    }
}

fn checkpoint_key(owner: &str, session: &str, scope: &CheckpointScope, run: &str) -> Vec<u8> {
    let mut key = meta_key(TAG_CHECKPOINT, &session_key(owner, session));
    match scope {
        CheckpointScope::Session => key.push(0),
        CheckpointScope::Run => {
            key.push(1);
            segment(&mut key, run.as_bytes());
        }
        CheckpointScope::Topic { topic_id } => {
            key.push(2);
            segment(&mut key, topic_id.as_bytes());
        }
    }
    key
}
