//! Private, versioned desktop ↔ core protocol. No implicit retries.
//! Postcard is positional. Even an optional field must occupy its slot.
mod client;
mod codec;
mod commands;
pub mod convert;
mod projection;
mod watch;

pub type Reply<T> = Result<T, RpcError>;
mod dto;

pub use crate::MAX_FRAME_BYTES;
pub use client::{RpcClient, RpcStream};
pub use codec::{read_frame, write_frame, EncodedFrame};

// Reserve room for 64 KiB of text, part metadata and the RPC envelope.
pub const MAX_MEDIA_BYTES: usize = MAX_FRAME_BYTES - 128 * 1024;
pub use dto::*;

pub use miumiu_core::session::SessionId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 12;
pub const EXIT_LEASE_BUSY: i32 = 75;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CorePhase {
    Recovery { reason: String },
    Setup { reason: String },
    Ready,
}

#[derive(Serialize, Deserialize)]
pub enum ClientFrame {
    Hello {
        protocol_version: u32,
        data_root: String,
    },
    Request {
        id: u64,
        body: Request,
    },
    Cancel {
        id: u64,
    },
    Subscribe {
        stream_id: u64,
        topic: StreamTopic,
    },
    Unsubscribe {
        stream_id: u64,
    },
    StreamCredit {
        stream_id: u64,
        permits: u32,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum ServerFrame {
    HelloAck {
        protocol_version: u32,
        data_root: String,
        pid: u32,
        phase: CorePhase,
    },
    Response {
        id: u64,
        result: Result<Response, RpcError>,
    },
    StreamItem {
        stream_id: u64,
        item: StreamEvent,
    },
    StreamEnd {
        stream_id: u64,
        reason: StreamEndReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum RpcError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Denied(String),
    #[error("{0}")]
    Gone(String),
    #[error("{message}")]
    Conflict {
        message: String,
        revision: Option<u64>,
    },
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Internal(String),
}

// Requests can contain credentials. Deliberately no Debug implementation.
#[derive(Serialize, Deserialize)]
pub enum Request {
    Shutdown,
    ResetState {
        confirm: bool,
    },
    SetupStatus,
    ApplySetup(crate::SetupRequest),
    SkipSetup,
    Bootstrap,
    GetSettings,
    UpdateSettings(SettingsPatch),
    ProbeMagpie(crate::MagpieOverride),
    RefreshModels,
    ListProfiles,
    SaveProfile(Profile),
    ListCandidates,
    ListProjects,
    CreateProject(crate::CreateProjectRequest),
    UpdateProject {
        id: String,
        expected_revision: u64,
        patch: ProjectPatch,
    },
    DeleteProject {
        id: String,
        expected_revision: u64,
    },
    ReadLayout,
    PutLayout {
        format: crate::LayoutFormat,
        expected_revision: u64,
        value: RawJson,
    },
    DeleteLayout {
        expected_revision: u64,
    },
    WorkspaceFiles(crate::WorkspaceFilesQuery),
    ListSessions,
    SearchSessions(crate::SessionSearchQuery),
    OpenSession(Open),
    GetSession {
        session_id: Uuid,
    },
    SessionCapabilities {
        session_id: SessionId,
    },
    SetSessionTitle {
        session_id: Uuid,
        title: Option<String>,
    },
    SessionHistory {
        session_id: Uuid,
        query: crate::HistoryQuery,
    },
    SendInput {
        session_id: Uuid,
        input: Input,
    },
    WithdrawInput {
        session_id: Uuid,
        receipt_id: Uuid,
    },
    StopTurn {
        session_id: Uuid,
    },
    ChangeMode {
        session_id: Uuid,
        mode: crate::Mode,
    },
    SetAgentOption {
        session_id: Uuid,
        option: String,
        value: Option<miumiu_core::AgentOptionValue>,
    },
    PreviewPurge {
        session_id: Uuid,
    },
    PurgeSession {
        session_id: Uuid,
        digest: String,
    },
    ReadSessionBlob {
        session_id: Uuid,
        key: String,
    },
    SubmitGate {
        id: Uuid,
        command: GateCommand,
    },
    ListMemories(crate::MemoryQuery),
    GetMemory {
        id: Uuid,
    },
    Remember(crate::Remember),
    ConfirmMemory {
        id: Uuid,
        operation: Uuid,
        expected_revision: u64,
        text: Option<String>,
    },
    UndoMerge {
        id: Uuid,
        body: crate::UndoMerge,
    },
    ReviseMemory {
        id: Uuid,
        body: crate::Revise,
    },
    ForgetMemory {
        id: Uuid,
        body: crate::Forget,
    },
    ClearMemory,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Unit,
    Phase(CorePhase),
    SetupStatus(SetupStatus),
    Setup(crate::SetupResponse),
    Bootstrap(Box<Bootstrap>),
    Settings(Settings),
    SettingsUpdated {
        saved: bool,
        restart_required: bool,
        settings: Settings,
    },
    Gateway(crate::Gateway),
    Profiles(Vec<Profile>),
    Candidates(Vec<Candidate>),
    Projects(Vec<Project>),
    Project(Project),
    Revision(u64),
    Layout {
        format: crate::LayoutFormat,
        revision: u64,
        value: RawJson,
    },
    WorkspaceFiles(crate::WorkspaceFiles),
    Sessions(Vec<Session>),
    SessionSearch(crate::SessionSearch),
    SessionOpened(Uuid),
    SessionCapabilities(Box<miumiu_core::capabilities::SessionCapabilities>),
    Session(Session),
    History {
        entries: Vec<Entry>,
        before: Option<u64>,
    },
    Receipt(Receipt),
    ModeChange(ModeChange),
    Purge(crate::Purge),
    Blob(Vec<u8>),
    Memories(crate::MemoryPage),
    MemoryDetail {
        memory: crate::Memory,
        evidence: Vec<Evidence>,
        merged: Vec<crate::MergedMemory>,
    },
    Memory(crate::Memory),
    Cleared(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StreamTopic {
    SessionWatch {
        session_id: Uuid,
        from: Option<crate::Cursor>,
    },
    InboxWatch {
        from: Option<crate::Cursor>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub enum StreamEvent {
    Session(crate::Frame<SessionUpdate>),
    Inbox(crate::Frame<InboxUpdate>),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum StreamEndReason {
    Finished,
    Cancelled,
    Error(RpcError),
}

#[cfg(test)]
mod tests;

#[cfg(unix)]
mod spawn;
#[cfg(unix)]
pub use spawn::{spawn_helper, spawn_helper_command, SpawnedCore};
