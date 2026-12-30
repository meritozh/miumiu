//! Restore public command types from their non-recursive postcard forms.
use super::*;
use crate as view;
use miumiu_core::{llm::RouteConfig, permission};
use plugin_config::DesktopLanguage;
use serde::de::DeserializeOwned;

pub(super) fn decode<T: DeserializeOwned>(value: RawJson) -> Reply<T> {
    serde_json::from_slice(&value.0).map_err(|_| RpcError::Internal("invalid JSON content".into()))
}

fn language(value: Language) -> DesktopLanguage {
    match value {
        Language::System => DesktopLanguage::System,
        Language::En => DesktopLanguage::En,
        Language::Zh => DesktopLanguage::Zh,
    }
}

pub(super) fn status(s: SetupStatus) -> view::ControlStatus {
    view::ControlStatus {
        data_root: s.data_root,
        needs_setup: s.needs_setup,
        appearance: s.appearance,
        language: language(s.language),
    }
}

pub(super) fn bootstrap(b: Bootstrap) -> view::Bootstrap {
    view::Bootstrap {
        runtime_modes: b.runtime_modes,
        process_id: b.process_id,
        data_root: b.data_root,
        workspace_root: b.workspace_root,
        features: b.features,
        magpie: b.magpie,
        projects: b.projects.into_iter().map(project).collect(),
        sessions: b.sessions.into_iter().map(session).collect(),
        mcp: b.mcp,
        skills: b.skills,
        chat_route: b.chat_route.map(route),
    }
}

pub(super) fn route(m: ModelRoute) -> RouteConfig {
    RouteConfig {
        model: m.model,
        reasoning_effort: m.reasoning_effort,
    }
}

pub(super) fn settings(s: Settings) -> Reply<view::SettingsSnapshot> {
    Ok(view::SettingsSnapshot {
        appearance: s.appearance,
        language: language(s.language),
        keymap: s.keymap.map(decode).transpose()?,
        workspace_root: s.workspace_root,
        chat_route: s.chat_route.map(route),
        magpie: s.magpie,
        data_root: s.data_root,
    })
}

pub(super) fn route_request(r: &view::ModelRouteRequest) -> ModelRoute {
    ModelRoute {
        model: r.model.clone(),
        reasoning_effort: r.reasoning_effort,
    }
}

pub(super) fn patch(p: &view::UpdateSettingsRequest) -> Reply<SettingsPatch> {
    let keymap = p
        .keymap
        .as_ref()
        .map(|k| k.as_ref().map(convert::json).transpose())
        .transpose()?;
    Ok(SettingsPatch {
        appearance: p.appearance.clone(),
        language: p.language.map(convert::language),
        keymap,
        workspace_root: p.workspace_root.clone(),
        chat_route: p.chat_route.as_ref().map(route_request),
        magpie: p.magpie.clone(),
    })
}

pub(super) fn candidate(c: Candidate) -> view::Candidate {
    let modes = match c.modes {
        DriverModes::PlanOnly => permission::DriverModes::PlanOnly,
        DriverModes::Runtime(m) => {
            permission::DriverModes::Runtime(permission::RuntimeModes::of(&m))
        }
    };
    view::Candidate { id: c.id, modes }
}

pub(super) fn project(p: Project) -> view::Project {
    view::Project {
        revision: p.revision,
        project: view::ProjectRecord {
            id: p.id,
            name: p.name,
            workspace_root: p.workspace_root,
            instructions: p.instructions,
            created_at_ts: p.created_at_ts,
            updated_at_ts: p.updated_at_ts,
        },
    }
}

pub(super) fn open(o: view::Open) -> Open {
    let options = o.options.map(|o| Options {
        project_id: o.project_id,
        mode: o.mode,
        memory: o.memory,
        agent: match o.agent {
            view::Agent::Builtin => Agent::Builtin,
            view::Agent::Pinned {
                model,
                reasoning_effort,
            } => Agent::Pinned {
                model,
                reasoning_effort,
            },
            view::Agent::External { profile } => Agent::External { profile },
        },
    });
    Open {
        fork: o.fork,
        options,
    }
}

pub(super) fn session(s: Session) -> view::Session {
    view::Session {
        head: s.head,
        root: s.root,
        title: s.title,
        mode: s.mode,
        through: s.through,
        last_turn: s.last_turn,
        state: s.state,
        queued: s.pending.len(),
        pending: s.pending,
        last_activity_ms: s.last_activity_ms,
        expired_at_ms: s.expired_at_ms,
        recovery_blocked: s.recovery_blocked,
    }
}

pub(super) fn entry(e: Entry) -> Reply<view::Entry> {
    Ok(view::Entry {
        seq: e.seq,
        turn: e.turn,
        at_ms: e.at_ms,
        content: decode(e.content)?,
    })
}

fn approval(request: ApprovalRequest) -> view::ApprovalRequest {
    view::ApprovalRequest {
        kind: match request.kind {
            RequestKind::Command => view::RequestKind::Command,
            RequestKind::FileChange => view::RequestKind::FileChange,
            RequestKind::Permission => view::RequestKind::Permission,
        },
        action: request.action,
        body: request.body.map(|body| match body {
            ApprovalBody::Command(text) => view::ApprovalBody::Command(text),
            ApprovalBody::Input(text) => view::ApprovalBody::Input(text),
        }),
        paths: request.paths,
        reason: match request.reason {
            ApprovalReason::Policy => view::ApprovalReason::Policy,
            ApprovalReason::Reapproval => view::ApprovalReason::Reapproval,
            ApprovalReason::AgentRequest => view::ApprovalReason::AgentRequest,
        },
    }
}

pub(super) fn gate(g: Gate) -> view::Gate {
    view::Gate {
        id: g.id,
        root: g.root,
        session: g.session,
        turn: g.turn,
        revision: g.revision,
        closed: g.closed,
        ask: match g.ask {
            Ask::Approval {
                call,
                description,
                request,
                session_grant,
            } => view::Ask::Approval {
                call,
                description,
                request: request.map(approval),
                session_grant,
            },
            Ask::Question { text } => view::Ask::Question { text },
            Ask::ConfirmEffect { call, claim } => view::Ask::ConfirmEffect { call, claim },
        },
    }
}
