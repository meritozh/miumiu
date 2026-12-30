//! A head is frozen at open. The store keeps only its record and content
//! addresses. Loading and validating the three blobs happens once per epoch.
use crate::alignment::{FactId, OwnerCard};
use crate::{llm::ReasoningEffort, permission::EffectiveMode, FeatureSnapshot};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, path::PathBuf};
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// A root-relative instruction path at open. Bodies live only in the system blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentsFile {
    pub path: String,
    pub state: AgentsFileState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentsFileState {
    Loaded,
    TooLarge,
    Refused,
    Unreadable,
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
    #[serde(default)]
    pub agents_files: Vec<AgentsFile>,
    pub mode_ceiling: EffectiveMode,
    pub features: FeatureSnapshot,
    /// Frozen host authorization to disclose personal memory to this route.
    pub disclose_memory: bool,
    /// Earliest log position whose memory disclosures belong to this scope.
    pub memory_visible_from: Seq,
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
    pub card_facts: BTreeSet<FactId>,
    pub basis: u64,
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
        card: Option<OwnerCard>,
    ) -> Result<Self, HeadError> {
        Self::canonicalize(&mut tools)?;
        let owner_card = card
            .as_ref()
            .map(OwnerCard::text)
            .filter(|text| !text.is_empty())
            .map(str::to_owned);
        let record = HeadRecord {
            spec,
            system: BlobRef::of(system.as_bytes()),
            tools: BlobRef::of(&tool_bytes(&tools)),
            owner_card: owner_card.as_ref().map(|s| BlobRef::of(s.as_bytes())),
            card_facts: card.as_ref().map(|c| c.facts().clone()).unwrap_or_default(),
            basis: card.as_ref().map_or(0, OwnerCard::basis),
        };
        Ok(Self {
            record,
            system,
            tools,
            owner_card,
        })
    }

    fn canonicalize(tools: &mut [ToolDefinition]) -> Result<(), HeadError> {
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        if let Some(pair) = tools.windows(2).find(|pair| pair[0].name == pair[1].name) {
            return Err(HeadError::DuplicateTool(pair[0].name.clone()));
        }
        for tool in tools {
            tool.parameters.sort_all_objects();
        }
        Ok(())
    }

    pub fn load(
        record: HeadRecord,
        system: String,
        tools: &[u8],
        owner_card: Option<String>,
    ) -> Result<Self, HeadError> {
        let mut decoded: Vec<ToolDefinition> =
            serde_json::from_slice(tools).map_err(|_| HeadError::ChangedContent)?;
        Self::canonicalize(&mut decoded)?;
        if BlobRef::of(tools) != record.tools
            || tool_bytes(&decoded) != tools
            || BlobRef::of(system.as_bytes()) != record.system
            || owner_card.as_ref().map(|s| BlobRef::of(s.as_bytes())) != record.owner_card
        {
            return Err(HeadError::ChangedContent);
        }
        Ok(Self {
            record,
            system,
            tools: decoded,
            owner_card,
        })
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

    /// Delegation inherits instructions without the parent's private card.
    pub fn instructions(&self) -> &str {
        &self.system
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
        spec.memory_visible_from = spec.memory_visible_from.min(at.saturating_add(1));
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
        owner_card: Option<OwnerCard>,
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
        agents_files: Vec::new(),
        mode_ceiling: EffectiveMode::default(),
        disclose_memory: true,
        memory_visible_from: 1,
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
        Some(OwnerCard::freeze(vec!["card".into()], &[], 42)),
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v10_session_spec_without_agents_files_keeps_an_empty_list() {
        let head = test_head();
        let mut old = serde_json::to_value(head.spec()).unwrap();
        old.as_object_mut().unwrap().remove("agents_files").unwrap();
        let spec: SessionSpec = serde_json::from_value(old).unwrap();
        assert!(spec.agents_files.is_empty());
        assert_eq!(&spec, head.spec());
    }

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
        let card = head.owner_card.as_deref().unwrap();
        assert_eq!(load("system", &bytes, card).unwrap(), head);
        assert_eq!(load("other", &bytes, card), Err(HeadError::ChangedContent));
        assert_eq!(load("system", b"[]", card), Err(HeadError::ChangedContent));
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
            reasoning_effort: Some(ReasoningEffort::XHigh),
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
