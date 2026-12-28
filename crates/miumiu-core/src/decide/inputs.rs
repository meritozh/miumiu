use super::*;

impl Submission {
    pub fn digest(&self, spec: &SessionSpec) -> Digest {
        let mut hasher = blake3::Hasher::new();
        serde_json::to_writer(
            &mut hasher,
            &(
                self.author,
                &self.parts,
                self.reply_to,
                self.self_contained,
                self.when_busy,
                self.budget,
                spec.epoch,
                spec.forked_from,
                &spec.agent,
                spec.mode_ceiling,
            ),
        )
        .expect("submission identity contains only typed JSON data");
        *hasher.finalize().as_bytes()
    }
}

impl Decision<'_> {
    pub(super) fn submit(&mut self, input: Submission) -> Result<(), Rejection> {
        let spec = &self.view.head.spec;
        let digest = input.digest(&self.view.effective_spec());
        if let Some(receipt) = self.view.receipts.get(&input.receipt) {
            if receipt.status == ReceiptStatus::Tombstone {
                return Err(Rejection::Gone);
            }
            if receipt.digest != digest {
                return Err(Rejection::Conflict);
            }
            self.change.replay = Some(*receipt);
            return Ok(());
        }
        if input.self_contained
            && (input.reply_to.is_some()
                || input.author != Author::Owner
                || !matches!(spec.agent, AgentRef::External { .. }))
        {
            return Err(Rejection::InvalidInput);
        }
        if input
            .parts
            .iter()
            .all(|p| matches!(p, Part::Text(t) if t.trim().is_empty()))
            || input
                .reply_to
                .is_some_and(|seq| seq < spec.visible_from || seq > self.view.state.seq)
        {
            return Err(Rejection::InvalidInput);
        }
        if self.view.active().is_none() && self.view.state.queue.is_empty() {
            return self.accept(input, digest);
        }
        if input.when_busy == WhenBusy::Reject {
            return Err(Rejection::Busy);
        }
        self.change.receipts.insert(
            input.receipt,
            Receipt {
                digest,
                status: ReceiptStatus::Pending,
            },
        );
        self.change.state.queue.push_back(input);
        Ok(())
    }

    pub(super) fn withdraw(&mut self, id: ReceiptId) -> Result<(), Rejection> {
        let queue = &mut self.change.state.queue;
        let index = queue
            .iter()
            .position(|s| s.receipt == id)
            .ok_or(Rejection::NotPending)?;
        queue.remove(index);
        let receipt = self.view.receipts.get(&id).ok_or(Rejection::NotPending)?;
        self.change.receipts.insert(
            id,
            Receipt {
                status: ReceiptStatus::Withdrawn,
                ..*receipt
            },
        );
        Ok(())
    }

    pub(super) fn consume(&mut self) -> Result<(), Rejection> {
        let index = if self.view.active().is_some() {
            self.ready()?;
            self.view
                .state
                .queue
                .iter()
                .position(|s| s.when_busy == WhenBusy::Steer)
                .ok_or(Rejection::NotPending)?
        } else {
            0
        };
        let input = self
            .change
            .state
            .queue
            .remove(index)
            .ok_or(Rejection::NotPending)?;
        let receipt = self
            .view
            .receipts
            .get(&input.receipt)
            .ok_or(Rejection::NotPending)?;
        if receipt.status != ReceiptStatus::Pending
            || input.digest(&self.view.effective_spec()) != receipt.digest
        {
            return Err(Rejection::Stale);
        }
        self.accept(input, receipt.digest)
    }

    fn accept(&mut self, input: Submission, digest: Digest) -> Result<(), Rejection> {
        if self.view.active().is_none() {
            let id = self
                .view
                .state
                .last_turn
                .checked_add(1)
                .ok_or(Rejection::Overflow)?;
            self.change.state.last_turn = id;
            self.change.turn = Some(TurnRecord {
                id,
                state: TurnState::Running,
                restarts: 0,
                budget: input.budget,
                claims: BTreeSet::new(),
                draft: String::new(),
                step: 0,
                generating: false,
                self_contained: input.self_contained,
                pending: VecDeque::new(),
            });
        }
        self.append(
            self.change.state.last_turn,
            Entry::Input {
                receipt: input.receipt,
                author: input.author,
                parts: input.parts,
            },
        )?;
        self.change.receipts.insert(
            input.receipt,
            Receipt {
                digest,
                status: ReceiptStatus::Accepted(self.change.state.seq),
            },
        );
        Ok(())
    }
}
