//! Explicit public projections. Provider reasoning, signatures, policy keys
//! and private system/card references are never fields of a client view.
use crate::kernel::{self, memory, SessionSummary};
use miumiu_client as wire;
use miumiu_core::{
    decide::{ReceiptStatus, TurnState},
    entry as log,
    profiles::KNOWLEDGE_MEMORY,
    session::{AgentRef, HeadRecord, SessionId, SessionKind},
};

fn head(head: HeadRecord) -> wire::Head {
    let spec = head.spec;
    wire::Head {
        id: spec.id.0,
        parent: match spec.kind {
            SessionKind::Child { parent, .. } => Some(parent.0),
            _ => None,
        },
        project_id: spec.project,
        workspace_root: spec.cwd.to_string_lossy().into_owned(),
        agent: match spec.agent {
            AgentRef::Builtin { route } => route,
            AgentRef::External { profile } => profile,
        },
        route: crate::llm::router::binding(&spec.model).map(|binding| {
            use crate::llm::router::Binding;
            let (binding, model) = match binding {
                Binding::Default { model } => (wire::RouteBinding::Default, model),
                Binding::Pinned { model } => (wire::RouteBinding::Pinned, model),
            };
            wire::SessionRoute {
                binding,
                model: model.into(),
                reasoning_effort: spec.model.reasoning_effort,
            }
        }),
        ceiling: spec.mode_ceiling,
        memory: spec.features.contains_feature_id(KNOWLEDGE_MEMORY),
        forked_from: spec
            .forked_from
            .map(|(id, at)| wire::Fork { session: id.0, at }),
        epoch: spec.epoch,
        visible_from: spec.visible_from,
    }
}

pub(super) fn search(result: mmdb::SessionSearch) -> wire::SessionSearch {
    wire::SessionSearch {
        hits: result
            .hits
            .into_iter()
            .map(|hit| wire::SessionSearchHit {
                session_id: hit.root.0,
                title_match: hit.title,
                excerpt: hit.excerpt,
            })
            .collect(),
        truncated: result.truncated,
    }
}

pub(super) fn session(row: SessionSummary) -> wire::Session {
    wire::Session {
        head: head(row.head),
        root: row.root.0,
        title: row.title,
        mode: row.mode,
        through: row.through,
        last_turn: row.last_turn,
        state: row.state.map(|state| match state {
            TurnState::Running => wire::TurnState::Running,
            TurnState::Stopping => wire::TurnState::Stopping,
            TurnState::Ended(end) => wire::TurnState::Ended(outcome(end)),
        }),
        queued: row.pending.len(),
        pending: row.pending.into_iter().map(|id| id.0).collect(),
        last_activity_ms: row.last_activity_ms,
        expired_at_ms: row.expired_at_ms,
        recovery_blocked: row.recovery_blocked,
        agent_options: row.agent_options,
    }
}

fn outcome(value: log::Outcome) -> wire::Outcome {
    match value {
        log::Outcome::Completed => wire::Outcome::Completed,
        log::Outcome::Cancelled => wire::Outcome::Cancelled,
        log::Outcome::Interrupted => wire::Outcome::Interrupted,
        log::Outcome::Failed(msg) => wire::Outcome::Failed(msg),
        log::Outcome::Faulted(msg) => wire::Outcome::Faulted(msg),
    }
}
fn approval(request: log::ApprovalRequest) -> wire::ApprovalRequest {
    use miumiu_core::{
        entry::{ApprovalBody, ApprovalReason},
        permission::RequestKind,
    };
    wire::ApprovalRequest {
        kind: match request.kind {
            RequestKind::Command => wire::RequestKind::Command,
            RequestKind::FileChange => wire::RequestKind::FileChange,
            RequestKind::Permission => wire::RequestKind::Permission,
        },
        action: request.action,
        body: request.body.map(|body| match body {
            ApprovalBody::Command(text) => wire::ApprovalBody::Command(text),
            ApprovalBody::Input(text) => wire::ApprovalBody::Input(text),
        }),
        paths: request
            .paths
            .into_iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        reason: match request.reason {
            ApprovalReason::Policy => wire::ApprovalReason::Policy,
            ApprovalReason::Reapproval => wire::ApprovalReason::Reapproval,
            ApprovalReason::AgentRequest => wire::ApprovalReason::AgentRequest,
        },
    }
}

fn ask(value: log::Ask) -> wire::Ask {
    match value {
        log::Ask::Approval {
            call,
            description,
            request,
            subject,
        } => wire::Ask::Approval {
            call: call.0,
            description,
            request: request.map(approval),
            session_grant: subject.is_some(),
        },
        log::Ask::Question { text } => wire::Ask::Question { text },
        log::Ask::ConfirmEffect { call, claim } => wire::Ask::ConfirmEffect {
            call: call.0,
            claim: match claim {
                log::ResourceClaim::Workspace(path) => path.to_string_lossy().into_owned(),
                log::ResourceClaim::External(target) => target,
                log::ResourceClaim::Unknown => "unknown".into(),
            },
        },
    }
}

fn verdict(value: log::Answer) -> wire::Verdict {
    use wire::{Answer, Verdict};
    Verdict::Answer(match value {
        log::Answer::Accept => Answer::Accept,
        log::Answer::AcceptForSession => Answer::AcceptForSession,
        log::Answer::Decline => Answer::Decline,
        log::Answer::DeclineWithReason(reason) => Answer::DeclineWithReason(reason),
        log::Answer::Cancel => Answer::Cancel,
        log::Answer::Text(text) => Answer::Text(text),
        log::Answer::Interrupted => return Verdict::Interrupted,
        log::Answer::Resolved {
            evidence,
            resolution,
        } => {
            return Verdict::Resolved {
                evidence,
                resolution: match resolution {
                    log::Resolution::Applied => wire::Resolution::Applied,
                    log::Resolution::Absent => wire::Resolution::Absent,
                    log::Resolution::AbandonedWithRisk => wire::Resolution::AbandonedWithRisk,
                },
            }
        }
    })
}

fn part(value: log::Part) -> wire::Part {
    match value {
        log::Part::Text(text) => wire::Part::Text { text },
        log::Part::Media { mime, blob } => wire::Part::Media {
            mime,
            blob: hex::encode(blob.0),
        },
    }
}

fn model_item(value: log::ModelItem) -> wire::ModelItem {
    match value {
        log::ModelItem::Text(text) => wire::ModelItem::Text { text },
        log::ModelItem::Reasoning { summary, .. } => wire::ModelItem::Reasoning { summary },
        log::ModelItem::ToolCall {
            call,
            name,
            arguments,
            ..
        } => wire::ModelItem::ToolCall {
            call: call.0,
            name,
            arguments,
        },
    }
}

fn usage(u: log::Usage) -> wire::Usage {
    wire::Usage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        total_tokens: u.total_tokens,
        cached_input_tokens: u.cached_input_tokens,
        cache_write_tokens: u.cache_write_tokens,
        reasoning_tokens: u.reasoning_tokens,
    }
}

fn external(value: log::ExternalUpdate) -> wire::ExternalUpdate {
    use wire::ExternalUpdate as Update;
    match value {
        log::ExternalUpdate::Accepted { .. } => Update::Accepted,
        log::ExternalUpdate::ConfigOptions { options } => Update::ConfigOptions { options },
        log::ExternalUpdate::Activity {
            title,
            status,
            locations,
            ..
        } => Update::Activity {
            title,
            status,
            locations: locations
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        },
        log::ExternalUpdate::ContextUsage { used, size } => Update::ContextUsage { used, size },
        log::ExternalUpdate::Usage(u) => Update::Usage(usage(u)),
        log::ExternalUpdate::Decided {
            description,
            allowed,
            ..
        } => Update::Decided {
            description,
            allowed,
        },
        log::ExternalUpdate::Requested { .. } => Update::Requested,
        log::ExternalUpdate::Widened { reason } => Update::Widened { reason },
    }
}

fn context(kind: log::ContextKind) -> wire::ContextKind {
    match kind {
        log::ContextKind::Time => wire::ContextKind::Time,
        log::ContextKind::ModeChanged => wire::ContextKind::ModeChanged,
        log::ContextKind::WorkspaceChanged => wire::ContextKind::WorkspaceChanged,
        log::ContextKind::MemoryDelta => wire::ContextKind::MemoryDelta,
        log::ContextKind::Recall => wire::ContextKind::Recall,
        log::ContextKind::BudgetNotice => wire::ContextKind::BudgetNotice,
    }
}

fn entry(row: log::Record) -> wire::Entry {
    use log::{Entry, ToolResult};
    use wire::{Content, ToolStatus};
    let content = match row.entry {
        Entry::WithdrawnOnRestart { receipt } => Content::WithdrawnOnRestart {
            receipt_id: receipt.0,
        },
        Entry::Input {
            receipt,
            author,
            parts,
        } => Content::Input {
            receipt_id: receipt.0,
            author: match author {
                log::Author::Owner => wire::Author::Owner,
                log::Author::Quote => wire::Author::Quote,
                log::Author::ChildBrief => wire::Author::ChildBrief,
            },
            parts: parts.into_iter().map(part).collect(),
        },
        Entry::Context { kind, text } => Content::Context {
            category: context(kind),
            text,
        },
        Entry::Model {
            step,
            items,
            usage: u,
            ..
        } => Content::Model {
            step,
            items: items.into_iter().map(model_item).collect(),
            usage: usage(u),
        },
        Entry::Intent(intent) => Content::Intent {
            call: intent.call.0,
            attempt: intent.attempt,
            tool: intent.policy.tool,
            target: intent.policy.target,
        },
        Entry::ExternalPrompt {
            call,
            package,
            through,
            ..
        } => Content::ExternalPrompt {
            call: call.0,
            package: hex::encode(package.0),
            through,
        },
        Entry::External { call, update } => Content::External {
            call: call.0,
            update: external(update),
        },
        Entry::Outcome {
            call,
            attempt,
            result,
        } => {
            let (status, blob) = match &result {
                ToolResult::Ok(output) => (ToolStatus::Ok, output.blob()),
                ToolResult::Err(output) => (ToolStatus::Error, output.blob()),
                ToolResult::Interrupted => (ToolStatus::Interrupted, None),
                ToolResult::EffectUnknown => (ToolStatus::EffectUnknown, None),
            };
            Content::Outcome {
                call: call.0,
                attempt,
                status,
                text: result.text().to_owned(),
                blob: blob.map(|b| hex::encode(b.0)),
            }
        }
        Entry::Gate { gate, ask: a } => Content::Gate {
            gate: gate.0,
            ask: ask(a),
        },
        Entry::Verdict { gate, answer, by } => Content::Verdict {
            gate: gate.0,
            verdict: verdict(answer),
            by_owner: by == log::Actor::Owner,
        },
        Entry::Child {
            call,
            session,
            brief,
        } => Content::Child {
            call: call.0,
            session: session.0,
            brief: hex::encode(brief.0),
        },
        Entry::ChildEnd {
            call,
            outcome: end,
            summary,
            artifacts,
        } => Content::ChildEnd {
            call: call.0,
            outcome: outcome(end),
            summary,
            artifacts: artifacts.into_iter().map(|b| hex::encode(b.0)).collect(),
        },
        Entry::Compaction {
            epoch,
            summary,
            first_kept,
            ..
        } => Content::Compaction {
            epoch,
            summary,
            first_kept,
        },
        Entry::TurnEnd {
            outcome: end,
            usage: u,
        } => Content::TurnEnd {
            outcome: outcome(end),
            usage: usage(u),
        },
    };
    wire::Entry {
        seq: row.seq,
        turn: row.turn,
        at_ms: row.at_ms,
        content,
    }
}
pub(super) fn watch((page, draft): (kernel::Page, Option<kernel::Draft>)) -> wire::SessionFrame {
    wire::Frame {
        era: page.era.to_string(),
        cursor: page.through,
        previous: page.previous,
        data: wire::SessionUpdate {
            head: page.head.map(head),
            entries: page.records.into_iter().map(entry).collect(),
            draft: draft.map(|d| wire::Draft {
                turn: d.turn,
                text: d.text,
            }),
        },
    }
}

pub(super) fn inbox(page: kernel::InboxPage, settings: u64) -> wire::InboxFrame {
    let h = page.hints;
    let gates = page
        .gates
        .into_iter()
        .map(|(id, row)| wire::Gate {
            id: id.0,
            root: row.root.0,
            session: row.session.0,
            turn: row.gate.turn,
            revision: row.gate.revision,
            ask: ask(row.gate.ask),
            closed: row.gate.answer.is_some(),
        })
        .collect();
    wire::Frame {
        era: page.era.to_string(),
        cursor: page.cursor.0,
        previous: page.previous.map(|c| c.0),
        data: wire::InboxUpdate {
            gates,
            hints: wire::Hints {
                sessions: h.sessions.0,
                projects: h.projects.0,
                memory: h.memory.0,
                ui: h.ui.0,
                settings,
            },
        },
    }
}

pub(super) fn memory(m: memory::Memory) -> wire::Memory {
    wire::Memory {
        id: m.id,
        class: m.class,
        tier: m.tier,
        scope: m.scope,
        text: m.text,
        revision: m.revision,
        merges: m.merges.iter().map(|b| b.id).collect(),
        forgotten: m.forgotten,
        revised_at_ms: m.revised_at_ms,
        sources: m
            .sources
            .into_iter()
            .map(|s| wire::Source {
                session: s.session.0,
                seq: s.seq,
            })
            .collect(),
    }
}

pub(super) fn memory_detail(detail: memory::MemoryDetail) -> wire::MemoryDetail {
    let evidence = detail
        .sources
        .into_iter()
        .map(|s| match s {
            memory::SourceContent::Available(row) => wire::Evidence::Available(entry(row)),
            memory::SourceContent::Expired { at_ms } => wire::Evidence::Expired(at_ms),
        })
        .collect();
    wire::MemoryDetail {
        memory: memory(detail.memory),
        merged: detail
            .merged
            .into_iter()
            .map(|(member, current)| wire::MergedMemory {
                memory: memory(member),
                current,
            })
            .collect(),
        evidence,
    }
}

pub(super) fn history(page: kernel::HistoryPage) -> wire::History {
    wire::History {
        entries: page.records.into_iter().map(entry).collect(),
        before: page.before,
    }
}

pub(super) fn receipt(status: ReceiptStatus) -> wire::Receipt {
    match status {
        ReceiptStatus::Accepted(seq) => wire::Receipt::Accepted { seq },
        ReceiptStatus::Pending => wire::Receipt::Pending,
        ReceiptStatus::Withdrawn => wire::Receipt::Withdrawn,
        ReceiptStatus::Tombstone => wire::Receipt::Tombstone,
    }
}

pub(super) fn purge(row: kernel::PurgeReport) -> wire::Purge {
    let ids = |ids: Vec<SessionId>| ids.into_iter().map(|s| s.0).collect();
    wire::Purge {
        root: row.root.0,
        sessions: ids(row.sessions),
        forks: ids(row.forks),
        memories: row.memories,
        blocked: ids(row.blocked),
        digest: hex::encode(row.digest.0),
        visibility_epoch: row.visibility_epoch.0,
        purged: row.purged,
    }
}
