//! The command layer's public projections contain JSON-specific types.
//! Only open content is encoded as JSON. All other fields stay typed.
use super::*;
use crate as wire;
use miumiu_core::{llm::RouteConfig, permission};
use plugin_config::{self as config, DesktopLanguage, HarnessEntry};
use serde::Serialize;

pub fn json(value: &impl Serialize) -> Reply<RawJson> {
    serde_json::to_vec(value)
        .map(RawJson)
        .map_err(|_| RpcError::Internal("cannot encode JSON content".into()))
}

pub(super) fn language(value: DesktopLanguage) -> Language {
    match value {
        DesktopLanguage::System => Language::System,
        DesktopLanguage::En => Language::En,
        DesktopLanguage::Zh => Language::Zh,
    }
}

pub fn status(data: wire::ControlStatus) -> SetupStatus {
    SetupStatus {
        data_root: data.data_root,
        needs_setup: data.needs_setup,
        appearance: data.appearance,
        language: language(data.language),
        setup_providers: data.setup_providers,
    }
}

pub fn bootstrap(data: wire::Bootstrap) -> Bootstrap {
    Bootstrap {
        runtime_modes: data.runtime_modes,
        process_id: data.process_id,
        data_root: data.data_root,
        workspace_root: data.workspace_root,
        features: data.features,
        projects: data.projects.into_iter().map(project).collect(),
        sessions: data.sessions.into_iter().map(session).collect(),
        providers: data.providers,
        mcp: data.mcp,
        skills: data.skills,
        models: data.models.into_iter().map(model).collect(),
        chat_route: data.chat_route.map(route),
    }
}

pub fn route(mut value: RouteConfig) -> Route {
    fn step(value: RouteConfig) -> ModelRoute {
        ModelRoute {
            provider: value.provider,
            model: value.model,
            reasoning_effort: value.reasoning_effort,
        }
    }
    let mut next = value.fallback.take();
    let mut fallbacks = Vec::new();
    while let Some(mut item) = next {
        next = item.fallback.take();
        fallbacks.push(step(*item));
    }
    Route {
        primary: step(value),
        fallbacks,
    }
}

pub fn model(data: wire::ModelSummary) -> Model {
    let info = data.info;
    Model {
        id: info.id,
        provider: info.provider,
        name: info.name,
        family: info.family,
        context: info.limit.context,
        output: info.limit.output,
        input: info.limit.input,
        capabilities: info.capabilities,
        cost: info.cost,
        source: data.source,
        selectable: data.selectable,
    }
}

pub fn settings(data: wire::SettingsSnapshot) -> Reply<Settings> {
    let providers = data
        .providers
        .into_iter()
        .map(|p| ProviderSettings {
            id: p.id,
            label: p.label,
            uses_subscription: p.uses_subscription,
            default_base_url: p.default_base_url,
            default_model: p.default_model,
            base_url: p.base_url,
            has_api_key: p.has_api_key,
            api_key_masked: p.api_key_masked,
            enabled: p.enabled,
            authenticated: p.authenticated,
            key_source: p.key_source,
        })
        .collect();
    Ok(Settings {
        appearance: data.appearance,
        language: language(data.language),
        keymap: data.keymap.as_ref().map(json).transpose()?,
        workspace_root: data.workspace_root,
        chat_route: data.chat_route.map(route),
        providers,
        data_root: data.data_root,
    })
}

pub fn route_request(value: ModelRoute) -> wire::ModelRouteRequest {
    wire::ModelRouteRequest {
        provider: value.provider,
        model: value.model,
        reasoning_effort: value.reasoning_effort,
    }
}

pub fn patch(value: SettingsPatch) -> Reply<wire::UpdateSettingsRequest> {
    let providers = value
        .providers
        .into_iter()
        .map(|(name, p)| {
            (
                name,
                wire::ProviderSettingsPatch {
                    api_key: p.api_key,
                    clear_api_key: p.clear_api_key,
                    base_url: p.base_url,
                    enabled: p.enabled,
                },
            )
        })
        .collect();
    let keymap = match value.keymap {
        Some(Some(raw)) => {
            Some(Some(serde_json::from_slice(&raw.0).map_err(|_| {
                RpcError::InvalidInput("invalid keymap".into())
            })?))
        }
        Some(None) => Some(None),
        None => None,
    };
    Ok(wire::UpdateSettingsRequest {
        appearance: value.appearance,
        language: value.language.map(|v| match v {
            Language::System => DesktopLanguage::System,
            Language::Zh => DesktopLanguage::Zh,
            Language::En => DesktopLanguage::En,
        }),
        keymap,
        workspace_root: value.workspace_root,
        chat_route: value.chat_route.map(route_request),
        providers,
    })
}

pub fn candidate(data: wire::Candidate) -> Candidate {
    let modes = match data.modes {
        permission::DriverModes::PlanOnly => DriverModes::PlanOnly,
        permission::DriverModes::Runtime(modes) => DriverModes::Runtime(modes.iter().collect()),
    };
    Candidate { id: data.id, modes }
}

pub fn profile(data: wire::Profile) -> Profile {
    fn launch(data: config::LaunchHeld) -> Launch {
        Launch {
            command: data.command,
            env: data.env,
            model: data.model,
        }
    }
    fn modes(data: config::AcpModes) -> AcpModes {
        AcpModes {
            plan: data.plan,
            approval_required: data.approval_required,
            auto_accept_edits: data.auto_accept_edits,
            auto: data.auto,
            full_access: data.full_access,
        }
    }
    fn held(data: config::SessionHeld) -> Launch {
        Launch {
            command: data.command,
            env: data.env,
            model: data.model,
        }
    }
    let driver = match data.driver {
        HarnessEntry::Codex(p) => Driver::Codex(launch(p)),
        HarnessEntry::Claude(p) => Driver::Claude(launch(p)),
        HarnessEntry::Antigravity(mut p) => {
            let modes = modes(std::mem::take(&mut p.modes));
            Driver::Antigravity(held(p), modes)
        }
        HarnessEntry::Grok(mut p) => {
            let modes = modes(std::mem::take(&mut p.modes));
            Driver::Grok(held(p), modes)
        }
        HarnessEntry::Acp(p) => Driver::Acp {
            command: p.command,
            args: p.args,
            env: p.env,
            model: p.model,
            modes: modes(p.modes),
        },
    };
    Profile {
        id: data.id,
        driver,
    }
}

pub fn profile_request(value: Profile) -> wire::Profile {
    fn launch(data: Launch) -> config::LaunchHeld {
        config::LaunchHeld {
            command: data.command,
            env: data.env,
            model: data.model,
        }
    }
    fn modes(data: AcpModes) -> config::AcpModes {
        config::AcpModes {
            plan: data.plan,
            approval_required: data.approval_required,
            auto_accept_edits: data.auto_accept_edits,
            auto: data.auto,
            full_access: data.full_access,
        }
    }
    fn held(data: Launch, value: AcpModes) -> config::SessionHeld {
        config::SessionHeld {
            command: data.command,
            env: data.env,
            model: data.model,
            modes: modes(value),
        }
    }
    let driver = match value.driver {
        Driver::Codex(p) => HarnessEntry::Codex(launch(p)),
        Driver::Claude(p) => HarnessEntry::Claude(launch(p)),
        Driver::Antigravity(p, m) => HarnessEntry::Antigravity(held(p, m)),
        Driver::Grok(p, m) => HarnessEntry::Grok(held(p, m)),
        Driver::Acp {
            command,
            args,
            env,
            model,
            modes: m,
        } => HarnessEntry::Acp(config::CustomAgent {
            command,
            args,
            env,
            model,
            modes: modes(m),
        }),
    };
    wire::Profile {
        id: value.id,
        driver,
    }
}

pub fn project(data: wire::Project) -> Project {
    let p = data.project;
    Project {
        revision: data.revision,
        id: p.id,
        name: p.name,
        workspace_root: p.workspace_root,
        instructions: p.instructions,
        created_at_ts: p.created_at_ts,
        updated_at_ts: p.updated_at_ts,
    }
}

pub fn open(data: Open) -> wire::Open {
    let options = data.options.map(|o| wire::Options {
        project_id: o.project_id,
        mode: o.mode,
        agent: match o.agent {
            Agent::Builtin => wire::Agent::Builtin,
            Agent::External { profile } => wire::Agent::External { profile },
            Agent::Pinned { provider, model } => wire::Agent::Pinned { provider, model },
        },
    });
    wire::Open {
        fork: data.fork,
        options,
    }
}

pub fn session(data: wire::Session) -> Session {
    Session {
        head: data.head,
        root: data.root,
        title: data.title,
        mode: data.mode,
        through: data.through,
        last_turn: data.last_turn,
        state: data.state,
        pending: data.pending,
        last_activity_ms: data.last_activity_ms,
        expired_at_ms: data.expired_at_ms,
        recovery_blocked: data.recovery_blocked,
    }
}

pub fn entry(data: wire::Entry) -> Reply<Entry> {
    Ok(Entry {
        seq: data.seq,
        turn: data.turn,
        at_ms: data.at_ms,
        content: json(&data.content)?,
    })
}

pub fn session_event(frame: wire::SessionFrame) -> Reply<StreamEvent> {
    let data = SessionUpdate {
        head: frame.data.head,
        entries: frame
            .data
            .entries
            .into_iter()
            .map(entry)
            .collect::<Reply<_>>()?,
        draft: frame.data.draft,
    };
    Ok(StreamEvent::Session(wire::Frame {
        era: frame.era,
        cursor: frame.cursor,
        previous: frame.previous,
        data,
    }))
}

pub fn inbox_event(frame: wire::InboxFrame) -> StreamEvent {
    let gates = frame
        .data
        .gates
        .into_iter()
        .map(|g| Gate {
            id: g.id,
            root: g.root,
            session: g.session,
            turn: g.turn,
            revision: g.revision,
            closed: g.closed,
            ask: match g.ask {
                wire::Ask::Approval { call, description } => Ask::Approval { call, description },
                wire::Ask::Question { text } => Ask::Question { text },
                wire::Ask::ConfirmEffect { call, claim } => Ask::ConfirmEffect { call, claim },
            },
        })
        .collect();
    let data = InboxUpdate {
        gates,
        hints: frame.data.hints,
    };
    StreamEvent::Inbox(wire::Frame {
        era: frame.era,
        cursor: frame.cursor,
        previous: frame.previous,
        data,
    })
}
