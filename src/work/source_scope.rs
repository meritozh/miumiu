//! Source scope must be named by the human, or selected from a prior durable
//! clarification. This validates reference provenance, not natural-language intent.
use super::{
    context::{operation, put},
    dialogue::DialogueBasis,
    intake::WorkIntake,
    runtime::IntakeRequest,
    *,
};
use crate::runtime::{context::UserTurnHandle, conversation::*};
use mmdb::context::{RecordPin, WriteReceipt};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const NS: &str = "runtime.work_source_clarification_v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceOption {
    pub label: String,
    #[serde(default)]
    pub directories: Vec<PathBuf>,
    #[serde(default)]
    pub web_origins: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PresentedSourceOption {
    pub id: String,
    pub question: String,
    pub option: SourceOption,
    pub presentation: RecordPin,
    pub original: RecordPin,
}
#[derive(Serialize, Deserialize)]
struct Clarification {
    version: u32,
    dialogue_revision: u64,
    epoch: u64,
    original: RecordPin,
    question: String,
    options: Vec<SourceOption>,
    presentation: WriteReceipt,
}

impl WorkIntake {
    pub(super) async fn clarify_sources(
        &self,
        handle: &UserTurnHandle,
        question: String,
        mut options: Vec<SourceOption>,
    ) -> anyhow::Result<Vec<PresentedSourceOption>> {
        let _gate = self.gate.lock().await;
        handle.validate(handle.scope(), Some(handle.run())).await?;
        anyhow::ensure!(
            !question.trim().is_empty()
                && question.len() <= 4096
                && !options.is_empty()
                && options.len() <= 8,
            "provide one bounded question and 1..=8 source choices"
        );
        anyhow::ensure!(
            serde_json::to_vec(&options)?.len() <= MAX_COMMAND_BYTES,
            "source choices exceed the bounded command size"
        );
        for option in &mut options {
            anyhow::ensure!(
                !option.label.trim().is_empty()
                    && option.label.len() <= 512
                    && option.directories.len() + option.web_origins.len() <= 32
                    && !(option.directories.is_empty() && option.web_origins.is_empty()),
                "each choice needs a label and bounded source scope"
            );
            for path in &mut option.directories {
                anyhow::ensure!(
                    handle
                        .features()
                        .contains_feature_id(crate::features::WORKSPACE_READ),
                    "directory reading is unavailable"
                );
                *path = self.runtime.sandbox().jail(
                    path.to_str()
                        .ok_or_else(|| anyhow::anyhow!("directory is not UTF-8"))?,
                )?;
                anyhow::ensure!(path.is_dir(), "source directory does not exist");
            }
            for origin in &mut option.web_origins {
                anyhow::ensure!(
                    handle
                        .features()
                        .contains_feature_id(crate::features::NETWORK_WEB),
                    "web reading is unavailable"
                );
                *origin = super::intake::source_origin(origin)?;
            }
            option.directories.sort();
            option.directories.dedup();
            option.web_origins.sort();
            option.web_origins.dedup();
        }
        let key = format!(
            "input/{}",
            operation(&serde_json::to_string(&(
                handle.session_id(),
                handle.message_id()
            ))?)
        );
        let state = &self.runtime.engine.store.state;
        if let Some(old) = state.get(NS, &key)? {
            let saved: Clarification = serde_json::from_value(old.value)?;
            anyhow::ensure!(
                saved.version == 1 && saved.question == question && saved.options == options,
                "this message already presented different source choices"
            );
            return Ok(source_options(&key, &saved));
        }
        let mut text = format!("资料范围待确认，尚未受理工作。\n{question}");
        for (index, option) in options.iter().enumerate() {
            let mut sources = option
                .directories
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>();
            sources.extend(option.web_origins.iter().cloned());
            text.push_str(&format!(
                "\n{}. {}：{}",
                index + 1,
                option.label,
                sources.join("、")
            ));
        }
        let identity = format!("work-source-clarification-{}", operation(&key));
        let mut turn = ConversationTurnRecord::new(
            handle.session_id(),
            &identity,
            crate::runtime::run::RunKind::Task,
            "",
        );
        turn.completed_at_ts = Some(turn.started_at_ts);
        turn.status = ConversationStatus::Completed;
        turn.items[0].completed_at_ts = Some(turn.started_at_ts);
        turn.items[0].content = ConversationItemContent::Notice {
            level: NoticeLevel::Info,
            text,
        };
        let presentation = self
            .context
            .present_receipt(&turn, vec![handle.original().clone()])
            .await?;
        let saved = Clarification {
            version: 1,
            dialogue_revision: handle.dialogue_revision(),
            epoch: handle.epoch(),
            original: handle.original().clone(),
            question,
            options,
            presentation,
        };
        let index_key = format!("session/{}", operation(handle.session_id()));
        let prior = state.get(NS, &index_key)?;
        let mut index: Vec<String> = prior
            .as_ref()
            .map(|e| serde_json::from_value(e.value.clone()))
            .transpose()?
            .unwrap_or_default();
        index.retain(|id| id != &key);
        index.push(key.clone());
        if index.len() > 16 {
            index.drain(..index.len() - 16);
        }
        state.apply(
            NS,
            vec![
                put(key.clone(), &saved, 0)?,
                put(index_key, &index, prior.map_or(0, |e| e.revision))?,
            ],
        )?;
        Ok(source_options(&key, &saved))
    }

    pub(super) fn source_basis(
        &self,
        handle: &UserTurnHandle,
    ) -> WorkResult<Vec<PresentedSourceOption>> {
        let state = &self.runtime.engine.store.state;
        let index: Vec<String> = state
            .get(NS, format!("session/{}", operation(handle.session_id())))
            .map_err(WorkError::Storage)?
            .map(|e| serde_json::from_value(e.value))
            .transpose()?
            .unwrap_or_default();
        for key in index.into_iter().rev() {
            let Some(entry) = state.get(NS, &key).map_err(WorkError::Storage)? else {
                continue;
            };
            let saved: Clarification = serde_json::from_value(entry.value)?;
            if saved.version != 1 {
                return Err(WorkError::Invalid(
                    "unsupported source clarification version",
                ));
            }
            if saved.dialogue_revision == handle.dialogue_revision()
                && saved.epoch == handle.epoch()
                && saved.presentation.history_sequence.unwrap_or(u64::MAX)
                    <= handle.presentation_boundary()
                && self
                    .runtime
                    .context
                    .validate(&saved.presentation.pin)
                    .is_ok()
                && self.runtime.context.validate(&saved.original).is_ok()
            {
                return Ok(source_options(&key, &saved));
            }
        }
        Ok(vec![])
    }

    pub(super) fn source_authority(
        &self,
        handle: &UserTurnHandle,
        basis: &DialogueBasis,
        choice: Option<&str>,
        request: &IntakeRequest,
    ) -> WorkResult<Vec<RecordPin>> {
        let (mut directories, mut origins) = match request {
            IntakeRequest::Create(v) => (v.spec.directories.clone(), v.spec.web_origins.clone()),
            IntakeRequest::Command(id, v) => {
                match &v.action {
                    WorkUserAction::FollowUp {
                        amendment: Some(patch),
                        ..
                    } => {
                        let spec = self
                            .runtime
                            .engine
                            .store
                            .spec(*id, patch.base_spec_revision)?;
                        (patch.add_directories.iter().filter(|p|!spec.definition.mandate.resources.iter().any(|r|matches!(r,WorkResource::Directory {path,..} if path==*p))).cloned().collect(),
                     patch.add_web_origins.iter().filter(|o|!spec.definition.mandate.resources.iter().any(|r|matches!(r,WorkResource::WebOrigin {origin} if origin==*o))).cloned().collect())
                    }
                    _ => return Ok(vec![]),
                }
            }
        };
        let explicit = explicit_origins(handle.text());
        directories.retain(|p| !path_named(handle.text(), p));
        origins.retain(|o| !explicit.contains(o));
        if directories.is_empty() && origins.is_empty() {
            return Ok(vec![]);
        }
        if let Some(id) = choice {
            if let Some(p) = basis.source_options.iter().find(|p| p.id == id) {
                self.runtime.context.validate(&p.original)?;
                self.runtime.context.validate(&p.presentation)?;
                if directories.iter().all(|d| p.option.directories.contains(d))
                    && origins.iter().all(|o| p.option.web_origins.contains(o))
                {
                    return Ok(vec![p.presentation.clone()]);
                }
            }
        }
        Err(WorkError::Invalid("new source scope was not named in this human input or selected from previously presented source choices; ask with work_query clarify_sources, then wait for a new human message; never invent directories or origins to repair this error"))
    }
}
fn source_options(key: &str, saved: &Clarification) -> Vec<PresentedSourceOption> {
    saved
        .options
        .iter()
        .enumerate()
        .map(|(i, option)| PresentedSourceOption {
            id: format!("{}:{}", operation(key), i + 1),
            question: saved.question.clone(),
            option: option.clone(),
            presentation: saved.presentation.pin.clone(),
            original: saved.original.clone(),
        })
        .collect()
}
fn explicit_origins(text: &str) -> std::collections::BTreeSet<String> {
    // URI spelling proves where the scope came from, not that quoted text is an instruction.
    text.match_indices("http")
        .filter_map(|(offset, _)| {
            let tail = &text[offset..];
            if !(tail.starts_with("https://") || tail.starts_with("http://")) {
                return None;
            }
            let end = tail
                .find(|c: char| c.is_whitespace() || "<>\"'`，。；、（）[]{}".contains(c))
                .unwrap_or(tail.len());
            super::intake::source_origin(tail[..end].trim_end_matches(['.', ',', ';', ')', ']']))
                .ok()
        })
        .collect()
}

fn path_named(text: &str, path: &std::path::Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    let delimiter = |c: char| c.is_whitespace() || "`\"'()[]{}，。；：,;:".contains(c);
    text.match_indices(path).any(|(i, _)| {
        text[..i].chars().next_back().is_none_or(delimiter)
            && text[i + path.len()..].chars().next().is_none_or(delimiter)
    })
}
