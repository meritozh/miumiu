//! A model attempt owns one frozen request and one observed outcome. Inbox
//! claim mutations become durable in the intent batch before provider I/O.
use super::*;

impl AttemptLedger {
    pub(crate) fn model_intent(
        &self,
        key: &AttemptKey,
        id: &str,
        binding: Value,
        claims: Vec<NamespacedStateMutation>,
    ) -> Result<()> {
        bounded_id(id)?;
        digest(&binding)?;
        ensure!(
            claims
                .iter()
                .all(|m| m.namespace() == "runtime.harness_inbox_v1"),
            "invalid model intent participant"
        );
        let name = format!("model/{}/{}", hash(&key.attempt_id), hash(id));
        self.transaction(&key.run_id, None, |tx| {
            ensure!(
                tx.current(key)?.phase == AttemptPhase::Running
                    && tx.current(key)?.pending_actions.is_empty(),
                "model admission closed"
            );
            ensure!(
                self.state.get(NS, &name)?.is_none(),
                "model request already dispatched"
            );
            if let Some(binding) = tx.current(key)?.work {
                tx.writes.push(crate::work::harness_dispatch_guard(
                    &self.state,
                    binding,
                    &key.run_id,
                )?);
            }
            let scope = tx.current(key)?.scope.clone();
            super::child::guard(tx, &scope)?;
            tx.writes.extend(claims.iter().cloned());
            let event = tx.event(Some(key), "model_request_intent", Some(id), binding.clone())?;
            tx.writes.push(put(name.clone(), &event.cursor, 0)?);
            Ok(())
        })
    }
}
