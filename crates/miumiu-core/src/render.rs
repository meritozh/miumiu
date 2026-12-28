//! Project a committed, ordered window into a provider-independent request.
//! No step edits a previous message. Providers place their own breakpoints.
use crate::{alignment::MemoryDelta, entry::*, session::*};
use serde::Serialize;

pub type Window<'a> = &'a [Record];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RequestPlan {
    pub system: String,
    pub tools: Vec<ToolDefinition>,
    pub cache_scope: Digest,
    pub messages: Vec<Message>,
    /// End marker for the stable history. A steer within this turn does
    /// not move it. Keep this after the append-only part on serialization.
    pub history_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Message {
    Input {
        author: Author,
        parts: Vec<Part>,
    },
    Context {
        kind: ContextKind,
        text: String,
    },
    Assistant {
        id: Option<String>,
        items: Vec<ModelItem>,
    },
    Tool {
        call: CallId,
        text: String,
        is_error: bool,
    },
    Answer(String),
    Summary {
        text: String,
        provider_item: Option<BlobRef>,
    },
}

pub fn render(head: &SessionHead, window: Window<'_>) -> RequestPlan {
    let spec = head.spec();
    let visible = &window[window.partition_point(|r| r.seq < spec.visible_from)..];
    let (messages, history_len) = project(visible, spec);
    let features = &spec.features;
    let mut scope = blake3::Hasher::new();
    serde_json::to_writer(
        &mut scope,
        &(
            spec.epoch,
            spec.session_root,
            &features.profile_id,
            features.profile_revision,
            &features.digest,
        ),
    )
    .expect("cache scope contains only numbers, UUIDs and strings");
    RequestPlan {
        system: head.system(),
        tools: head.tools().to_vec(),
        cache_scope: *scope.finalize().as_bytes(),
        messages,
        history_len,
    }
}

/// A maintenance response may race an append, another summary or revocation.
/// Validate against the same snapshot that will receive the new entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compaction {
    pub epoch: HeadEpoch,
    pub through: Seq,
    pub first_kept: Seq,
    pub summary: String,
    pub provider_item: Option<BlobRef>,
}

impl Compaction {
    pub fn checked(self, spec: &SessionSpec, window: Window<'_>) -> Option<Entry> {
        if spec.epoch != self.epoch
            || window.last()?.seq != self.through
            || self.first_kept <= spec.visible_from
            || (self.summary.trim().is_empty() && self.provider_item.is_none())
        {
            return None;
        }
        let visible = &window[window.partition_point(|r| r.seq < spec.visible_from)..];
        let cut = visible.partition_point(|r| r.seq < self.first_kept);
        let first = visible.get(cut)?;
        if first.seq != self.first_kept
            || !matches!(first.entry, Entry::Input { .. })
            || cut == 0
            || visible[cut - 1].turn == first.turn
        {
            return None;
        }
        // Never resurrect a range hidden by a previous compaction.
        if checkpoint(visible, spec.epoch)
            .is_some_and(|(_, first_kept, _)| first_kept >= self.first_kept)
        {
            return None;
        }
        let (before, _) = project(visible, spec);
        let mut after = vec![Message::Summary {
            text: self.summary.clone(),
            provider_item: self.provider_item,
        }];
        after.extend(projected(&visible[cut..], spec).map(|(_, message)| message));
        if serde_json::to_vec(&after).ok()?.len() >= serde_json::to_vec(&before).ok()?.len() {
            return None;
        }
        Some(Entry::Compaction {
            epoch: self.epoch,
            summary: self.summary,
            first_kept: self.first_kept,
            provider_item: self.provider_item,
        })
    }
}

fn checkpoint(window: Window<'_>, current: HeadEpoch) -> Option<(&str, Seq, Option<BlobRef>)> {
    window.iter().rev().find_map(|r| match &r.entry {
        Entry::Compaction {
            epoch,
            summary,
            first_kept,
            provider_item,
        } if *epoch == current => Some((summary.as_str(), *first_kept, *provider_item)),
        _ => None,
    })
}

fn project(window: Window<'_>, spec: &SessionSpec) -> (Vec<Message>, usize) {
    let mut messages = Vec::new();
    let mut retained = window;
    if let Some((summary, first_kept, provider_item)) = checkpoint(window, spec.epoch) {
        messages.push(Message::Summary {
            text: summary.to_owned(),
            provider_item,
        });
        retained = &window[window.partition_point(|r| r.seq < first_kept)..];
    }

    let mut history_len = messages.len();
    let mut turn = None;
    for (number, message) in projected(retained, spec) {
        if turn != Some(number) {
            history_len = messages.len();
            turn = Some(number);
        }
        messages.push(message);
    }
    (messages, history_len)
}

/// A copied tool call and its result are one disclosure. Omit the pair
/// together so the provider never sees a dangling call or an orphan result.
/// Only a closed fork prefix can contain out-of-scope memory intents.
fn projected<'a>(
    window: Window<'a>,
    spec: &'a SessionSpec,
) -> impl Iterator<Item = (Turn, Message)> + 'a {
    let hidden = window
        .iter()
        .take_while(|record| !spec.disclose_memory || record.seq < spec.memory_visible_from)
        .filter_map(|record| match &record.entry {
            Entry::Intent(intent) if intent.policy.execution == Execution::Memory => {
                Some(intent.call)
            }
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>();
    window.iter().filter_map(move |record| {
        let disclose = spec.disclose_memory && record.seq >= spec.memory_visible_from;
        let mut item = message(&record.entry, disclose)?;
        match &mut item {
            Message::Tool { call, .. } if hidden.contains(call) => return None,
            Message::Assistant { items, .. } if !hidden.is_empty() => {
                items.retain(|item| !matches!(item, ModelItem::ToolCall { call, .. } if hidden.contains(call)));
                if items.is_empty() {
                    return None;
                }
            }
            _ => {}
        }
        Some((record.turn, item))
    })
}

fn message(entry: &Entry, disclose_memory: bool) -> Option<Message> {
    Some(match entry {
        Entry::Input { author, parts, .. } => Message::Input {
            author: *author,
            parts: parts.clone(),
        },
        Entry::Context {
            kind: ContextKind::MemoryDelta,
            text,
        } => {
            if !disclose_memory {
                return None;
            }
            Message::Context {
                kind: ContextKind::MemoryDelta,
                text: MemoryDelta::decode(text).ok()?.text(),
            }
        }
        Entry::Context { kind, text } => Message::Context {
            kind: *kind,
            text: text.clone(),
        },
        Entry::Model { id, items, .. } => Message::Assistant {
            id: id.clone(),
            items: items.clone(),
        },
        Entry::Outcome { call, result, .. } => Message::Tool {
            call: *call,
            text: result.text().into(),
            is_error: !matches!(result, ToolResult::Ok(_)),
        },
        Entry::ChildEnd {
            call,
            outcome,
            summary,
            ..
        } => Message::Tool {
            call: *call,
            text: summary.clone(),
            is_error: *outcome != Outcome::Completed,
        },
        Entry::Verdict {
            answer: Answer::Text(text),
            ..
        } => Message::Answer(text.clone()),
        Entry::Intent(_)
        | Entry::ExternalPrompt { .. }
        | Entry::External { .. }
        | Entry::Child { .. }
        | Entry::WithdrawnOnRestart { .. }
        | Entry::Gate { .. }
        | Entry::Verdict { .. }
        | Entry::TurnEnd { .. }
        | Entry::Compaction { .. } => return None,
    })
}

#[cfg(test)]
mod tests;
