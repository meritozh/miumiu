//! Composition of the ACP adapters. Only this module knows which CLI owns
//! a permission mode, a version floor or a usage extension.
use super::{
    launch::{Agent, Command, Connect, Containment, Env},
    spec::{AgentSpec, ModeHold},
    AcpDriver,
};
use crate::tools::sandbox::Sandbox;
use miumiu_core::permission::ModeRow;
use acp_core::{acp::AcpAgentConfig, schema::Meta, HarnessConfig, HarnessKind, NativeAcpBridge, PermissionMode};
use acp_router::{
    AntigravityConfig, ClaudeAgent, ClaudeConfig, CodexAgent, CodexConfig, GrokConfig, HarnessRegistry, UniverseAgent,
};
use anyhow::{ensure, Context, Result};
use futures::future::BoxFuture;
use miumiu_contracts::permission::RuntimeMode::*;
use plugin_config::{CustomAgent, HarnessEntry};
use crate::kernel::ports::ExternalAgent;
use std::{collections::BTreeMap, path::Path, sync::Arc};

type Build = Box<dyn Fn(HarnessConfig, ModeRow) -> Agent + Send + Sync>;

struct Adapter {
    command: Command,
    build: Build,
    gate: Option<fn(&HarnessConfig) -> BoxFuture<'_, Result<String>>>,
}

impl Connect for Adapter {
    fn executable(&self) -> Result<&Path> {
        self.command.executable()
    }

    fn version(&self) -> Option<BoxFuture<'_, Result<String>>> {
        self.gate.map(|check| check(&self.command.config))
    }

    fn connect(&self, cwd: &Path, row: ModeRow, permission: PermissionMode) -> Result<Agent> {
        let config = self.command.config.clone().with_cwd(cwd).with_permission_mode(permission);
        Ok((self.build)(config, row))
    }
}

/// Only validated, configured entries may receive a kernel disclosure.
/// Availability and mode checks stay lazy and local to the selected agent.
pub fn external_drivers(
    entries: &BTreeMap<String, HarnessEntry>,
    env: &Env,
    sandbox: &Arc<Sandbox>,
) -> BTreeMap<String, Arc<dyn ExternalAgent>> {
    configured_drivers(entries, env, sandbox)
        .map(|(id, driver)| (id, driver as Arc<dyn ExternalAgent>))
        .collect()
}

/// Keep the concrete driver until composition has read its mode table
/// and checked process requirements, before erasing it to ExternalAgent.
pub(crate) fn configured_drivers<'a>(
    entries: &'a BTreeMap<String, HarnessEntry>,
    env: &'a Env,
    sandbox: &'a Arc<Sandbox>,
) -> impl Iterator<Item = (String, Arc<AcpDriver>)> + 'a {
    entries.iter().map(|(id, entry)| (id.clone(), driver_for(id, entry, env, sandbox)))
}

pub fn driver_for(id: &str, entry: &HarnessEntry, env: &Env, sandbox: &Arc<Sandbox>) -> Arc<AcpDriver> {
    let create = |binary: &str, extra: &[String], containment, build: Build| Adapter {
        command: Command::new(binary, extra, env, containment, sandbox),
        build,
        gate: None,
    };
    let (spec, adapter) = match entry {
        HarnessEntry::Codex(c) => {
            let mut spec = AgentSpec::new(id, entry, ModeHold::Launch(codex_mode));
            spec.traits.needs_shell = true;
            spec.fresh_plan = true;
            spec.usage = Some(thread_usage);
            let mut extra = c.env.clone();
            extra.push("CODEX_HOME".into());
            let binary = c.command.as_deref().unwrap_or(HarnessKind::Codex.default_binary());
            let mut adapter = create(
                binary,
                &extra,
                Containment::OwnSandbox,
                Box::new(|base, row| {
                    let mut config = CodexConfig::from(base);
                    config.strict_mcp_config = row == ModeRow::Plan;
                    Agent::new(UniverseAgent::Codex(CodexAgent::new(config)))
                }),
            );
            adapter.command.config.model = c.model.clone();
            adapter.gate = Some(|cfg| Box::pin(codex_version(cfg)));
            (spec, adapter)
        }
        HarnessEntry::Claude(c) => {
            let mut spec = AgentSpec::new(id, entry, ModeHold::Launch(claude_mode));
            spec.usage = Some(result_usage);
            let mut extra = c.env.clone();
            extra.push("CLAUDE_CONFIG_DIR".into());
            let binary = c.command.as_deref().unwrap_or(HarnessKind::Claude.default_binary());
            let mut adapter = create(
                binary,
                &extra,
                Containment::Profile,
                Box::new(|base, row| Agent::new(UniverseAgent::Claude(ClaudeAgent::new(claude_config(base, row))))),
            );
            adapter.command.config.model = c.model.clone();
            (spec, adapter)
        }
        HarnessEntry::Antigravity(c) => {
            let spec = session_spec(id, entry, &c.modes, &c.model);
            let binary = c.command.as_deref().unwrap_or(HarnessKind::Antigravity.default_binary());
            let adapter = create(
                binary,
                &c.env,
                Containment::Profile,
                Box::new(|base, _| {
                    let cfg = AntigravityConfig::from(base);
                    Agent::new(
                        NativeAcpBridge::new(HarnessKind::Antigravity, cfg.to_acp_agent_config())
                            .with_launch_options((&cfg.base).into()),
                    )
                }),
            );
            (spec, adapter)
        }
        HarnessEntry::Grok(c) => {
            let spec = session_spec(id, entry, &c.modes, &c.model);
            let binary = c.command.as_deref().unwrap_or(HarnessKind::Grok.default_binary());
            let adapter = create(
                binary,
                &c.env,
                Containment::Profile,
                Box::new(|base, _| {
                    let cfg = GrokConfig::from(base);
                    Agent::new(
                        NativeAcpBridge::new(HarnessKind::Grok, cfg.to_acp_agent_config())
                            .with_launch_options((&cfg.base).into()),
                    )
                }),
            );
            (spec, adapter)
        }
        HarnessEntry::Acp(c) => {
            let name = id.to_owned();
            let args = c.args.clone();
            let adapter = create(
                &c.command,
                &c.env,
                Containment::Profile,
                Box::new(move |base, _| {
                    let cfg =
                        AcpAgentConfig::new(base.binary_path.as_ref().expect("a resolved command")).args(args.iter().cloned());
                    Agent::new(NativeAcpBridge::custom(&name, cfg).with_launch_options((&base).into()))
                }),
            );
            (custom_spec(id, c), adapter)
        }
    };
    Arc::new(AcpDriver::from_spec(spec, Box::new(adapter), sandbox.clone()))
}

pub(super) fn custom_spec(id: &str, c: &CustomAgent) -> AgentSpec {
    session_spec(id, &HarnessEntry::Acp(c.clone()), &c.modes, &c.model)
}

fn session_spec(id: &str, entry: &HarnessEntry, modes: &plugin_config::AcpModes, model: &Option<String>) -> AgentSpec {
    let mut spec = AgentSpec::new(id, entry, ModeHold::Session(modes.clone()));
    spec.session_model = model.clone();
    spec
}

fn codex_mode(row: ModeRow) -> PermissionMode {
    match row {
        ModeRow::Plan | ModeRow::Runtime(ApprovalRequired) => PermissionMode::Plan,
        ModeRow::Runtime(AutoAcceptEdits | Auto) => PermissionMode::AcceptEdits,
        ModeRow::Runtime(FullAccess) => PermissionMode::AutoApprove,
    }
}

fn claude_mode(row: ModeRow) -> PermissionMode {
    match row {
        ModeRow::Plan | ModeRow::Runtime(ApprovalRequired) => PermissionMode::Ask,
        ModeRow::Runtime(AutoAcceptEdits | Auto | FullAccess) => PermissionMode::AcceptEdits,
    }
}

/// In plan mode, disable user MCP servers and setting sources (hooks and
/// pre-approved allow rules) so every non-read action still routes through
/// MiuMiu's host disposition.
fn claude_config(base: HarnessConfig, row: ModeRow) -> ClaudeConfig {
    let mut config = ClaudeConfig::from(base);
    if row == ModeRow::Plan {
        config.base.extra_args.push("--strict-mcp-config".into());
        config.base.extra_args.push("--setting-sources".into());
        config.base.extra_args.push(String::new());
    }
    config
}

async fn codex_version(config: &HarnessConfig) -> Result<String> {
    let health = HarnessRegistry::probe(HarnessKind::Codex, config).await;
    let line = health
        .version
        .context("Codex 0.179.0 or later is required, version unavailable")?;
    let version = line
        .split_whitespace()
        .find_map(|word| semver::Version::parse(word.trim_start_matches('v')).ok())
        .with_context(|| format!("Codex 0.179.0 or later is required, got {line}"))?;
    ensure!(
        version >= semver::Version::new(0, 179, 0),
        "Codex 0.179.0 or later is required, got {version}"
    );
    Ok(version.to_string())
}

// A resumed thread's cumulative totals include previous attempts. There is
// no baseline to subtract, and "last" only counts the last model call.
fn thread_usage(meta: &Meta, resumed: bool) -> Option<(u64, u64)> {
    if resumed {
        return None;
    }
    let total = meta.get("codex/tokenUsage")?.get("total")?;
    Some((total["inputTokens"].as_u64()?, total["outputTokens"].as_u64()?))
}

fn result_usage(meta: &Meta, _: bool) -> Option<(u64, u64)> {
    let usage = meta.get("anthropic/usage")?;
    let input = usage["input_tokens"]
        .as_u64()?
        .checked_add(usage["cache_read_input_tokens"].as_u64().unwrap_or(0))?
        .checked_add(usage["cache_creation_input_tokens"].as_u64().unwrap_or(0))?;
    Some((input, usage["output_tokens"].as_u64()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::ports::ExternalTarget;
    use miumiu_contracts::permission::{EffectiveMode, InteractionMode};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn launch_permissions_keep_the_host_in_control() {
        use PermissionMode::*;
        for (row, codex, claude) in [
            (ModeRow::Plan, Plan, Ask),
            (ModeRow::Runtime(ApprovalRequired), Plan, Ask),
            (ModeRow::Runtime(AutoAcceptEdits), AcceptEdits, AcceptEdits),
            (ModeRow::Runtime(Auto), AcceptEdits, AcceptEdits),
            (ModeRow::Runtime(FullAccess), AutoApprove, AcceptEdits),
        ] {
            assert_eq!((codex_mode(row), claude_mode(row)), (codex, claude));
        }
        let plan = claude_config(HarnessConfig::new(), ModeRow::Plan);
        assert_eq!(plan.base.extra_args, ["--strict-mcp-config", "--setting-sources", ""]);
        let edits = claude_config(HarnessConfig::new(), ModeRow::Runtime(AutoAcceptEdits));
        assert!(edits.base.extra_args.is_empty());
    }

    #[test]
    fn usage_extensions_do_not_charge_a_previous_turn() {
        let meta = serde_json::from_value(serde_json::json!({
            "codex/tokenUsage": {"total":{"inputTokens":120,"outputTokens":7}},
            "anthropic/usage": {"input_tokens":2,"cache_read_input_tokens":4,"cache_creation_input_tokens":5,"output_tokens":8}
        }))
        .unwrap();
        assert_eq!(thread_usage(&meta, false), Some((120, 7)));
        assert_eq!(thread_usage(&meta, true), None);
        assert_eq!(result_usage(&meta, true), Some((11, 8)));
    }

    #[tokio::test]
    async fn saved_profiles_bind_only_their_own_driver_and_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = plugin_config::RuntimePaths::resolve(tmp.path().to_str().unwrap());
        paths.bootstrap_directories().unwrap();
        let exe = tmp.path().join("scripted");
        std::fs::write(&exe, "#!/bin/sh\n[ \"$1\" = --version ] && echo codex-cli 0.179.0\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let saved = serde_json::json!({
            "llm": {"providers": {}, "routing": {}},
            "harnesses": {
                "review": {"kind":"acp","command":exe,"modes":{"plan":"plan"}},
                "code": {"kind":"codex","command":exe},
                "absent": {"kind":"claude","command":tmp.path().join("missing")}
            }
        });
        std::fs::write(&paths.config, saved.to_string()).unwrap();
        let plugin_config::LoadConfigResult::Ok(config) = plugin_config::load_config(&paths).unwrap()
        else {
            panic!("saved config was not loaded")
        };
        let sandbox = Sandbox::new(tmp.path().to_owned(), Default::default()).unwrap();
        let env = Env { vars: vec![], home: None };
        let drivers = external_drivers(&config.harnesses, &env, &sandbox);
        assert_eq!(drivers.keys().collect::<Vec<_>>(), ["absent", "code", "review"]);
        let mut target = ExternalTarget {
            profile: "review".into(),
            cwd: sandbox.root().to_owned(),
            mode: EffectiveMode { interaction: InteractionMode::Plan, ..Default::default() },
        };
        assert!(drivers["review"].probe(&target).await.unwrap().resumable);
        assert!(drivers["code"].probe(&target).await.is_err());
        target.profile = "code".into();
        assert!(!drivers["code"].probe(&target).await.unwrap().resumable);
        target.mode.interaction = InteractionMode::Default;
        target.profile = "review".into();
        assert!(drivers["review"].probe(&target).await.is_err());
        target.profile = "absent".into();
        assert!(drivers["absent"].probe(&target).await.is_err());
    }

    #[tokio::test]
    async fn version_gate_rechecks_a_replaced_executable() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("cli");
        let install = |version: &str| {
            let tmp = dir.path().join("replacement");
            std::fs::write(&tmp, format!("#!/bin/sh\n[ \"$1\" = --version ] && [ \"$CODEX_HOME\" = owner ] && [ -z \"$SECRET\" ] && echo codex-cli {version}\n")).unwrap();
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(tmp, &exe).unwrap();
        };
        install("0.179.0-beta.1");
        let env = Env {
            vars: vec![("CODEX_HOME".into(), "owner".into()), ("SECRET".into(), "hidden".into())],
            home: None,
        };
        let sandbox = Sandbox::new(dir.path().to_owned(), Default::default()).unwrap();
        let entry = HarnessEntry::Codex(plugin_config::LaunchHeld {
            command: Some(exe.display().to_string()),
            ..Default::default()
        });
        let driver = driver_for("other", &entry, &env, &sandbox);
        assert!(driver.traits().needs_shell);
        let target = ExternalTarget {
            profile: "other".into(),
            cwd: dir.path().to_owned(),
            mode: EffectiveMode {
                runtime: Auto,
                interaction: InteractionMode::Plan,
                requested: None,
                fallback: false,
            },
        };
        assert!(driver.probe(&target).await.is_err());
        install("0.179.0");
        driver.probe(&target).await.unwrap();
    }
}
