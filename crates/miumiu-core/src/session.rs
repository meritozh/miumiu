//! A head is frozen at open. The store keeps only its record and content
//! addresses. Loading and validating the three blobs happens once per epoch.
use crate::{permission::EffectiveMode, FeatureSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use uuid::Uuid;

macro_rules! ids {
    ($($name:ident),+) => {$(
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub Uuid);
    )+};
}

ids!(SessionId, ReceiptId, CallId, GateId, EffectKey);

pub type Seq = u64;
pub type Turn = u64;
pub type HeadEpoch = u64;
pub type GateRevision = u64;
pub type AttemptNo = u32;
pub type Digest = [u8; 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BlobRef(pub Digest);

impl BlobRef {
    pub fn of(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionKind {
    Chat,
    Child { parent: SessionId, call: CallId },
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentRef {
    Builtin { route: String },
    External { profile: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Max,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSpec {
    pub id: SessionId,
    /// Cache lineage. A fork keeps this even when it starts a new actor tree.
    pub session_root: SessionId,
    pub kind: SessionKind,
    pub agent: AgentRef,
    pub project: Option<String>,
    /// Already canonicalized by the host.
    pub cwd: PathBuf,
    pub mode_ceiling: EffectiveMode,
    pub features: FeatureSnapshot,
    pub model: Model,
    pub forked_from: Option<(SessionId, Seq)>,
    pub epoch: HeadEpoch,
    /// Advance with the visibility epoch when a prefix is withdrawn.
    pub visible_from: Seq,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadRecord {
    pub spec: SessionSpec,
    pub system: BlobRef,
    pub tools: BlobRef,
    pub owner_card: Option<BlobRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHead {
    record: HeadRecord,
    system: String,
    tools: Vec<ToolDefinition>,
    owner_card: Option<String>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum HeadError {
    #[error("duplicate tool {0}")]
    DuplicateTool(String),
    #[error("head content does not match its frozen references")]
    ChangedContent,
    #[error("cannot advance this head epoch")]
    InvalidEpoch,
}

impl SessionHead {
    /// The host supplies only tools authorized by the snapshot and mode.
    pub fn freeze(
        spec: SessionSpec,
        system: String,
        mut tools: Vec<ToolDefinition>,
        owner_card: Option<String>,
    ) -> Result<Self, HeadError> {
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(pair) = tools.windows(2).find(|pair| pair[0].name == pair[1].name) {
            return Err(HeadError::DuplicateTool(pair[0].name.clone()));
        }
        for tool in &mut tools {
            tool.parameters.sort_all_objects();
        }
        let record = HeadRecord {
            spec,
            system: BlobRef::of(system.as_bytes()),
            tools: BlobRef::of(&tool_bytes(&tools)),
            owner_card: owner_card.as_ref().map(|s| BlobRef::of(s.as_bytes())),
        };
        Ok(Self {
            record,
            system,
            tools,
            owner_card,
        })
    }

    pub fn load(
        record: HeadRecord,
        system: String,
        tools: &[u8],
        owner_card: Option<String>,
    ) -> Result<Self, HeadError> {
        if BlobRef::of(tools) != record.tools {
            return Err(HeadError::ChangedContent);
        }
        let decoded = serde_json::from_slice(tools).map_err(|_| HeadError::ChangedContent)?;
        let head = Self::freeze(record.spec.clone(), system, decoded, owner_card)?;
        if head.record != record {
            return Err(HeadError::ChangedContent);
        }
        Ok(head)
    }

    pub fn record(&self) -> &HeadRecord {
        &self.record
    }
    pub fn spec(&self) -> &SessionSpec {
        &self.record.spec
    }
    pub fn tools(&self) -> &[ToolDefinition] {
        &self.tools
    }

    pub fn system(&self) -> String {
        match &self.owner_card {
            Some(card) => format!("{}\n\n{card}", self.system),
            None => self.system.clone(),
        }
    }

    pub fn blobs(&self) -> Vec<(BlobRef, Vec<u8>)> {
        let mut blobs = vec![
            (self.record.system, self.system.as_bytes().to_vec()),
            (self.record.tools, tool_bytes(&self.tools)),
        ];
        if let (Some(key), Some(card)) = (self.record.owner_card, &self.owner_card) {
            blobs.push((key, card.as_bytes().to_vec()));
        }
        blobs
    }

    pub fn fork(&self, id: SessionId, at: Seq) -> Self {
        let mut head = self.clone();
        let spec = &mut head.record.spec;
        spec.forked_from = Some((spec.id, at));
        spec.id = id;
        spec.kind = SessionKind::Chat;
        head
    }

    /// Any replacement, including a new model or reasoning effort, is cold.
    pub fn advance(
        &self,
        model: Model,
        visible_from: Seq,
        system: String,
        tools: Vec<ToolDefinition>,
        owner_card: Option<String>,
    ) -> Result<Self, HeadError> {
        let mut spec = self.spec().clone();
        if visible_from < spec.visible_from {
            return Err(HeadError::InvalidEpoch);
        }
        spec.epoch = spec.epoch.checked_add(1).ok_or(HeadError::InvalidEpoch)?;
        spec.model = model;
        spec.visible_from = visible_from;
        Self::freeze(spec, system, tools, owner_card)
    }
}

fn tool_bytes(tools: &[ToolDefinition]) -> Vec<u8> {
    serde_json::to_vec(tools).expect("tool definitions contain only strings and JSON values")
}

#[cfg(test)]
pub(crate) fn test_head() -> SessionHead {
    let id = SessionId(Uuid::from_u128(1));
    let spec = SessionSpec {
        id,
        session_root: id,
        kind: SessionKind::Chat,
        agent: AgentRef::Builtin {
            route: "chat".into(),
        },
        project: None,
        cwd: "/project".into(),
        mode_ceiling: EffectiveMode::default(),
        features: FeatureSnapshot::default(),
        model: Model {
            id: "mock".into(),
            reasoning_effort: None,
        },
        forked_from: None,
        epoch: 1,
        visible_from: 1,
    };
    let tool = |name: &str| ToolDefinition {
        name: name.into(),
        description: String::new(),
        parameters: serde_json::json!({"z":[{"z":1,"a":2}],"a":true}),
    };
    SessionHead::freeze(
        spec,
        "system".into(),
        vec![tool("z"), tool("a")],
        Some("card".into()),
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frozen_prompt_is_canonical_and_verifies_all_three_blobs() {
        let head = test_head();
        let record = head.record().clone();
        let bytes = head
            .blobs()
            .into_iter()
            .find(|(id, _)| *id == record.tools)
            .unwrap()
            .1;
        assert_eq!(head.tools()[0].name, "a");
        assert!(std::str::from_utf8(&bytes)
            .unwrap()
            .contains(r#"{"a":true,"z":[{"a":2,"z":1}]}"#));
        let load = |system: &str, tools: &[u8], card: &str| {
            SessionHead::load(record.clone(), system.into(), tools, Some(card.into()))
        };
        assert_eq!(load("system", &bytes, "card").unwrap(), head);
        assert_eq!(
            load("other", &bytes, "card"),
            Err(HeadError::ChangedContent)
        );
        assert_eq!(
            load("system", b"[]", "card"),
            Err(HeadError::ChangedContent)
        );
        assert_eq!(
            load("system", &bytes, "other"),
            Err(HeadError::ChangedContent)
        );
        let tool = head.tools()[0].clone();
        assert_eq!(
            SessionHead::freeze(record.spec, String::new(), vec![tool; 2], None),
            Err(HeadError::DuplicateTool("a".into()))
        );
    }

    #[test]
    fn a_model_change_is_cold_and_cannot_reinstate_a_withdrawn_prefix() {
        let head = test_head();
        let model = Model {
            id: "mock".into(),
            reasoning_effort: Some(ReasoningEffort::High),
        };
        let next = head
            .advance(model.clone(), 10, "system".into(), vec![], None)
            .unwrap();
        assert_eq!(head.spec().model.reasoning_effort, None);
        assert_eq!(next.spec().epoch, head.spec().epoch + 1);
        assert_eq!(
            next.advance(model, 9, "system".into(), vec![], None),
            Err(HeadError::InvalidEpoch)
        );
    }
}
