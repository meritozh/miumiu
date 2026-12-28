//! Restore public command types from their non-recursive postcard forms.
use super::*;
use crate as view;
use miumiu_core::{
    llm::{ModelInfo, ModelLimit, RouteConfig},
    permission,
};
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
        api_version: view::API_VERSION,
        data_root: s.data_root,
        needs_setup: s.needs_setup,
        appearance: s.appearance,
        language: language(s.language),
        setup_providers: s.setup_providers,
    }
}

pub(super) fn bootstrap(b: Bootstrap) -> view::Bootstrap {
    view::Bootstrap {
        api_version: view::API_VERSION,
        runtime_modes: b.runtime_modes,
        process_id: b.process_id,
        data_root: b.data_root,
        workspace_root: b.workspace_root,
        features: b.features,
        providers: b.providers,
        projects: b.projects.into_iter().map(project).collect(),
        sessions: b.sessions.into_iter().map(session).collect(),
        mcp: b.mcp,
        skills: b.skills,
        models: b.models.into_iter().map(model).collect(),
        chat_route: b.chat_route.map(route),
    }
}

pub(super) fn model(m: Model) -> view::ModelSummary {
    view::ModelSummary {
        info: ModelInfo {
            id: m.id,
            provider: m.provider,
            name: m.name,
            family: m.family,
            limit: ModelLimit {
                context: m.context,
                output: m.output,
                input: m.input,
            },
            capabilities: m.capabilities,
            cost: m.cost,
        },
        source: m.source,
        selectable: m.selectable,
    }
}

pub(super) fn route(r: Route) -> RouteConfig {
    fn step(m: ModelRoute, fallback: Option<Box<RouteConfig>>) -> RouteConfig {
        RouteConfig {
            provider: m.provider,
            model: m.model,
            reasoning_effort: m.reasoning_effort,
            fallback,
        }
    }
    let fallback = r
        .fallbacks
        .into_iter()
        .rev()
        .fold(None, |next, m| Some(Box::new(step(m, next))));
    step(r.primary, fallback)
}

pub(super) fn settings(s: Settings) -> Reply<view::SettingsSnapshot> {
    let providers = s
        .providers
        .into_iter()
        .map(|p| view::ProviderSettingsView {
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
    Ok(view::SettingsSnapshot {
        appearance: s.appearance,
        language: language(s.language),
        keymap: s.keymap.map(decode).transpose()?,
        workspace_root: s.workspace_root,
        chat_route: s.chat_route.map(route),
        providers,
        data_root: s.data_root,
    })
}

pub(super) fn route_request(r: &view::ModelRouteRequest) -> ModelRoute {
    ModelRoute {
        provider: r.provider.clone(),
        model: r.model.clone(),
        reasoning_effort: r.reasoning_effort,
    }
}

pub(super) fn patch(p: &view::UpdateSettingsRequest) -> Reply<SettingsPatch> {
    let providers = p
        .providers
        .iter()
        .map(|(name, v)| {
            (
                name.clone(),
                ProviderPatch {
                    api_key: v.api_key.clone(),
                    clear_api_key: v.clear_api_key,
                    base_url: v.base_url.clone(),
                    enabled: v.enabled,
                },
            )
        })
        .collect();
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
        providers,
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
        agent: match o.agent {
            view::Agent::Builtin => Agent::Builtin,
            view::Agent::Pinned { provider, model } => Agent::Pinned { provider, model },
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

pub(super) fn gate(g: Gate) -> view::Gate {
    view::Gate {
        id: g.id,
        root: g.root,
        session: g.session,
        turn: g.turn,
        revision: g.revision,
        closed: g.closed,
        ask: match g.ask {
            Ask::Approval { call, description } => view::Ask::Approval { call, description },
            Ask::Question { text } => view::Ask::Question { text },
            Ask::ConfirmEffect { call, claim } => view::Ask::ConfirmEffect { call, claim },
        },
    }
}
