//! Bounded conversation references, frozen against the human turn's history
//! boundary. Reading a newer delivery never upgrades an older acceptance.
use super::context::{operation, put};
use super::*;
use crate::runtime::{context::UserTurnHandle, conversation::*};
use mmdb::context::WriteReceipt;
use serde::{Deserialize, Serialize};

const NS: &str = "runtime.work_dialogue_v1";
const MAX_REFERENCES: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PresentedWork {
    pub work_id: miumiu_core::WorkId,
    pub revision: u64,
    pub cycle_no: u64,
    pub spec_revision: u64,
    pub delivery: Option<u64>,
    pub attention: Option<AttentionVersion>,
}
impl PresentedWork {
    pub(super) fn from_view(view: &WorkView, attention: Option<AttentionVersion>) -> Self {
        Self {
            work_id: view.work_id,
            revision: view.revision,
            cycle_no: view.cycle_no,
            spec_revision: view.spec.revision,
            delivery: view.current_delivery,
            attention,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DialogueEntry {
    dialogue_revision: u64,
    original: mmdb::context::RecordPin,
    epoch: u64,
    presentation: WriteReceipt,
    reference: PresentedWork,
    association: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct DialogueBasis {
    #[serde(default)]
    pub source_options: Vec<super::source_scope::PresentedSourceOption>,
    pub associated: Vec<miumiu_core::WorkId>,
    pub presented: Vec<PresentedWork>,
}

impl super::intake::WorkIntake {
    pub(super) fn basis(&self, handle: &UserTurnHandle) -> WorkResult<DialogueBasis> {
        let state = &self.runtime.engine.store.state;
        let key = format!(
            "basis/{}",
            operation(
                &serde_json::to_string(&(handle.session_id(), handle.message_id()))
                    .expect("string tuple")
            )
        );
        if let Some(entry) = state.get(NS, &key).map_err(WorkError::Storage)? {
            return Ok(serde_json::from_value(entry.value)?);
        }
        let entries: Vec<DialogueEntry> = state
            .get(NS, session_key(handle.session_id()))
            .map_err(WorkError::Storage)?
            .map(|e| serde_json::from_value(e.value))
            .transpose()?
            .unwrap_or_default();
        let mut basis = DialogueBasis {
            source_options: self.source_basis(handle)?,
            ..Default::default()
        };
        let mut associated_original = None;
        for entry in entries {
            if entry.dialogue_revision != handle.dialogue_revision()
                || entry.epoch != handle.epoch()
                || entry.presentation.history_sequence.unwrap_or(u64::MAX)
                    > handle.presentation_boundary()
                || self
                    .runtime
                    .context
                    .validate(&entry.presentation.pin)
                    .is_err()
            {
                continue;
            }
            if entry.association {
                if associated_original.as_ref() != Some(&entry.original) {
                    basis.associated.clear();
                    associated_original = Some(entry.original.clone());
                }
                if !basis.associated.contains(&entry.reference.work_id) {
                    basis.associated.push(entry.reference.work_id);
                }
            }
            basis.presented.push(entry.reference);
        }
        state
            .apply(NS, vec![put(key, &basis, 0)?])
            .map_err(WorkError::Storage)?;
        Ok(basis)
    }

    pub(super) async fn present_query(
        &self,
        handle: &UserTurnHandle,
        identity: &str,
        view: &WorkView,
        text: String,
        attention: Option<AttentionVersion>,
    ) -> anyhow::Result<()> {
        #[derive(Serialize, Deserialize)]
        struct Saved {
            attention: Option<AttentionVersion>,
            view: WorkView,
            text: String,
            at_ms: u64,
            #[serde(default)]
            millisecond_timestamps: bool,
        }
        let state = &self.runtime.engine.store.state;
        let key = format!("query/{identity}");
        let saved = if let Some(entry) = state.get(NS, &key)? {
            serde_json::from_value::<Saved>(entry.value)?
        } else {
            let saved = Saved {
                attention,
                view: view.clone(),
                text,
                at_ms: super::engine::now_ms(),
                millisecond_timestamps: true,
            };
            state.apply(NS, vec![put(key, &saved, 0)?])?;
            saved
        };
        self.present_original(
            handle.session_id(),
            handle.original(),
            handle.epoch(),
            identity,
            &saved.view,
            saved.text,
            false,
            if saved.millisecond_timestamps {
                saved.at_ms
            } else {
                saved.at_ms / 1000
            },
            saved.attention,
        )
        .await
    }

    pub(super) async fn present(
        &self,
        handle: &UserTurnHandle,
        identity: &str,
        view: &WorkView,
        text: String,
        association: bool,
        at_ts: u64,
    ) -> anyhow::Result<()> {
        self.present_original(
            handle.session_id(),
            handle.original(),
            handle.epoch(),
            identity,
            view,
            text,
            association,
            at_ts,
            None,
        )
        .await
    }

    pub(super) async fn present_original(
        &self,
        session: &str,
        original: &mmdb::context::RecordPin,
        epoch: u64,
        identity: &str,
        view: &WorkView,
        text: String,
        association: bool,
        at_ts: u64,
        attention: Option<AttentionVersion>,
    ) -> anyhow::Result<()> {
        let reference = PresentedWork::from_view(view, attention);
        let mut turn =
            ConversationTurnRecord::new(session, identity, crate::runtime::run::RunKind::Task, "");
        turn.started_at_ts = at_ts;
        turn.completed_at_ts = Some(at_ts);
        turn.status = ConversationStatus::Completed;
        turn.items[0].started_at_ts = at_ts;
        turn.items[0].completed_at_ts = Some(at_ts);
        turn.items[0].content = ConversationItemContent::Notice {
            level: NoticeLevel::Info,
            text,
        };
        let source = self
            .context
            .present_receipt(&turn, vec![original.clone()])
            .await?;
        let state = &self.runtime.engine.store.state;
        let key = session_key(session);
        let old = state.get(NS, &key)?;
        let mut entries: Vec<DialogueEntry> = old
            .as_ref()
            .map(|e| serde_json::from_value(e.value.clone()))
            .transpose()?
            .unwrap_or_default();
        if !entries.iter().any(|e| e.presentation.pin == source.pin) {
            entries.push(DialogueEntry {
                dialogue_revision: self.context.dialogue_revision(session)?,
                original: original.clone(),
                epoch: epoch,
                presentation: source,
                reference,
                association,
            });
            if entries.len() > MAX_REFERENCES {
                entries.drain(..entries.len() - MAX_REFERENCES);
            }
            state.apply(NS, vec![put(key, &entries, old.map_or(0, |e| e.revision))?])?;
        }
        Ok(())
    }

    pub(super) fn validate_version(
        &self,
        handle: &UserTurnHandle,
        basis: &DialogueBasis,
        work: miumiu_core::WorkId,
        action: &super::intake::IntakeAction,
    ) -> WorkResult<()> {
        use super::intake::IntakeAction;
        match action {
            IntakeAction::Accept {
                cycle_no,
                spec_revision,
                delivery_version,
            } => {
                let presented = basis.presented.iter().any(|p| {
                    p.work_id == work
                        && p.cycle_no == *cycle_no
                        && p.spec_revision == *spec_revision
                        && p.delivery == Some(*delivery_version)
                });
                let exact = format!(
                    "{work} cycle={cycle_no} spec={spec_revision} delivery={delivery_version}"
                );
                if !presented && !handle.text().contains(&exact) {
                    return Err(WorkError::Invalid("acceptance needs a delivery presented before this message or its exact explicit reference"));
                }
            }
            IntakeAction::FollowUp {
                answer: Some(answer),
                ..
            } => {
                let presented = basis.presented.iter().any(|p| {
                    p.work_id == work
                        && p.attention.as_ref().is_some_and(|a| {
                            a.attention == answer.attention && a.revision == answer.revision
                        })
                });
                let exact = format!(
                    "{work} attention={} revision={}",
                    answer.attention, answer.revision
                );
                if !presented && !handle.text().contains(&exact) {
                    return Err(WorkError::Invalid("answer needs the question version presented before this message or its exact explicit reference"));
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn session_key(session: &str) -> String {
    format!("session/{}", operation(session))
}
