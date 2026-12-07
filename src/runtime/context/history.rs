//! Operational intent and native MMDB receipt form a recoverable two-root
//! protocol. Only the returned receipt may acknowledge a committed history
//! event. The host serializes history writers and chooses the replay schedule.
use mmdb::context::{ContextAccess, ContextError, HistoryInput, HistoryKind, WriteReceipt};
use mmdb::native_memory::{MemoryDatabase, OperationId};
use mmdb::{NamespacedStateMutation, StateMutation, StateStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub const NS_PENDING: &str = "context.pending_history";
#[derive(Clone, Serialize, Deserialize)]
pub struct HistoryIntent {
    pub era: mmdb::native_memory::EraId,
    pub access: ContextAccess,
    pub operation: OperationId,
    pub input: HistoryInput,
    pub payload: String,
}

pub struct CommittedHistory {
    operation: OperationId,
    receipt: WriteReceipt,
    changed_session: Option<String>,
}
impl HistoryIntent {
    pub fn stage(&self, state: &StateStore) -> anyhow::Result<()> {
        state.put(
            NS_PENDING,
            self.operation.to_string(),
            serde_json::to_value(self)?,
        )?;
        Ok(())
    }
    /// Idempotent both on first attempt and after lost acknowledgement. A
    /// definite rejection discards the operational intent; an uncertain commit
    /// stays pending until MMDB reconciles the same operation and digest.
    pub fn commit(
        self,
        db: &MemoryDatabase,
        state: &StateStore,
    ) -> anyhow::Result<CommittedHistory> {
        anyhow::ensure!(
            self.era == db.era_id(),
            "history intent belongs to a retired context era"
        );
        let changed_session = if self.input.kind == HistoryKind::Notice {
            let value: Value = serde_json::from_str(&self.payload)?;
            (value.get("session_clear").and_then(Value::as_bool) == Some(true)
                || value.get("disposition").is_some())
            .then(|| self.input.session.clone())
        } else {
            None
        };
        let operation = self.operation;
        let result = db
            .context(self.access)
            .and_then(|ctx| ctx.append_history(operation, self.input, self.payload.as_bytes()));
        match result {
            Ok(receipt) => Ok(CommittedHistory {
                operation,
                receipt,
                changed_session,
            }),
            Err(e) => {
                let e = anyhow::Error::from(e);
                if rejected_intent(&e) {
                    state.apply(
                        NS_PENDING,
                        vec![StateMutation::Delete {
                            key: operation.to_string().into_bytes(),
                            expected_revision: None,
                        }],
                    )?;
                }
                Err(e)
            }
        }
    }
}
impl CommittedHistory {
    pub fn acknowledge(self, state: &StateStore) -> anyhow::Result<WriteReceipt> {
        let mut writes = vec![NamespacedStateMutation::new(
            NS_PENDING,
            StateMutation::Delete {
                key: self.operation.to_string().into_bytes(),
                expected_revision: None,
            },
        )];
        if let Some(session) = self.changed_session {
            let sequence = self.receipt.history_sequence.unwrap_or(0);
            let prior = state.get("context.dialogue_revision", &session)?;
            if sequence > prior.as_ref().and_then(|e| e.value.as_u64()).unwrap_or(0) {
                writes.push(NamespacedStateMutation::new(
                    "context.dialogue_revision",
                    StateMutation::Put {
                        key: session.into_bytes(),
                        value: serde_json::json!(sequence),
                        expected_revision: Some(prior.map_or(0, |e| e.revision)),
                    },
                ));
            }
        }
        state.apply_namespaced(writes)?;
        Ok(self.receipt)
    }
}
pub fn rejected_intent(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ContextError>().is_some_and(|error| {
        matches!(
            error,
            ContextError::InvalidInput(_)
                | ContextError::AccessDenied
                | ContextError::Unavailable(_)
                | ContextError::NotFound(_)
                | ContextError::RevisionConflict { .. }
                | ContextError::IdempotencyConflict
                | ContextError::HistoryConflict { .. }
                | ContextError::BudgetExceeded
        )
    })
}
