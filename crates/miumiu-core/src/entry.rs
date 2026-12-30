//! Immutable session facts. Only model-visible content is projected by render.
use crate::{permission::RequestKind, session::*, EffectClass};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Author {
    Owner,
    Quote,
    ChildBrief,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Part {
    Text(String),
    /// Only content-addressed, already normalized media can enter the log.
    Media {
        mime: String,
        blob: BlobRef,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextKind {
    Time,
    ModeChanged,
    WorkspaceChanged,
    MemoryDelta,
    Recall,
    BudgetNotice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReasoningKind {
    AnthropicThinking,
    AnthropicRedacted,
    OpenAiResponses,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelItem {
    Text(String),
    Reasoning {
        kind: Option<ReasoningKind>,
        id: Option<String>,
        summary: Vec<String>,
        text: Option<String>,
        signature: Option<String>,
        encrypted: Option<String>,
    },
    ToolCall {
        /// Local ID; the two provider identifiers must replay verbatim.
        call: CallId,
        id: String,
        call_id: Option<String>,
        name: String,
        arguments: Value,
    },
}

/// None is unreported, including across a crash. Cache reads are already
/// included in the provider's total and are never charged a second time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Completed,
    Failed(String),
    Cancelled,
    Interrupted,
    Faulted(String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ResourceClaim {
    Workspace(std::path::PathBuf),
    External(String),
    Unknown,
}

impl ResourceClaim {
    /// Workspace paths have already been resolved by the host. External
    /// targets are canonical resource keys, not path prefixes.
    pub fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unknown, _) | (_, Self::Unknown) => true,
            (Self::Workspace(a), Self::Workspace(b)) => a.starts_with(b) || b.starts_with(a),
            (Self::External(a), Self::External(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Execution {
    Builtin,
    Memory,
    Shell,
    Mcp,
    AcpReadOnly,
    AcpWritable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPolicy {
    pub execution: Execution,
    pub tool: String,
    pub args_digest: Digest,
    pub target: String,
    pub revision: String,
    /// Identity of the authorization boundary, including the effective mode.
    pub boundary: Digest,
    pub permitted: bool,
    /// An active deduplication contract for this target and the persisted
    /// key. None if expired, revoked or unverified.
    pub receiver_guarantee: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub call: CallId,
    pub attempt: AttemptNo,
    pub effect: EffectClass,
    pub key: Option<EffectKey>,
    pub claim: Option<ResourceClaim>,
    /// Pins the tool, body, target, implementation and authority at dispatch.
    pub policy: ToolPolicy,
}

pub const BLOB_THRESHOLD: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    text: String,
    blob: Option<BlobRef>,
}

impl ToolOutput {
    /// Return the full bytes separately for the *same* commit. Both successes
    /// and errors use this path. Never cut through a UTF-8 character.
    pub fn capture(text: String) -> (Self, Option<Vec<u8>>) {
        if text.len() < BLOB_THRESHOLD {
            return (Self { text, blob: None }, None);
        }
        const EDGE: usize = BLOB_THRESHOLD / 4;
        let blob = BlobRef::of(text.as_bytes());
        let head = &text[..text.floor_char_boundary(EDGE)];
        let tail = &text[text.ceil_char_boundary(text.len() - EDGE)..];
        let handle = blake3::Hash::from(blob.0);
        let preview = format!("{head}\n… [blob:{handle}, {} bytes] …\n{tail}", text.len());
        (
            Self {
                text: preview,
                blob: Some(blob),
            },
            Some(text.into_bytes()),
        )
    }

    pub fn text(&self) -> &str {
        &self.text
    }
    pub fn blob(&self) -> Option<BlobRef> {
        self.blob
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolResult {
    Ok(ToolOutput),
    Err(ToolOutput),
    Interrupted,
    EffectUnknown,
}

impl ToolResult {
    pub fn text(&self) -> &str {
        match self {
            Self::Ok(output) | Self::Err(output) => output.text(),
            Self::Interrupted => "Interrupted.",
            Self::EffectUnknown => "Effect unknown. Do not retry. Wait for the Owner to verify.",
        }
    }
}

pub const MAX_APPROVAL_BODY_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalBody {
    Command(String),
    Input(String),
}

impl ApprovalBody {
    pub fn command(text: impl Into<String>) -> Self {
        Self::Command(Self::bounded(text.into()))
    }

    pub fn input(text: impl Into<String>) -> Self {
        Self::Input(Self::bounded(text.into()))
    }

    fn bounded(text: String) -> String {
        if text.len() <= MAX_APPROVAL_BODY_BYTES {
            return text;
        }
        const EDGE: usize = MAX_APPROVAL_BODY_BYTES / 2 - 48;
        let head = &text[..text.floor_char_boundary(EDGE)];
        let tail = &text[text.ceil_char_boundary(text.len() - EDGE)..];
        let omitted = text.len().saturating_sub(head.len() + tail.len());
        format!("{head}\n… [truncated {omitted} bytes] …\n{tail}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalReason {
    Policy,
    Reapproval,
    AgentRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub kind: RequestKind,
    pub action: String,
    pub body: Option<ApprovalBody>,
    pub paths: Vec<PathBuf>,
    pub reason: ApprovalReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ask {
    Approval {
        call: CallId,
        description: String,
        subject: Option<Digest>,
        #[serde(default)]
        request: Option<ApprovalRequest>,
    },
    Question {
        text: String,
    },
    ConfirmEffect {
        call: CallId,
        claim: ResourceClaim,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    Applied,
    Absent,
    AbandonedWithRisk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Accept,
    AcceptForSession,
    Decline,
    Cancel,
    Text(String),
    Resolved {
        evidence: String,
        resolution: Resolution,
    },
    Interrupted,
    DeclineWithReason(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Actor {
    Owner,
    Kernel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExternalUpdate {
    Accepted {
        message_id: String,
    },
    Activity {
        id: String,
        kind: String,
        title: String,
        status: String,
        locations: Vec<std::path::PathBuf>,
    },
    ContextUsage {
        used: u64,
        size: u64,
    },
    Usage(Usage),
    Decided {
        id: String,
        description: String,
        allowed: bool,
    },
    Requested {
        id: String,
        digest: String,
    },
    Widened {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entry {
    /// Audit only. Unstarted Owner input must never enter a later prompt.
    WithdrawnOnRestart {
        receipt: ReceiptId,
    },
    Input {
        receipt: ReceiptId,
        author: Author,
        parts: Vec<Part>,
    },
    Context {
        kind: ContextKind,
        text: String,
    },
    Model {
        step: u32,
        id: Option<String>,
        items: Vec<ModelItem>,
        usage: Usage,
    },
    Intent(Intent),
    /// The exact bytes disclosed, including the cursor for a later delta.
    ExternalPrompt {
        call: CallId,
        package: BlobRef,
        through: Seq,
        visibility: u64,
    },
    External {
        call: CallId,
        update: ExternalUpdate,
    },
    Outcome {
        call: CallId,
        attempt: AttemptNo,
        result: ToolResult,
    },
    Gate {
        gate: GateId,
        ask: Ask,
    },
    Verdict {
        gate: GateId,
        answer: Answer,
        by: Actor,
    },
    Child {
        call: CallId,
        session: SessionId,
        brief: BlobRef,
    },
    ChildEnd {
        call: CallId,
        outcome: Outcome,
        summary: String,
        artifacts: Vec<BlobRef>,
    },
    Compaction {
        /// A summary and its opaque item inherit the source visibility.
        epoch: HeadEpoch,
        summary: String,
        first_kept: Seq,
        provider_item: Option<BlobRef>,
    },
    TurnEnd {
        outcome: Outcome,
        usage: Usage,
    },
}

impl Entry {
    pub fn requires_sync(&self) -> bool {
        matches!(
            self,
            Self::Intent(_)
                | Self::ExternalPrompt { .. }
                | Self::External {
                    update: ExternalUpdate::Accepted { .. } | ExternalUpdate::Widened { .. },
                    ..
                }
                | Self::Outcome { .. }
                | Self::Gate { .. }
                | Self::Verdict { .. }
                | Self::Child { .. }
                | Self::ChildEnd { .. }
                | Self::TurnEnd { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub seq: Seq,
    pub turn: Turn,
    pub at_ms: u64,
    pub entry: Entry,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_at_four_kib_is_addressed_and_previewed_without_splitting_utf8() {
        let small = "a".repeat(4095);
        let (output, blob) = ToolOutput::capture(small.clone());
        assert_eq!(output.text(), small);
        assert_eq!((output.blob(), blob), (None, None));

        for text in [
            "a".repeat(4096),
            format!("start{}private{}end", "漢".repeat(500), "字".repeat(1200)),
        ] {
            let (output, blob) = ToolOutput::capture(text.clone());
            assert_eq!(blob.as_deref(), Some(text.as_bytes()));
            assert_eq!(output.blob(), Some(BlobRef::of(text.as_bytes())));
            assert!(output
                .text()
                .contains(&blake3::hash(text.as_bytes()).to_string()));
            assert!(output
                .text()
                .starts_with(&text[..text.floor_char_boundary(10)]));
            assert!(output.text().ends_with(&text[text.len() - 3..]));
            assert!(output.text().len() < 4096);
            assert!(!output.text().contains("private"));
            assert!(!output.text().contains('�'));
        }
    }
}
