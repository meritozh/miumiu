use anyhow::{bail, Context};
use miumiu_contracts::{
    McpHttpConfig, McpServerConfig, McpStdioConfig, PluginCwdBoundary, PluginProcessContext,
};
use miumiu_storage_contracts::skills::SkillPackage;
use plugin_feature_skills::load_agent_plugin_skill;
use reqwest::header::{HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const AGENT_PLUGINS_VERSION: &str = "1.0.0";
pub const PLUGIN_SCHEMA_V1: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
pub const MCP_SCHEMA_V1: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPlugin {
    pub instance_id: String,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub root_path: String,
    pub data_path: String,
    pub skill_ids: Vec<String>,
    pub mcp_server_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginLoadDiagnostic {
    pub path: String,
    pub plugin: Option<String>,
    pub component: String,
    pub error: String,
}

#[derive(Debug, Clone, Default)]
pub struct PluginLoadReport {
    pub plugins: Vec<AgentPlugin>,
    pub skills: Vec<SkillPackage>,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub diagnostics: Vec<PluginLoadDiagnostic>,
}

#[derive(Debug)]
struct ValidatedManifest {
    name: String,
    version: Option<String>,
    description: Option<String>,
}

#[derive(Debug)]
struct StablePluginLocator {
    /// The absolute configured path, with filesystem-significant `..`
    /// components intact. Canonicalizing this path must follow the operating
    /// system's symlink traversal semantics.
    live: PathBuf,
    /// A stable, unresolved spelling used only for installation identity.
    /// Redundant `.` components are removed, but `..` is deliberately kept
    /// because the preceding component may be a symlink.
    identity: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginLoadMode {
    Runtime,
    Inspect,
}

/// Load exact Agent Plugin directory paths. Relative paths are resolved against
/// `locator_base`, while the unresolved installation locator is used to derive
/// stable per-instance data storage across in-place package updates.
pub fn load_plugin_paths(
    paths: &[String],
    locator_base: &Path,
    plugin_data_root: &Path,
) -> PluginLoadReport {
    load_plugin_paths_with_mode(
        paths,
        locator_base,
        plugin_data_root,
        PluginLoadMode::Runtime,
    )
}

/// Inspect exact Agent Plugin directory paths without creating PLUGIN_DATA or
/// package-requested working directories. The returned MCP configurations are
/// validation results for inventory display and must not be connected; runtime
/// activation must call [`load_plugin_paths`] to revalidate filesystem state.
pub fn inspect_plugin_paths(
    paths: &[String],
    locator_base: &Path,
    plugin_data_root: &Path,
) -> PluginLoadReport {
    load_plugin_paths_with_mode(
        paths,
        locator_base,
        plugin_data_root,
        PluginLoadMode::Inspect,
    )
}

fn load_plugin_paths_with_mode(
    paths: &[String],
    locator_base: &Path,
    plugin_data_root: &Path,
    mode: PluginLoadMode,
) -> PluginLoadReport {
    let mut report = PluginLoadReport::default();
    let data_root = if mode == PluginLoadMode::Inspect {
        match plugin_data_root_for_mode(plugin_data_root, mode) {
            Ok(root) => Some(root),
            Err(error) => {
                report.diagnostics.push(PluginLoadDiagnostic {
                    path: plugin_data_root.to_string_lossy().to_string(),
                    plugin: None,
                    component: "plugin-data".to_string(),
                    error: format!("persistent plugin data root is unavailable: {error:#}"),
                });
                None
            }
        }
    } else {
        None
    };

    let mut seen_locators = HashSet::new();
    let mut seen_instances = HashMap::<String, PathBuf>::new();
    for configured_path in paths {
        let locator = match stable_absolute_locator(configured_path, locator_base) {
            Ok(locator) => locator,
            Err(error) => {
                report.diagnostics.push(PluginLoadDiagnostic {
                    path: configured_path.clone(),
                    plugin: None,
                    component: "plugin".to_string(),
                    error: error.to_string(),
                });
                continue;
            }
        };
        if !seen_locators.insert(locator.identity.clone()) {
            report.diagnostics.push(PluginLoadDiagnostic {
                path: locator.live.to_string_lossy().to_string(),
                plugin: None,
                component: "plugin".to_string(),
                error: "duplicate configured plugin path ignored".to_string(),
            });
            continue;
        }

        let instance_id = plugin_instance_id(&locator.identity);
        if let Some(existing) = seen_instances.insert(instance_id.clone(), locator.identity.clone())
        {
            report.diagnostics.push(PluginLoadDiagnostic {
                path: locator.live.to_string_lossy().to_string(),
                plugin: None,
                component: "plugin".to_string(),
                error: format!(
                    "plugin instance identifier collides with {}",
                    existing.display()
                ),
            });
            continue;
        }

        if let Err(error) = load_one_plugin(
            &locator.live,
            &instance_id,
            plugin_data_root,
            data_root.as_deref(),
            mode,
            &mut report,
        ) {
            report.diagnostics.push(PluginLoadDiagnostic {
                path: locator.live.to_string_lossy().to_string(),
                plugin: None,
                component: "manifest".to_string(),
                error: format!("{error:#}"),
            });
        }
    }

    disambiguate_skill_invocations(&mut report.skills);
    neutralize_diagnostics(&mut report.diagnostics);

    report
}

fn load_one_plugin(
    locator: &Path,
    instance_id: &str,
    plugin_data_root: &Path,
    data_root: Option<&Path>,
    mode: PluginLoadMode,
    report: &mut PluginLoadReport,
) -> anyhow::Result<()> {
    let root = std::fs::canonicalize(locator)
        .with_context(|| format!("failed to resolve plugin root {}", locator.display()))?;
    if !root.is_dir() {
        bail!("plugin root does not resolve to a directory");
    }

    let manifest_path = contained_regular_file(&root.join("plugin.json"), &root)
        .context("invalid root plugin.json")?;
    let raw = std::fs::read_to_string(&manifest_path)?;
    let manifest = validate_manifest(&raw, &manifest_path, &mut report.diagnostics)?;

    let mut skill_ids = Vec::new();
    let mut loaded_skills =
        load_plugin_skills(&root, &manifest.name, instance_id, &mut report.diagnostics);
    skill_ids.extend(loaded_skills.iter().map(|skill| skill.id.clone()));

    let intended_data_root = match data_root {
        Some(data_root) => data_root.to_path_buf(),
        None => absolute_plugin_data_root(plugin_data_root)?,
    };
    let intended_data_path = intended_data_root.join(instance_id);

    let loaded_servers = load_plugin_mcp(
        &root,
        plugin_data_root,
        &intended_data_path,
        &manifest.name,
        instance_id,
        mode,
        &mut report.diagnostics,
    );
    let mcp_server_ids = loaded_servers.keys().cloned().collect::<Vec<_>>();

    report.skills.append(&mut loaded_skills);
    for (name, config) in loaded_servers {
        report.mcp_servers.insert(name, config);
    }
    report.plugins.push(AgentPlugin {
        instance_id: instance_id.to_string(),
        name: manifest.name,
        version: manifest.version,
        description: manifest.description,
        root_path: root.to_string_lossy().to_string(),
        data_path: intended_data_path.to_string_lossy().to_string(),
        skill_ids,
        mcp_server_ids,
    });
    Ok(())
}

fn validate_manifest(
    raw: &str,
    path: &Path,
    diagnostics: &mut Vec<PluginLoadDiagnostic>,
) -> anyhow::Result<ValidatedManifest> {
    let value: Value = serde_json::from_str(raw).context("plugin.json is not valid JSON")?;
    let object = value
        .as_object()
        .context("plugin.json must contain a top-level object")?;
    let allowed = BTreeSet::from([
        "$schema",
        "name",
        "version",
        "description",
        "author",
        "homepage",
        "repository",
        "license",
        "keywords",
        "extensions",
    ]);
    for key in object.keys().filter(|key| !allowed.contains(key.as_str())) {
        diagnostics.push(PluginLoadDiagnostic {
            path: path.to_string_lossy().to_string(),
            plugin: object
                .get("name")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            component: "manifest".to_string(),
            error: format!("unknown top-level field `{key}` ignored"),
        });
    }

    let schema = require_string(object, "$schema")?;
    if schema != PLUGIN_SCHEMA_V1 {
        bail!("unsupported Agent Plugins `$schema`; only v1.0.0 is supported");
    }
    let name = require_string(object, "name")?;
    validate_plugin_name(name)?;
    let version = optional_string(object, "version")?;
    let description = optional_string(object, "description")?;
    optional_string(object, "homepage")?;
    optional_string(object, "repository")?;
    optional_string(object, "license")?;
    validate_author(object.get("author"))?;
    validate_keywords(object.get("keywords"))?;

    if let Some(extensions) = object.get("extensions") {
        if !extensions.is_object() {
            diagnostics.push(PluginLoadDiagnostic {
                path: path.to_string_lossy().to_string(),
                plugin: Some(name.to_string()),
                component: "manifest".to_string(),
                error: "non-object `extensions` field ignored".to_string(),
            });
        }
        // MiuMiu implements no client-extension namespace. Per the standard,
        // unimplemented namespaces and their values are ignored unvalidated.
    }

    Ok(ValidatedManifest {
        name: name.to_string(),
        version: version.map(ToString::to_string),
        description: description.map(ToString::to_string),
    })
}

fn validate_plugin_name(name: &str) -> anyhow::Result<()> {
    let len = name.chars().count();
    if !(1..=64).contains(&len)
        || name.contains("--")
        || name.contains("..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-.".contains(&byte))
        || !name
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
        || !name
            .as_bytes()
            .last()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
    {
        bail!("plugin `name` does not satisfy Agent Plugins v1 naming constraints");
    }
    Ok(())
}

fn validate_author(value: Option<&Value>) -> anyhow::Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let object = value
        .as_object()
        .context("plugin `author` must be an object")?;
    let allowed = ["name", "email", "url"];
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        bail!("plugin `author` contains unknown field `{key}`");
    }
    for key in allowed {
        optional_string(object, key)?;
    }
    Ok(())
}

fn validate_keywords(value: Option<&Value>) -> anyhow::Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let values = value
        .as_array()
        .context("plugin `keywords` must be an array")?;
    if values.iter().any(|value| !value.is_string()) {
        bail!("plugin `keywords` entries must be strings");
    }
    Ok(())
}

fn load_plugin_skills(
    root: &Path,
    plugin_name: &str,
    instance_id: &str,
    diagnostics: &mut Vec<PluginLoadDiagnostic>,
) -> Vec<SkillPackage> {
    let Some(skills_dir) =
        fixed_component_directory(root, "skills", plugin_name, "skills", diagnostics)
    else {
        return Vec::new();
    };
    let entries = match sorted_directory_entries(&skills_dir) {
        Ok((entries, errors)) => {
            for error in errors {
                diagnostics.push(plugin_diagnostic(
                    &skills_dir,
                    plugin_name,
                    "skill",
                    format!("failed to read one skill directory entry: {error}"),
                ));
            }
            entries
        }
        Err(error) => {
            diagnostics.push(plugin_diagnostic(&skills_dir, plugin_name, "skills", error));
            return Vec::new();
        }
    };

    let mut packages = Vec::new();
    for entry in entries {
        let skill_md = entry.join("SKILL.md");
        if std::fs::symlink_metadata(&skill_md).is_err() {
            continue;
        }
        match load_agent_plugin_skill(&entry, root, plugin_name, instance_id) {
            Ok((package, script_diagnostics)) => {
                for error in script_diagnostics {
                    diagnostics.push(plugin_diagnostic(
                        &entry,
                        plugin_name,
                        "skill-script",
                        error,
                    ));
                }
                packages.push(package);
            }
            Err(error) => diagnostics.push(plugin_diagnostic(&entry, plugin_name, "skill", error)),
        }
    }
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    packages
}

fn disambiguate_skill_invocations(skills: &mut [SkillPackage]) {
    let mut counts = HashMap::<String, usize>::new();
    for skill in skills.iter() {
        *counts.entry(skill.invocation_name.clone()).or_default() += 1;
    }
    for skill in skills {
        if counts
            .get(&skill.invocation_name)
            .copied()
            .unwrap_or_default()
            > 1
        {
            let instance = skill.id.split('.').next().unwrap_or(&skill.id);
            skill.invocation_name = format!(
                "{}@{}",
                skill.invocation_name,
                &instance[..instance.len().min(8)]
            );
        }
    }
}

fn load_plugin_mcp(
    root: &Path,
    plugin_data_root: &Path,
    intended_data_path: &Path,
    plugin_name: &str,
    instance_id: &str,
    mode: PluginLoadMode,
    diagnostics: &mut Vec<PluginLoadDiagnostic>,
) -> BTreeMap<String, McpServerConfig> {
    let mcp_path = root.join("mcp.json");
    let metadata = match std::fs::symlink_metadata(&mcp_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(error) => {
            diagnostics.push(plugin_diagnostic(&mcp_path, plugin_name, "mcp", error));
            return BTreeMap::new();
        }
    };
    if !metadata.is_file() && !metadata.file_type().is_symlink() {
        diagnostics.push(plugin_diagnostic(
            &mcp_path,
            plugin_name,
            "mcp",
            "mcp.json does not resolve to a regular file",
        ));
        return BTreeMap::new();
    }
    let mcp_path = match contained_regular_file(&mcp_path, root) {
        Ok(path) => path,
        Err(error) => {
            diagnostics.push(plugin_diagnostic(&mcp_path, plugin_name, "mcp", error));
            return BTreeMap::new();
        }
    };
    let raw = match std::fs::read_to_string(&mcp_path) {
        Ok(raw) => raw,
        Err(error) => {
            diagnostics.push(plugin_diagnostic(&mcp_path, plugin_name, "mcp", error));
            return BTreeMap::new();
        }
    };
    let document: Value = match serde_json::from_str(&raw) {
        Ok(document) => document,
        Err(error) => {
            diagnostics.push(plugin_diagnostic(
                &mcp_path,
                plugin_name,
                "mcp",
                format!("mcp.json is not valid JSON: {error}"),
            ));
            return BTreeMap::new();
        }
    };
    let object = match validate_mcp_document(&document) {
        Ok(object) => object,
        Err(error) => {
            diagnostics.push(plugin_diagnostic(&mcp_path, plugin_name, "mcp", error));
            return BTreeMap::new();
        }
    };

    let servers = object["mcpServers"].as_object().expect("validated object");
    let mut names = servers.keys().cloned().collect::<Vec<_>>();
    names.sort();
    let mut loaded = BTreeMap::new();
    let mut runtime_data_path: Option<Option<PathBuf>> = None;
    for server_name in names {
        let value = &servers[&server_name];
        let is_stdio = value
            .as_object()
            .and_then(|server| server.get("type"))
            .and_then(Value::as_str)
            == Some("stdio");
        if is_stdio && mode == PluginLoadMode::Runtime && runtime_data_path.is_none() {
            runtime_data_path = Some(
                plugin_data_root_for_mode(plugin_data_root, mode)
                    .and_then(|data_root| prepare_plugin_data_directory(&data_root, instance_id))
                    .map_err(|error| {
                        diagnostics.push(plugin_diagnostic(
                            intended_data_path,
                            plugin_name,
                            "plugin-data",
                            format!("persistent plugin data root is unavailable: {error:#}"),
                        ));
                    })
                    .ok(),
            );
        }
        let data_path = match mode {
            PluginLoadMode::Inspect if is_stdio => Some(intended_data_path),
            PluginLoadMode::Runtime if is_stdio => runtime_data_path
                .as_ref()
                .and_then(|data_path| data_path.as_deref()),
            _ => None,
        };
        match parse_mcp_server(value, root, data_path, mode) {
            Ok(Some(config)) => {
                let connection_id = plugin_connection_id(instance_id, &server_name);
                loaded.insert(connection_id, config);
            }
            Ok(None) => diagnostics.push(plugin_diagnostic(
                &mcp_path,
                plugin_name,
                "mcp-server",
                format!(
                    "server `{server_name}` uses legacy SSE, which this client does not support"
                ),
            )),
            Err(error) => diagnostics.push(plugin_diagnostic(
                &mcp_path,
                plugin_name,
                "mcp-server",
                format!("server `{server_name}`: {error}"),
            )),
        }
    }
    loaded
}

fn validate_mcp_document(document: &Value) -> anyhow::Result<&Map<String, Value>> {
    let object = document
        .as_object()
        .context("mcp.json must contain a top-level object")?;
    let allowed = ["$schema", "mcpServers"];
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        bail!("mcp.json contains unknown top-level field `{key}`");
    }
    let schema = require_string(object, "$schema")?;
    if schema != MCP_SCHEMA_V1 {
        bail!("mcp.json targets an unsupported or mismatched Agent Plugins version");
    }
    if !object.get("mcpServers").is_some_and(Value::is_object) {
        bail!("mcp.json `mcpServers` is required and must be an object");
    }
    Ok(object)
}

fn parse_mcp_server(
    value: &Value,
    root: &Path,
    data_path: Option<&Path>,
    mode: PluginLoadMode,
) -> anyhow::Result<Option<McpServerConfig>> {
    let object = value
        .as_object()
        .context("server configuration must be an object")?;
    match require_string(object, "type")? {
        "stdio" => {
            let data_path = data_path.context("persistent PLUGIN_DATA is unavailable")?;
            parse_stdio_server(object, root, data_path, mode)
                .map(McpServerConfig::Stdio)
                .map(Some)
        }
        "streamable-http" => parse_http_server(object)
            .map(McpServerConfig::StreamableHttp)
            .map(Some),
        "sse" => {
            parse_http_server(object)?;
            Ok(None)
        }
        other => bail!("unsupported MCP transport type `{other}`"),
    }
}

fn parse_stdio_server(
    object: &Map<String, Value>,
    root: &Path,
    data_path: &Path,
    mode: PluginLoadMode,
) -> anyhow::Result<McpStdioConfig> {
    reject_unknown_fields(object, &["type", "command", "args", "env", "cwd"])?;
    let command = require_string(object, "command")?;
    let command = resolve_command(command, root)?;
    let args = optional_string_array(object, "args")?
        .into_iter()
        .map(|value| expand_placeholders(&value, root, data_path))
        .collect();
    let mut env = optional_string_map(object, "env")?;
    if env.keys().any(|key| reserved_plugin_env_name(key)) {
        bail!("stdio `env` must not define PLUGIN_ROOT or PLUGIN_DATA");
    }
    for value in env.values_mut() {
        *value = expand_placeholders(value, root, data_path);
    }
    let (cwd, cwd_boundary) = match optional_string(object, "cwd")? {
        Some(value) => {
            let boundary = if value == "${PLUGIN_DATA}" || value.starts_with("${PLUGIN_DATA}/") {
                PluginCwdBoundary::Data
            } else {
                PluginCwdBoundary::Root
            };
            (
                resolve_cwd_for_mode(value, root, data_path, mode)?,
                boundary,
            )
        }
        None => (root.to_path_buf(), PluginCwdBoundary::Root),
    };
    Ok(McpStdioConfig {
        command,
        args,
        env,
        cwd: Some(cwd.to_string_lossy().to_string()),
        plugin: Some(PluginProcessContext {
            root: root.to_string_lossy().to_string(),
            data: data_path.to_string_lossy().to_string(),
            cwd_boundary,
        }),
    })
}

fn parse_http_server(object: &Map<String, Value>) -> anyhow::Result<McpHttpConfig> {
    reject_unknown_fields(object, &["type", "url", "headers"])?;
    let url = require_string(object, "url")?;
    validate_remote_url(url)?;
    let mut headers = optional_string_map(object, "headers")?;
    let mut names = HashSet::new();
    for (name, value) in &headers {
        HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("invalid HTTP header name `{name}`"))?;
        HeaderValue::from_str(value)
            .with_context(|| format!("invalid HTTP header value for `{name}`"))?;
        if !names.insert(name.to_ascii_lowercase()) {
            bail!("duplicate case-insensitive HTTP header name `{name}`");
        }
    }
    // The portable values are lower precedence than headers generated by the
    // HTTP/MCP client. Removing collisions here prevents reqwest/rmcp builder
    // order from allowing package data to override protocol-owned values.
    headers.retain(|name, _| !client_owned_http_header(name));
    Ok(McpHttpConfig {
        url: url.to_string(),
        headers,
    })
}

fn client_owned_http_header(name: &str) -> bool {
    [
        "accept",
        "content-length",
        "content-type",
        "host",
        "last-event-id",
        "mcp-protocol-version",
        "mcp-session-id",
    ]
    .iter()
    .any(|owned| name.eq_ignore_ascii_case(owned))
}

fn validate_remote_url(raw: &str) -> anyhow::Result<()> {
    let url = reqwest::Url::parse(raw).context("MCP URL must be absolute HTTP or HTTPS")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("MCP URL must not contain user information");
    }
    if url.fragment().is_some() {
        bail!("MCP URL must not contain a fragment");
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_url(&url) => Ok(()),
        "http" => bail!("non-loopback MCP URL must use HTTPS"),
        _ => bail!("MCP URL must use HTTP or HTTPS"),
    }
}

fn is_loopback_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn resolve_command(command: &str, root: &Path) -> anyhow::Result<String> {
    if command.is_empty() {
        bail!("stdio `command` must not be empty");
    }
    if let Some(relative) = command.strip_prefix("./") {
        let path = contained_regular_file(&root.join(relative), root)?;
        return Ok(path.to_string_lossy().to_string());
    }
    if command.contains('/')
        || (cfg!(windows) && command.contains('\\'))
        || command == "."
        || command == ".."
    {
        bail!("stdio `command` must be one bare executable token or a `./` path");
    }
    Ok(command.to_string())
}

#[cfg(test)]
fn resolve_cwd(value: &str, root: &Path, data_path: &Path) -> anyhow::Result<PathBuf> {
    resolve_cwd_for_mode(value, root, data_path, PluginLoadMode::Runtime)
}

fn resolve_cwd_for_mode(
    value: &str,
    root: &Path,
    data_path: &Path,
    mode: PluginLoadMode,
) -> anyhow::Result<PathBuf> {
    let (base, relative, create) = if value.starts_with("./") {
        (root, true, false)
    } else if value == "${PLUGIN_ROOT}" || value.starts_with("${PLUGIN_ROOT}/") {
        (root, false, false)
    } else if value == "${PLUGIN_DATA}" || value.starts_with("${PLUGIN_DATA}/") {
        (data_path, false, true)
    } else {
        bail!("stdio `cwd` must start with ./, ${{PLUGIN_ROOT}}, or ${{PLUGIN_DATA}}");
    };
    let expanded = expand_placeholders(value, root, data_path);
    let candidate = if relative {
        let expanded = Path::new(&expanded);
        let relative = expanded
            .strip_prefix(Path::new("."))
            .context("stdio `cwd` is not plugin-relative after expansion")?;
        safe_join(base, relative)?
    } else {
        let expanded = PathBuf::from(expanded);
        let suffix = expanded
            .strip_prefix(base)
            .context("stdio `cwd` escapes its declared placeholder root")?;
        safe_join(base, suffix)?
    };
    if create && mode == PluginLoadMode::Runtime {
        create_contained_directory(base, &candidate)?;
    }
    if create && mode == PluginLoadMode::Inspect && !candidate.exists() {
        return Ok(candidate);
    }
    let candidate = std::fs::canonicalize(&candidate)?;
    let base = std::fs::canonicalize(base)?;
    if !candidate.starts_with(&base) || !candidate.is_dir() {
        bail!("stdio `cwd` does not resolve to a directory inside its allowed root");
    }
    Ok(candidate)
}

fn create_contained_directory(base: &Path, candidate: &Path) -> anyhow::Result<()> {
    let canonical_base = std::fs::canonicalize(base)?;
    let mut existing = candidate;
    while std::fs::symlink_metadata(existing)
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        existing = existing
            .parent()
            .context("PLUGIN_DATA cwd has no existing ancestor")?;
    }
    let canonical_existing = std::fs::canonicalize(existing)?;
    if !canonical_existing.starts_with(&canonical_base) || !canonical_existing.is_dir() {
        bail!("stdio `cwd` resolves outside PLUGIN_DATA");
    }
    std::fs::create_dir_all(candidate)?;
    let canonical_candidate = std::fs::canonicalize(candidate)?;
    if !canonical_candidate.starts_with(&canonical_base) || !canonical_candidate.is_dir() {
        bail!("stdio `cwd` resolves outside PLUGIN_DATA");
    }
    Ok(())
}

fn expand_placeholders(value: &str, root: &Path, data_path: &Path) -> String {
    const ROOT: &str = "${PLUGIN_ROOT}";
    const DATA: &str = "${PLUGIN_DATA}";
    let root = root.to_string_lossy();
    let data = data_path.to_string_lossy();
    let mut output = String::with_capacity(value.len());
    let mut offset = 0;
    while offset < value.len() {
        let rest = &value[offset..];
        if rest.starts_with(ROOT) {
            output.push_str(&root);
            offset += ROOT.len();
        } else if rest.starts_with(DATA) {
            output.push_str(&data);
            offset += DATA.len();
        } else {
            let character = rest.chars().next().expect("non-empty suffix");
            output.push(character);
            offset += character.len_utf8();
        }
    }
    output
}

fn plugin_data_root_for_mode(path: &Path, mode: PluginLoadMode) -> anyhow::Result<PathBuf> {
    let path = absolute_plugin_data_root(path)?;
    if mode == PluginLoadMode::Inspect {
        return Ok(path);
    }

    std::fs::create_dir_all(&path).with_context(|| {
        format!(
            "failed to create persistent plugin data root {}",
            path.display()
        )
    })?;
    let canonical = std::fs::canonicalize(&path).with_context(|| {
        format!(
            "failed to resolve persistent plugin data root {}",
            path.display()
        )
    })?;
    if !canonical.is_dir() {
        bail!("persistent plugin data root does not resolve to a directory");
    }
    Ok(canonical)
}

fn absolute_plugin_data_root(path: &Path) -> anyhow::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn prepare_plugin_data_directory(root: &Path, instance_id: &str) -> anyhow::Result<PathBuf> {
    let canonical_root = std::fs::canonicalize(root)?;
    if canonical_root != root || !canonical_root.is_dir() {
        bail!("client plugin data root is not a canonical directory");
    }

    let candidate = canonical_root.join(instance_id);
    match std::fs::create_dir(&candidate) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "failed to create persistent plugin data directory {}",
                    candidate.display()
                )
            });
        }
    }

    // Use symlink_metadata so even an alias to another in-root directory is
    // rejected. PLUGIN_DATA is an owned, per-instance directory, not an
    // arbitrary path the package may redirect.
    let metadata = std::fs::symlink_metadata(&candidate)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        bail!("PLUGIN_DATA must be a real directory directly beneath the client plugin data root");
    }
    let canonical_candidate = std::fs::canonicalize(&candidate)?;
    if canonical_candidate != candidate
        || canonical_candidate.parent() != Some(canonical_root.as_path())
    {
        bail!("PLUGIN_DATA must be a real directory directly beneath the client plugin data root");
    }
    prove_directory_writable(&canonical_candidate)?;
    Ok(canonical_candidate)
}

fn prove_directory_writable(path: &Path) -> anyhow::Result<()> {
    static PROBE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    // create_new prevents overwriting any user file even if a name happens to
    // collide. A bounded retry handles stale probes left by an interrupted
    // process without turning this into an unbounded directory scan.
    for _ in 0..16 {
        let sequence = PROBE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let probe = path.join(format!(
            ".miumiu-plugin-data-write-probe-{}-{sequence}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => {
                drop(file);
                std::fs::remove_file(&probe).with_context(|| {
                    format!(
                        "PLUGIN_DATA write probe could not be removed from {}",
                        path.display()
                    )
                })?;
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("PLUGIN_DATA is not writable: {}", path.display()));
            }
        }
    }
    bail!("PLUGIN_DATA writability probe could not reserve a collision-free file")
}

fn stable_absolute_locator(configured: &str, base: &Path) -> anyhow::Result<StablePluginLocator> {
    if configured.is_empty() {
        bail!("plugin path must not be empty");
    }
    let base = if base.is_absolute() {
        base.to_path_buf()
    } else {
        std::env::current_dir()?.join(base)
    };
    let path = Path::new(configured);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    if !joined.is_absolute() {
        bail!("resolved plugin locator is not absolute");
    }
    Ok(StablePluginLocator {
        identity: stable_locator_identity(&joined),
        live: joined,
    })
}

fn stable_locator_identity(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            // Do not fold `segment/..`: `segment` may be a symlink, in which
            // case the operating system resolves `..` from the symlink target.
            Component::ParentDir => normalized.push(component.as_os_str()),
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    normalized
}

fn safe_join(base: &Path, suffix: &Path) -> anyhow::Result<PathBuf> {
    let mut joined = base.to_path_buf();
    for component in suffix.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => joined.push(segment),
            Component::ParentDir => {
                if joined == base || !joined.pop() || !joined.starts_with(base) {
                    bail!("path escapes its allowed root");
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                bail!("path suffix must be relative");
            }
        }
    }
    Ok(joined)
}

fn plugin_instance_id(locator: &Path) -> String {
    let hash = blake3::hash(locator.to_string_lossy().as_bytes());
    hash.to_hex().to_string()
}

fn plugin_connection_id(instance_id: &str, server_name: &str) -> String {
    let server_hash = blake3::hash(server_name.as_bytes());
    format!("plugin.{instance_id}.{}", server_hash.to_hex())
}

fn contained_regular_file(path: &Path, root: &Path) -> anyhow::Result<PathBuf> {
    let path = std::fs::canonicalize(path)?;
    if !path.starts_with(root) || !path.is_file() {
        bail!(
            "{} does not resolve to a regular file inside the plugin root",
            path.display()
        );
    }
    Ok(path)
}

fn fixed_component_directory(
    root: &Path,
    name: &str,
    plugin_name: &str,
    component: &str,
    diagnostics: &mut Vec<PluginLoadDiagnostic>,
) -> Option<PathBuf> {
    let path = root.join(name);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            diagnostics.push(plugin_diagnostic(&path, plugin_name, component, error));
            return None;
        }
    };
    if !metadata.is_dir() && !metadata.file_type().is_symlink() {
        diagnostics.push(plugin_diagnostic(
            &path,
            plugin_name,
            component,
            format!("{name} does not resolve to a directory"),
        ));
        return None;
    }
    match std::fs::canonicalize(&path) {
        Ok(path) if path.starts_with(root) && path.is_dir() => Some(path),
        Ok(_) => {
            diagnostics.push(plugin_diagnostic(
                &path,
                plugin_name,
                component,
                format!("{name} resolves outside the plugin root"),
            ));
            None
        }
        Err(error) => {
            diagnostics.push(plugin_diagnostic(&path, plugin_name, component, error));
            None
        }
    }
}

fn sorted_directory_entries(path: &Path) -> anyhow::Result<(Vec<PathBuf>, Vec<String>)> {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    for entry in std::fs::read_dir(path)? {
        match entry {
            Ok(entry) => entries.push(entry.path()),
            Err(error) => errors.push(error.to_string()),
        }
    }
    entries.sort();
    Ok((entries, errors))
}

fn require_string<'a>(object: &'a Map<String, Value>, key: &str) -> anyhow::Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("`{key}` is required and must be a string"))
}

fn optional_string<'a>(
    object: &'a Map<String, Value>,
    key: &str,
) -> anyhow::Result<Option<&'a str>> {
    object
        .get(key)
        .map(|value| {
            value
                .as_str()
                .with_context(|| format!("`{key}` must be a string"))
        })
        .transpose()
}

fn optional_string_array(object: &Map<String, Value>, key: &str) -> anyhow::Result<Vec<String>> {
    let Some(value) = object.get(key) else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .with_context(|| format!("`{key}` must be an array"))?;
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(ToString::to_string)
                .with_context(|| format!("`{key}` entries must be strings"))
        })
        .collect()
}

fn optional_string_map(
    object: &Map<String, Value>,
    key: &str,
) -> anyhow::Result<HashMap<String, String>> {
    let Some(value) = object.get(key) else {
        return Ok(HashMap::new());
    };
    let values = value
        .as_object()
        .with_context(|| format!("`{key}` must be an object"))?;
    values
        .iter()
        .map(|(name, value)| {
            value
                .as_str()
                .map(|value| (name.clone(), value.to_string()))
                .with_context(|| format!("`{key}` values must be strings"))
        })
        .collect()
}

fn reject_unknown_fields(object: &Map<String, Value>, allowed: &[&str]) -> anyhow::Result<()> {
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        bail!("unknown field `{key}`");
    }
    Ok(())
}

#[cfg(windows)]
fn reserved_plugin_env_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("PLUGIN_ROOT") || name.eq_ignore_ascii_case("PLUGIN_DATA")
}

#[cfg(not(windows))]
fn reserved_plugin_env_name(name: &str) -> bool {
    name == "PLUGIN_ROOT" || name == "PLUGIN_DATA"
}

fn plugin_diagnostic(
    path: &Path,
    plugin: &str,
    component: &str,
    error: impl ToString,
) -> PluginLoadDiagnostic {
    PluginLoadDiagnostic {
        path: path.to_string_lossy().to_string(),
        plugin: Some(plugin.to_string()),
        component: component.to_string(),
        error: error.to_string(),
    }
}

fn neutralize_diagnostics(diagnostics: &mut [PluginLoadDiagnostic]) {
    for diagnostic in diagnostics {
        diagnostic.path = neutralize_control_characters(&diagnostic.path);
        diagnostic.plugin = diagnostic
            .plugin
            .as_deref()
            .map(neutralize_control_characters);
        diagnostic.component = neutralize_control_characters(&diagnostic.component);
        diagnostic.error = neutralize_control_characters(&diagnostic.error);
    }
}

fn neutralize_control_characters(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}' => {
                output.push_str(&format!("\\u{{{:04X}}}", character as u32));
            }
            _ => output.push(character),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_file(path: &Path, contents: impl AsRef<[u8]>) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn write_manifest(root: &Path, name: &str) {
        write_file(
            &root.join("plugin.json"),
            serde_json::json!({
                "$schema": PLUGIN_SCHEMA_V1,
                "name": name,
            })
            .to_string(),
        );
    }

    fn write_skill(root: &Path, directory_name: &str, declared_name: &str) {
        write_file(
            &root.join("skills").join(directory_name).join("SKILL.md"),
            format!(
                "---\nname: {declared_name}\ndescription: Use this skill in plugin loader tests.\n---\n\n# {declared_name}\n"
            ),
        );
    }

    fn write_mcp(root: &Path, servers: Value) {
        write_file(
            &root.join("mcp.json"),
            serde_json::json!({
                "$schema": MCP_SCHEMA_V1,
                "mcpServers": servers,
            })
            .to_string(),
        );
    }

    fn load(root: &Path, data_root: &Path) -> PluginLoadReport {
        load_plugin_paths(
            &[root.to_string_lossy().to_string()],
            root.parent().unwrap(),
            data_root,
        )
    }

    fn only_stdio(report: &PluginLoadReport) -> &McpStdioConfig {
        assert_eq!(report.mcp_servers.len(), 1);
        match report.mcp_servers.values().next().unwrap() {
            McpServerConfig::Stdio(config) => config,
            McpServerConfig::StreamableHttp(_) => panic!("expected a stdio server"),
        }
    }

    fn diagnostic_contains(report: &PluginLoadReport, component: &str, needle: &str) -> bool {
        report.diagnostics.iter().any(|diagnostic| {
            diagnostic.component == component && diagnostic.error.contains(needle)
        })
    }

    #[test]
    fn loads_valid_plugin_skill_and_stdio_runtime_context() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("portable-plugin");
        let data_root = tmp.path().join("plugin-data");
        write_manifest(&root, "portable.tools");
        write_skill(&root, "deploy", "deploy");
        write_file(&root.join("bin/server"), "test executable placeholder");
        write_mcp(
            &root,
            serde_json::json!({
                "local": {
                    "type": "stdio",
                    "command": "./bin/server",
                    "args": [
                        "--root=${PLUGIN_ROOT}",
                        "--data=${PLUGIN_DATA}",
                        "unchanged"
                    ],
                    "env": {
                        "ROOT_PATH": "${PLUGIN_ROOT}",
                        "CACHE_PATH": "${PLUGIN_DATA}/cache"
                    },
                    "cwd": "${PLUGIN_DATA}/runtime"
                }
            }),
        );

        let report = load(&root, &data_root);

        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        let plugin = &report.plugins[0];
        let canonical_root = fs::canonicalize(&root).unwrap();
        let canonical_data = fs::canonicalize(&plugin.data_path).unwrap();
        assert_eq!(plugin.name, "portable.tools");
        assert_eq!(plugin.root_path, canonical_root.to_string_lossy());
        assert_eq!(plugin.skill_ids, vec![report.skills[0].id.clone()]);
        assert_eq!(plugin.mcp_server_ids.len(), 1);
        assert_eq!(report.skills[0].name, "deploy");
        assert_eq!(
            report.skills[0].id,
            format!("{}.deploy", plugin.instance_id)
        );

        let config = only_stdio(&report);
        assert_eq!(
            config.command,
            fs::canonicalize(root.join("bin/server"))
                .unwrap()
                .to_string_lossy()
        );
        assert_eq!(
            config.args,
            vec![
                format!("--root={}", canonical_root.display()),
                format!("--data={}", canonical_data.display()),
                "unchanged".to_string(),
            ]
        );
        assert_eq!(config.env["ROOT_PATH"], canonical_root.to_string_lossy());
        assert_eq!(
            config.env["CACHE_PATH"],
            format!("{}/cache", canonical_data.display())
        );
        assert_eq!(
            config.cwd.as_deref(),
            Some(
                fs::canonicalize(canonical_data.join("runtime"))
                    .unwrap()
                    .to_string_lossy()
                    .as_ref()
            )
        );
        let process = config.plugin.as_ref().expect("plugin process context");
        assert_eq!(process.root, canonical_root.to_string_lossy());
        assert_eq!(process.data, canonical_data.to_string_lossy());
    }

    #[test]
    fn manifest_nonfatal_exceptions_are_reported_and_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("forward-compatible");
        write_file(
            &root.join("plugin.json"),
            serde_json::json!({
                "$schema": PLUGIN_SCHEMA_V1,
                "name": "forward-compatible",
                "futureField": { "opaque": true },
                "extensions": "not-an-object"
            })
            .to_string(),
        );

        let report = load(&root, &tmp.path().join("data"));

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.diagnostics.len(), 2);
        assert!(diagnostic_contains(
            &report,
            "manifest",
            "unknown top-level field `futureField` ignored"
        ));
        assert!(diagnostic_contains(
            &report,
            "manifest",
            "non-object `extensions` field ignored"
        ));
    }

    #[test]
    fn returned_diagnostics_neutralize_terminal_control_characters() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("diagnostic-controls");
        write_file(
            &root.join("plugin.json"),
            serde_json::json!({
                "$schema": PLUGIN_SCHEMA_V1,
                "name": "diagnostic-controls",
                "future\n\r\t\u{001b}\u{0085}": true
            })
            .to_string(),
        );

        let report = load(&root, &tmp.path().join("data"));
        let diagnostic = report
            .diagnostics
            .iter()
            .find(|diagnostic| diagnostic.component == "manifest")
            .expect("unknown-field diagnostic");

        assert!(!diagnostic.error.chars().any(char::is_control));
        assert!(diagnostic.error.contains("\\n\\r\\t"));
        assert!(diagnostic.error.contains("\\u{001B}"));
        assert!(diagnostic.error.contains("\\u{0085}"));
    }

    #[test]
    fn fatal_manifest_violations_block_all_plugin_components() {
        let tmp = tempfile::tempdir().unwrap();
        let cases = [
            (
                "missing-schema",
                serde_json::json!({ "name": "missing-schema" }),
            ),
            (
                "unsupported-schema",
                serde_json::json!({
                    "$schema": "https://agent-plugins.org/schemas/2.0.0/plugin.schema.json",
                    "name": "unsupported-schema"
                }),
            ),
            (
                "invalid-name",
                serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": "Invalid-Name" }),
            ),
            (
                "invalid-author",
                serde_json::json!({
                    "$schema": PLUGIN_SCHEMA_V1,
                    "name": "invalid-author",
                    "author": { "unexpected": true }
                }),
            ),
        ];
        let mut paths = Vec::new();
        for (directory, manifest) in cases {
            let root = tmp.path().join(directory);
            write_file(&root.join("plugin.json"), manifest.to_string());
            write_skill(&root, "valid-skill", "valid-skill");
            write_mcp(
                &root,
                serde_json::json!({ "server": { "type": "stdio", "command": "echo" } }),
            );
            paths.push(root.to_string_lossy().to_string());
        }

        let report = load_plugin_paths(&paths, tmp.path(), &tmp.path().join("data"));

        assert!(report.plugins.is_empty());
        assert!(report.skills.is_empty());
        assert!(report.mcp_servers.is_empty());
        assert_eq!(
            report
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.component == "manifest")
                .count(),
            4
        );
    }

    #[test]
    fn invalid_skill_isolated_from_valid_sibling_and_mcp() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("skill-isolation");
        write_manifest(&root, "skill-isolation");
        write_skill(&root, "valid-skill", "valid-skill");
        write_skill(&root, "invalid-skill", "different-name");
        write_mcp(
            &root,
            serde_json::json!({ "server": { "type": "stdio", "command": "echo" } }),
        );

        let report = load(&root, &tmp.path().join("data"));

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.skills[0].name, "valid-skill");
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(diagnostic_contains(
            &report,
            "skill",
            "must match parent directory"
        ));
    }

    #[test]
    fn invalid_mcp_envelope_leaves_skills_available() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("bad-envelope");
        write_manifest(&root, "bad-envelope");
        write_skill(&root, "valid-skill", "valid-skill");
        write_file(
            &root.join("mcp.json"),
            serde_json::json!({
                "$schema": MCP_SCHEMA_V1,
                "mcpServers": {},
                "unknown": true
            })
            .to_string(),
        );

        let report = load(&root, &tmp.path().join("data"));

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        assert!(report.mcp_servers.is_empty());
        assert!(diagnostic_contains(
            &report,
            "mcp",
            "unknown top-level field"
        ));
    }

    #[test]
    fn unavailable_data_root_isolates_only_stdio_servers() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("data-root-isolation");
        let data_root = tmp.path().join("not-a-directory");
        write_manifest(&root, "data-root-isolation");
        write_skill(&root, "valid-skill", "valid-skill");
        write_mcp(
            &root,
            serde_json::json!({
                "remote": {
                    "type": "streamable-http",
                    "url": "https://example.com/mcp"
                },
                "local": { "type": "stdio", "command": "echo" }
            }),
        );
        write_file(&data_root, "blocks directory creation");

        let report = load(&root, &data_root);

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.skills[0].name, "valid-skill");
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(matches!(
            report.mcp_servers.values().next(),
            Some(McpServerConfig::StreamableHttp(_))
        ));
        assert!(diagnostic_contains(
            &report,
            "plugin-data",
            "data root is unavailable"
        ));
        assert!(diagnostic_contains(
            &report,
            "mcp-server",
            "server `local`: persistent PLUGIN_DATA is unavailable"
        ));
    }

    #[test]
    fn inspection_does_not_create_plugin_data_or_requested_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("read-only-inspection");
        let data_root = tmp.path().join("must-not-be-created");
        write_manifest(&root, "read-only-inspection");
        write_skill(&root, "valid-skill", "valid-skill");
        write_mcp(
            &root,
            serde_json::json!({
                "local": {
                    "type": "stdio",
                    "command": "echo",
                    "cwd": "${PLUGIN_DATA}/runtime/cache"
                }
            }),
        );

        let report = inspect_plugin_paths(
            &[root.to_string_lossy().to_string()],
            root.parent().unwrap(),
            &data_root,
        );

        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(!data_root.exists());
    }

    #[test]
    fn runtime_materializes_plugin_data_only_for_stdio_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("remote-only");
        let data_root = tmp.path().join("must-stay-absent");
        write_manifest(&root, "remote-only");
        write_skill(&root, "valid-skill", "valid-skill");
        write_mcp(
            &root,
            serde_json::json!({
                "remote": {
                    "type": "streamable-http",
                    "url": "https://example.com/mcp"
                }
            }),
        );

        let empty = load_plugin_paths(&[], tmp.path(), &data_root);
        assert!(empty.diagnostics.is_empty());
        assert!(!data_root.exists());

        let report = load(&root, &data_root);

        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(!data_root.exists());
    }

    #[test]
    fn bare_command_preserves_platform_valid_executable_names() {
        let tmp = tempfile::tempdir().unwrap();

        assert_eq!(
            resolve_command("my server", tmp.path()).unwrap(),
            "my server"
        );
        #[cfg(unix)]
        assert_eq!(
            resolve_command(r"my\server", tmp.path()).unwrap(),
            r"my\server"
        );
        assert!(resolve_command("bin/server", tmp.path()).is_err());
        #[cfg(windows)]
        assert!(resolve_command(r"bin\server", tmp.path()).is_err());
    }

    #[test]
    fn invalid_and_unsupported_servers_do_not_hide_valid_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("server-isolation");
        write_manifest(&root, "server-isolation");
        write_mcp(
            &root,
            serde_json::json!({
                "valid": { "type": "stdio", "command": "echo" },
                "bad-command": { "type": "stdio", "command": "bin/echo" },
                "bad-cwd": {
                    "type": "stdio",
                    "command": "echo",
                    "cwd": "${PLUGIN_DATA}/../escape"
                },
                "reserved-env": {
                    "type": "stdio",
                    "command": "echo",
                    "env": { "PLUGIN_ROOT": "override" }
                },
                "unknown-transport": { "type": "websocket", "url": "https://example.com" },
                "legacy": { "type": "sse", "url": "https://example.com/events" }
            }),
        );

        let report = load(&root, &tmp.path().join("data"));

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(matches!(
            report.mcp_servers.values().next(),
            Some(McpServerConfig::Stdio(_))
        ));
        for server in [
            "bad-command",
            "bad-cwd",
            "reserved-env",
            "unknown-transport",
            "legacy",
        ] {
            assert!(
                diagnostic_contains(&report, "mcp-server", server),
                "missing diagnostic for {server}: {:?}",
                report.diagnostics
            );
        }
    }

    #[test]
    fn remote_url_and_header_rules_match_portable_contract() {
        for url in [
            "https://example.com/mcp",
            "http://localhost:8080/mcp",
            "http://127.0.0.1/mcp",
            "http://[::1]/mcp",
        ] {
            validate_remote_url(url).unwrap_or_else(|error| panic!("{url}: {error}"));
        }
        for url in [
            "http://example.com/mcp",
            "ftp://example.com/mcp",
            "https://user@example.com/mcp",
            "https://example.com/mcp#fragment",
            "/relative/mcp",
        ] {
            assert!(
                validate_remote_url(url).is_err(),
                "unexpectedly accepted {url}"
            );
        }

        let valid = serde_json::json!({
            "type": "streamable-http",
            "url": "https://example.com/mcp",
            "headers": {
                "X-Visible": "${PLUGIN_ROOT}",
                "X-Mode": "test"
            }
        });
        let parsed = parse_http_server(valid.as_object().unwrap()).unwrap();
        assert_eq!(parsed.headers["X-Visible"], "${PLUGIN_ROOT}");

        let protocol_owned = serde_json::json!({
            "type": "streamable-http",
            "url": "https://example.com/mcp",
            "headers": {
                "Accept": "text/plain",
                "Content-Type": "text/plain",
                "X-Visible": "kept"
            }
        });
        let parsed = parse_http_server(protocol_owned.as_object().unwrap()).unwrap();
        assert_eq!(
            parsed.headers,
            HashMap::from([("X-Visible".to_string(), "kept".to_string())])
        );

        let duplicate = serde_json::json!({
            "type": "streamable-http",
            "url": "https://example.com/mcp",
            "headers": { "X-Test": "one", "x-test": "two" }
        });
        assert!(parse_http_server(duplicate.as_object().unwrap()).is_err());

        let invalid_name = serde_json::json!({
            "type": "streamable-http",
            "url": "https://example.com/mcp",
            "headers": { "bad header": "value" }
        });
        assert!(parse_http_server(invalid_name.as_object().unwrap()).is_err());

        let invalid_value = serde_json::json!({
            "type": "streamable-http",
            "url": "https://example.com/mcp",
            "headers": { "X-Test": "line\nbreak" }
        });
        assert!(parse_http_server(invalid_value.as_object().unwrap()).is_err());
    }

    #[test]
    fn placeholder_expansion_is_exact_and_single_pass() {
        let root = Path::new("/plugins/${PLUGIN_DATA}/root");
        let data = Path::new("/state/plugin-data");

        let expanded = expand_placeholders(
            "${PLUGIN_ROOT}|${PLUGIN_DATA}|x${PLUGIN_ROOT}${PLUGIN_DATA}y|${UNKNOWN}",
            root,
            data,
        );

        assert_eq!(
            expanded,
            "/plugins/${PLUGIN_DATA}/root|/state/plugin-data|x/plugins/${PLUGIN_DATA}/root/state/plugin-datay|${UNKNOWN}"
        );
    }

    #[test]
    fn cwd_expands_every_placeholder_occurrence_before_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        let data = tmp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let data = fs::canonicalize(data).unwrap();
        let raw = "${PLUGIN_DATA}/root-copy${PLUGIN_ROOT}/data-copy${PLUGIN_DATA}";
        let expanded = expand_placeholders(raw, &root, &data);

        let resolved = resolve_cwd(raw, &root, &data).unwrap();

        assert!(!resolved.to_string_lossy().contains("${PLUGIN_"));
        assert_eq!(resolved, fs::canonicalize(PathBuf::from(expanded)).unwrap());
        assert!(resolved.starts_with(&data));
    }

    #[cfg(unix)]
    #[test]
    fn plugin_relative_cwd_stays_relative_after_placeholder_expansion() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        let data = tmp.path().join("data");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let data = fs::canonicalize(data).unwrap();
        let root_suffix = root.strip_prefix(Path::new("/")).unwrap();
        let expected = root.join(root_suffix);
        fs::create_dir_all(&expected).unwrap();

        let resolved = resolve_cwd("./${PLUGIN_ROOT}", &root, &data).unwrap();

        assert_eq!(resolved, fs::canonicalize(expected).unwrap());
        assert!(resolved.starts_with(&root));
    }

    #[test]
    fn plugin_instance_and_data_identity_survive_in_place_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("stable-plugin");
        let data_root = tmp.path().join("data");
        write_file(
            &root.join("plugin.json"),
            serde_json::json!({
                "$schema": PLUGIN_SCHEMA_V1,
                "name": "stable-plugin",
                "version": "1.0.0"
            })
            .to_string(),
        );

        let first = load_plugin_paths(&["./stable-plugin".to_string()], tmp.path(), &data_root);
        assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
        let first_plugin = &first.plugins[0];
        let sentinel = Path::new(&first_plugin.data_path).join("sentinel");
        write_file(&sentinel, "persistent");

        write_file(
            &root.join("plugin.json"),
            serde_json::json!({
                "$schema": PLUGIN_SCHEMA_V1,
                "name": "stable-plugin",
                "version": "2.0.0"
            })
            .to_string(),
        );
        let second = load_plugin_paths(&["stable-plugin/./".to_string()], tmp.path(), &data_root);
        assert!(second.diagnostics.is_empty(), "{:?}", second.diagnostics);
        let second_plugin = &second.plugins[0];

        assert_eq!(first_plugin.instance_id, second_plugin.instance_id);
        assert_eq!(first_plugin.data_path, second_plugin.data_path);
        assert_eq!(second_plugin.version.as_deref(), Some("2.0.0"));
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "persistent");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_parent_traversal_uses_os_semantics_but_keeps_instance_identity() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let alias = tmp.path().join("alias");
        let first_parent = tmp.path().join("first-parent");
        let first_plugin = first_parent.join("plugin");
        let second_parent = tmp.path().join("second-parent");
        let second_plugin = second_parent.join("plugin");
        let data_root = tmp.path().join("data");
        fs::create_dir_all(first_parent.join("inside")).unwrap();
        fs::create_dir_all(second_parent.join("inside")).unwrap();
        write_manifest(&first_plugin, "symlink-traversal");
        write_manifest(&second_plugin, "symlink-traversal");
        symlink(first_parent.join("inside"), &alias).unwrap();
        let configured = "alias/../plugin".to_string();

        let first = load_plugin_paths(std::slice::from_ref(&configured), tmp.path(), &data_root);
        assert!(first.diagnostics.is_empty(), "{:?}", first.diagnostics);
        assert_eq!(
            first.plugins[0].root_path,
            fs::canonicalize(&first_plugin).unwrap().to_string_lossy()
        );

        fs::remove_file(&alias).unwrap();
        symlink(second_parent.join("inside"), &alias).unwrap();
        let second = load_plugin_paths(&[configured], tmp.path(), &data_root);
        assert!(second.diagnostics.is_empty(), "{:?}", second.diagnostics);
        assert_eq!(
            second.plugins[0].root_path,
            fs::canonicalize(&second_plugin).unwrap().to_string_lossy()
        );
        assert_eq!(first.plugins[0].instance_id, second.plugins[0].instance_id);
        assert_eq!(first.plugins[0].data_path, second.plugins[0].data_path);
    }

    #[test]
    fn duplicate_plugin_names_keep_instance_isolated_skill_invocations() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("first-install");
        let second = tmp.path().join("second-install");
        for root in [&first, &second] {
            write_manifest(root, "same-plugin");
            write_skill(root, "deploy", "deploy");
        }

        let report = load_plugin_paths(
            &[
                first.to_string_lossy().to_string(),
                second.to_string_lossy().to_string(),
            ],
            tmp.path(),
            &tmp.path().join("data"),
        );

        assert_eq!(report.plugins.len(), 2);
        assert_eq!(report.skills.len(), 2);
        assert_ne!(report.plugins[0].instance_id, report.plugins[1].instance_id);
        assert_ne!(report.plugins[0].data_path, report.plugins[1].data_path);
        assert_ne!(report.skills[0].id, report.skills[1].id);
        assert_ne!(
            report.skills[0].invocation_name,
            report.skills[1].invocation_name
        );
        assert!(report
            .skills
            .iter()
            .all(|skill| skill.invocation_name.starts_with("same-plugin:deploy@")));
    }

    #[cfg(unix)]
    #[test]
    fn escaping_manifest_symlink_rejects_plugin() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("manifest-escape");
        fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("outside-manifest.json");
        write_file(
            &outside,
            serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": "manifest-escape" })
                .to_string(),
        );
        symlink(&outside, root.join("plugin.json")).unwrap();

        let report = load(&root, &tmp.path().join("data"));

        assert!(report.plugins.is_empty());
        assert!(report.skills.is_empty());
        assert!(report.mcp_servers.is_empty());
        assert_eq!(
            report
                .diagnostics
                .iter()
                .filter(|diagnostic| diagnostic.component == "manifest")
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn escaping_skill_and_command_symlinks_are_isolated() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("component-escape");
        write_manifest(&root, "component-escape");
        write_skill(&root, "valid-skill", "valid-skill");

        let outside_skill = tmp.path().join("outside-skill.md");
        write_file(
            &outside_skill,
            "---\nname: escaped-skill\ndescription: Must not load.\n---\n",
        );
        fs::create_dir_all(root.join("skills/escaped-skill")).unwrap();
        symlink(&outside_skill, root.join("skills/escaped-skill/SKILL.md")).unwrap();

        let outside_command = tmp.path().join("outside-command");
        write_file(&outside_command, "must not execute");
        fs::create_dir_all(root.join("bin")).unwrap();
        symlink(&outside_command, root.join("bin/escaped")).unwrap();
        write_mcp(
            &root,
            serde_json::json!({
                "valid": { "type": "stdio", "command": "echo" },
                "escaped": { "type": "stdio", "command": "./bin/escaped" }
            }),
        );

        let report = load(&root, &tmp.path().join("data"));

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.skills[0].name, "valid-skill");
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(diagnostic_contains(&report, "skill", "plugin root"));
        assert!(diagnostic_contains(&report, "mcp-server", "escaped"));
    }

    #[cfg(unix)]
    #[test]
    fn escaping_skills_directory_disables_only_that_component_type() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("skills-directory-escape");
        write_manifest(&root, "skills-directory-escape");
        let outside_skills = tmp.path().join("outside-skills");
        write_file(
            &outside_skills.join("outside-skill/SKILL.md"),
            "---\nname: outside-skill\ndescription: Must not load.\n---\n",
        );
        symlink(&outside_skills, root.join("skills")).unwrap();
        write_mcp(
            &root,
            serde_json::json!({ "valid": { "type": "stdio", "command": "echo" } }),
        );

        let report = load(&root, &tmp.path().join("data"));

        assert_eq!(report.plugins.len(), 1);
        assert!(report.skills.is_empty());
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(diagnostic_contains(
            &report,
            "skills",
            "outside the plugin root"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn plugin_data_cwd_symlink_escape_is_rejected_before_creating_outside() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugin");
        let data = tmp.path().join("plugin-data");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, data.join("escape")).unwrap();

        let error = resolve_cwd("${PLUGIN_DATA}/escape/created", &root, &data).unwrap_err();

        assert!(error.to_string().contains("outside PLUGIN_DATA"));
        assert!(!outside.join("created").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_instance_data_is_rejected_without_hiding_other_components() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("instance-data-alias");
        let data_root = tmp.path().join("plugin-data");
        write_manifest(&root, "instance-data-alias");
        write_skill(&root, "valid-skill", "valid-skill");
        write_mcp(
            &root,
            serde_json::json!({
                "remote": {
                    "type": "streamable-http",
                    "url": "https://example.com/mcp"
                },
                "local": { "type": "stdio", "command": "echo" }
            }),
        );
        fs::create_dir_all(&data_root).unwrap();
        let locator =
            stable_absolute_locator(root.to_string_lossy().as_ref(), root.parent().unwrap())
                .unwrap();
        let instance_id = plugin_instance_id(&locator.identity);
        let shared = data_root.join("shared");
        fs::create_dir_all(&shared).unwrap();
        symlink(&shared, data_root.join(&instance_id)).unwrap();

        let report = load(&root, &data_root);

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(matches!(
            report.mcp_servers.values().next(),
            Some(McpServerConfig::StreamableHttp(_))
        ));
        assert!(diagnostic_contains(
            &report,
            "plugin-data",
            "real directory directly beneath"
        ));
        assert!(diagnostic_contains(
            &report,
            "mcp-server",
            "server `local`: persistent PLUGIN_DATA is unavailable"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_instance_data_isolates_only_stdio_when_mode_bits_are_enforced() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("unwritable-instance-data");
        let data_root = tmp.path().join("plugin-data");
        write_manifest(&root, "unwritable-instance-data");
        write_skill(&root, "valid-skill", "valid-skill");
        write_mcp(
            &root,
            serde_json::json!({
                "remote": {
                    "type": "streamable-http",
                    "url": "https://example.com/mcp"
                },
                "local": { "type": "stdio", "command": "echo" }
            }),
        );
        fs::create_dir_all(&data_root).unwrap();
        let locator =
            stable_absolute_locator(root.to_string_lossy().as_ref(), root.parent().unwrap())
                .unwrap();
        let instance_id = plugin_instance_id(&locator.identity);
        let instance_data = data_root.join(instance_id);
        fs::create_dir(&instance_data).unwrap();
        fs::set_permissions(&instance_data, fs::Permissions::from_mode(0o555)).unwrap();

        // Privileged Unix users can bypass mode bits. Skip only in that
        // environment; normal CI/user accounts exercise the denial path.
        let preflight = instance_data.join("preflight");
        if let Ok(file) = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&preflight)
        {
            drop(file);
            fs::remove_file(preflight).unwrap();
            fs::set_permissions(&instance_data, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let report = load(&root, &data_root);
        fs::set_permissions(&instance_data, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.skills.len(), 1);
        assert_eq!(report.mcp_servers.len(), 1);
        assert!(matches!(
            report.mcp_servers.values().next(),
            Some(McpServerConfig::StreamableHttp(_))
        ));
        assert!(diagnostic_contains(
            &report,
            "plugin-data",
            "PLUGIN_DATA is not writable"
        ));
        assert!(diagnostic_contains(
            &report,
            "mcp-server",
            "server `local`: persistent PLUGIN_DATA is unavailable"
        ));
    }
}

// ---- nucleus Plugin wiring -------------------------------------------------

use std::sync::{Arc, OnceLock};

use miumiu_contracts::paths::RuntimePaths;
use nucleus_core::{Context as NucleusContext, Plugin, ServiceKey};
use plugin_config::AppConfig;

/// Catalog of loaded external extension packages, installed under
/// `miumiu/extensions`. Field presence mirrors the root bundle feature flags.
pub struct ExtensionCatalog {
    pub packages: Vec<AgentPlugin>,
    #[cfg(feature = "feature-skills")]
    pub skills: Vec<SkillPackage>,
    #[cfg(feature = "feature-mcp")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

/// Service key under which the [`ExtensionCatalog`] is registered.
pub const EXTENSIONS: ServiceKey<ExtensionCatalog> = ServiceKey::new("miumiu/extensions");

/// Nucleus plugin that scans configured extension-package paths and installs
/// the loaded catalog under [`EXTENSIONS`].
pub struct ExtensionCatalogPlugin;

#[async_trait::async_trait]
impl Plugin for ExtensionCatalogPlugin {
    fn name(&self) -> &str {
        "miumiu.extensions"
    }

    fn inject(&self) -> &[String] {
        static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
        DEPENDENCIES.get_or_init(|| vec!["miumiu/config".to_string(), "miumiu/paths".to_string()])
    }

    async fn apply(&self, ctx: NucleusContext) -> nucleus_core::Result<()> {
        let config = ctx.service::<AppConfig>("miumiu/config")?;
        let paths = ctx.service::<RuntimePaths>("miumiu/paths")?;
        let config_dir = Path::new(&paths.config)
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let report = load_plugin_paths(
            &config.plugins.paths,
            config_dir,
            Path::new(&paths.plugins_data_dir),
        );
        for diagnostic in &report.diagnostics {
            tracing::warn!(
                plugin = diagnostic.plugin.as_deref().unwrap_or("unknown"),
                component = %diagnostic.component,
                path = %diagnostic.path,
                "extension package diagnostic: {}",
                diagnostic.error
            );
        }
        ctx.provide_key(
            EXTENSIONS,
            Arc::new(ExtensionCatalog {
                packages: report.plugins,
                #[cfg(feature = "feature-skills")]
                skills: report.skills,
                #[cfg(feature = "feature-mcp")]
                mcp_servers: report.mcp_servers,
            }),
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// Skills feature plugin (migrated from root `src/composition/plugins.rs` in
// Phase 7c). Lives here because plugin-extensions already depends on
// plugin-feature-skills and owns the ExtensionCatalog skills list.
// ---------------------------------------------------------------------------

#[cfg(feature = "feature-skills")]
pub mod skills_plugin {
    use std::sync::OnceLock;

    use miumiu_core::FeatureScopeId;
    use nucleus_core::{Context, Error, Plugin, ServiceKey};
    use plugin_feature_skills::{
        disambiguate_skill_invocations, load_skill_roots, register_skill_tools,
    };

    use super::{ExtensionCatalogPlugin, SkillPackage};

    fn apply_error(plugin: &str, error: impl std::fmt::Display) -> Error {
        Error::ApplyFailed(plugin.to_string(), error.to_string())
    }

    /// Service key under which the loaded skill package list is registered.
    pub const SKILLS: ServiceKey<Vec<SkillPackage>> = ServiceKey::new("miumiu/skills");

    /// Nucleus plugin loading skill roots, registering skill scripts as tools,
    /// persisting the merged package list, and republishing the graph tool
    /// snapshot.
    pub struct SkillsFeaturePlugin;

    #[async_trait::async_trait]
    impl Plugin for SkillsFeaturePlugin {
        fn name(&self) -> &str {
            "miumiu.feature.skills"
        }

        fn inject(&self) -> &[String] {
            static DEPENDENCIES: OnceLock<Vec<String>> = OnceLock::new();
            DEPENDENCIES.get_or_init(|| {
                vec![
                    plugin_config::CONFIG.name().to_string(),
                    plugin_config::PATHS.name().to_string(),
                    plugin_store::STORE.name().to_string(),
                    plugin_tools::TOOLS.name().to_string(),
                    super::EXTENSIONS.name().to_string(),
                ]
            })
        }

        async fn apply(&self, ctx: Context) -> nucleus_core::Result<()> {
            let config = ctx.service_key(plugin_config::CONFIG)?;
            let paths = ctx.service_key(plugin_config::PATHS)?;
            let store = ctx.service_key(plugin_store::STORE)?;
            let tools = ctx.service_key(plugin_tools::TOOLS)?;
            let extensions = ctx.service_key(super::EXTENSIONS)?;
            let roots = if config.skills.roots.is_empty() {
                vec![paths.skills_dir.clone()]
            } else {
                config.skills.roots.clone()
            };
            let report = load_skill_roots(&roots);
            for diagnostic in &report.diagnostics {
                tracing::warn!(
                    path = %diagnostic.path,
                    "skill package diagnostic: {}",
                    diagnostic.error
                );
            }
            let mut packages = report.packages;
            packages.extend(extensions.skills.clone());
            disambiguate_skill_invocations(&mut packages);
            let registrations =
                register_skill_tools(&packages, &tools, FeatureScopeId::new(ctx.scope()))
                    .map_err(|error| apply_error(self.name(), error))?;
            if let Some(graph) = ctx.try_service_key(plugin_graph::GRAPH_RUNTIME) {
                let features = config
                    .agents
                    .default_snapshot()
                    .map_err(|error| apply_error(self.name(), error))?;
                graph
                    .engine
                    .set_tool_snapshot(
                        tools.generation(),
                        plugin_graph::graph_plugin::tool_contracts(&tools, &features)?,
                    )
                    .await;
            }
            ctx.effect_fn(move || async move {
                drop(registrations);
            });
            store
                .upsert_skill_packages(&packages)
                .await
                .map_err(|error| apply_error(self.name(), error))?;
            ctx.provide_key(SKILLS, std::sync::Arc::new(packages)).await
        }
    }
}

#[cfg(feature = "feature-skills")]
pub use skills_plugin::{SkillsFeaturePlugin, SKILLS};
