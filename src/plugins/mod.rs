use crate::skills::{load_agent_plugin_skill, SkillPackage};
use anyhow::{bail, Context};
use miumiu_contracts::mcp::{
    McpHttpConfig, McpServerConfig, McpStdioConfig, PluginCwdBoundary, PluginProcessContext,
};
use reqwest::header::{HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};

pub const AGENT_PLUGINS_VERSION: &str = "1.0.0";
pub const PLUGIN_SCHEMA_V1: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
pub const MCP_SCHEMA_V1: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

pub use miumiu_contracts::extensions::{AgentPlugin, PluginLoadDiagnostic, PluginLoadReport};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAuthor {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Deserialize)]
struct RawManifest {
    #[serde(rename = "$schema")]
    schema: String,
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    homepage: Option<String>,
    #[serde(default)]
    repository: Option<String>,
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default)]
    keywords: Option<Vec<String>>,
    #[serde(default)]
    extensions: Option<Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct RawMcpDoc {
    #[serde(rename = "$schema")]
    schema: String,
    #[serde(rename = "mcpServers")]
    mcp_servers: BTreeMap<String, Value>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum RawMcpServer {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
    Sse {
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
}

fn push_diag(
    diagnostics: &mut Vec<PluginLoadDiagnostic>,
    path: &Path,
    plugin: Option<&str>,
    component: &str,
    error: impl std::fmt::Display,
) {
    diagnostics.push(PluginLoadDiagnostic {
        path: path.to_string_lossy().to_string(),
        plugin: plugin.map(ToString::to_string),
        component: component.to_string(),
        error: error.to_string(),
    });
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
    let data_root = (mode == PluginLoadMode::Inspect)
        .then(|| {
            plugin_data_root_for_mode(plugin_data_root, mode)
                .map_err(|error| {
                    push_diag(
                        &mut report.diagnostics,
                        plugin_data_root,
                        None,
                        "plugin-data",
                        format!("persistent plugin data root is unavailable: {error:#}"),
                    );
                })
                .ok()
        })
        .flatten();

    let mut seen_locators = HashSet::new();
    let mut seen_instances = HashMap::<String, PathBuf>::new();
    for configured_path in paths {
        let locator = match stable_absolute_locator(configured_path, locator_base) {
            Ok(locator) => locator,
            Err(error) => {
                push_diag(&mut report.diagnostics, Path::new(configured_path), None, "plugin", error);
                continue;
            }
        };
        if !seen_locators.insert(locator.identity.clone()) {
            push_diag(
                &mut report.diagnostics,
                &locator.live,
                None,
                "plugin",
                "duplicate configured plugin path ignored",
            );
            continue;
        }

        let instance_id = plugin_instance_id(&locator.identity);
        if let Some(existing) = seen_instances.insert(instance_id.clone(), locator.identity.clone())
        {
            push_diag(
                &mut report.diagnostics,
                &locator.live,
                None,
                "plugin",
                format!("plugin instance identifier collides with {}", existing.display()),
            );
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
            push_diag(
                &mut report.diagnostics,
                &locator.live,
                None,
                "manifest",
                format!("{error:#}"),
            );
        }
    }

    crate::skills::disambiguate_skill_invocations(&mut report.skills);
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
) -> anyhow::Result<RawManifest> {
    let manifest: RawManifest =
        serde_json::from_str(raw).context("plugin.json is invalid or not valid JSON")?;
    if manifest.schema != PLUGIN_SCHEMA_V1 {
        bail!("unsupported Agent Plugins `$schema`; only v1.0.0 is supported");
    }
    validate_plugin_name(&manifest.name)?;
    let _ = (
        &manifest.homepage,
        &manifest.repository,
        &manifest.license,
        manifest.author.as_ref().map(|a| (&a.name, &a.email, &a.url)),
        &manifest.keywords,
    );
    for key in manifest.extra.keys() {
        push_diag(
            diagnostics,
            path,
            Some(&manifest.name),
            "manifest",
            format!("unknown top-level field `{key}` ignored"),
        );
    }
    if manifest
        .extensions
        .as_ref()
        .is_some_and(|extensions| !extensions.is_object())
    {
        push_diag(
            diagnostics,
            path,
            Some(&manifest.name),
            "manifest",
            "non-object `extensions` field ignored",
        );
    }
    Ok(manifest)
}

fn validate_plugin_name(name: &str) -> anyhow::Result<()> {
    let len = name.chars().count();
    if !(1..=64).contains(&len)
        || name.contains("--")
        || name.contains("..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-.".contains(&byte))
        || !name.as_bytes().first().is_some_and(|b| b.is_ascii_alphanumeric())
        || !name.as_bytes().last().is_some_and(|b| b.is_ascii_alphanumeric())
    {
        bail!("plugin `name` does not satisfy Agent Plugins v1 naming constraints");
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
                push_diag(
                    diagnostics,
                    &skills_dir,
                    Some(plugin_name),
                    "skill",
                    format!("failed to read one skill directory entry: {error}"),
                );
            }
            entries
        }
        Err(error) => {
            push_diag(diagnostics, &skills_dir, Some(plugin_name), "skills", error);
            return Vec::new();
        }
    };

    let mut packages = Vec::new();
    for entry in entries {
        if std::fs::symlink_metadata(entry.join("SKILL.md")).is_err() {
            continue;
        }
        match load_agent_plugin_skill(&entry, root, plugin_name, instance_id) {
            Ok((package, script_diagnostics)) => {
                for error in script_diagnostics {
                    push_diag(diagnostics, &entry, Some(plugin_name), "skill-script", error);
                }
                packages.push(package);
            }
            Err(error) => push_diag(diagnostics, &entry, Some(plugin_name), "skill", error),
        }
    }
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    packages
}

fn read_mcp_document(
    root: &Path,
    plugin_name: &str,
    diagnostics: &mut Vec<PluginLoadDiagnostic>,
) -> Option<(PathBuf, BTreeMap<String, Value>)> {
    let mcp_path = root.join("mcp.json");
    let metadata = match std::fs::symlink_metadata(&mcp_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            push_diag(diagnostics, &mcp_path, Some(plugin_name), "mcp", error);
            return None;
        }
    };
    if !metadata.is_file() && !metadata.file_type().is_symlink() {
        push_diag(
            diagnostics,
            &mcp_path,
            Some(plugin_name),
            "mcp",
            "mcp.json does not resolve to a regular file",
        );
        return None;
    }
    let parse = || -> anyhow::Result<(PathBuf, BTreeMap<String, Value>)> {
        let resolved = contained_regular_file(&mcp_path, root)?;
        let raw = std::fs::read_to_string(&resolved)?;
        let doc: RawMcpDoc =
            serde_json::from_str(&raw).context("mcp.json is not valid or malformed JSON")?;
        if let Some(key) = doc.extra.keys().next() {
            bail!("mcp.json contains unknown top-level field `{key}`");
        }
        if doc.schema != MCP_SCHEMA_V1 {
            bail!("mcp.json targets an unsupported or mismatched Agent Plugins version");
        }
        Ok((resolved, doc.mcp_servers))
    };
    match parse() {
        Ok(parsed) => Some(parsed),
        Err(error) => {
            push_diag(diagnostics, &mcp_path, Some(plugin_name), "mcp", format!("{error:#}"));
            None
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
    let Some((mcp_path, servers)) = read_mcp_document(root, plugin_name, diagnostics) else {
        return BTreeMap::new();
    };
    let mut loaded = BTreeMap::new();
    let mut runtime_data_path: Option<Option<PathBuf>> = None;
    for (server_name, value) in servers {
        let is_stdio = value.get("type").and_then(Value::as_str) == Some("stdio");
        if is_stdio && mode == PluginLoadMode::Runtime && runtime_data_path.is_none() {
            runtime_data_path = Some(
                plugin_data_root_for_mode(plugin_data_root, mode)
                    .and_then(|data_root| prepare_plugin_data_directory(&data_root, instance_id))
                    .map_err(|error| {
                        push_diag(
                            diagnostics,
                            intended_data_path,
                            Some(plugin_name),
                            "plugin-data",
                            format!("persistent plugin data root is unavailable: {error:#}"),
                        );
                    })
                    .ok(),
            );
        }
        let data_path = match mode {
            PluginLoadMode::Inspect if is_stdio => Some(intended_data_path),
            PluginLoadMode::Runtime if is_stdio => {
                runtime_data_path.as_ref().and_then(|p| p.as_deref())
            }
            _ => None,
        };
        match parse_mcp_server(&value, root, data_path, mode) {
            Ok(Some(config)) => {
                loaded.insert(plugin_connection_id(instance_id, &server_name), config);
            }
            Ok(None) => push_diag(
                diagnostics,
                &mcp_path,
                Some(plugin_name),
                "mcp-server",
                format!("server `{server_name}` uses legacy SSE, which this client does not support"),
            ),
            Err(error) => push_diag(
                diagnostics,
                &mcp_path,
                Some(plugin_name),
                "mcp-server",
                format!("server `{server_name}`: {error}"),
            ),
        }
    }
    loaded
}

fn parse_mcp_server(
    value: &Value,
    root: &Path,
    data_path: Option<&Path>,
    mode: PluginLoadMode,
) -> anyhow::Result<Option<McpServerConfig>> {
    match serde_json::from_value::<RawMcpServer>(value.clone())? {
        RawMcpServer::Stdio { command, args, mut env, cwd } => {
            let data_path = data_path.context("persistent PLUGIN_DATA is unavailable")?;
            let command = resolve_command(&command, root)?;
            let args = args.into_iter().map(|v| expand_placeholders(&v, root, data_path)).collect();
            if env.keys().any(|key| reserved_plugin_env_name(key)) {
                bail!("stdio `env` must not define PLUGIN_ROOT or PLUGIN_DATA");
            }
            for value in env.values_mut() {
                *value = expand_placeholders(value, root, data_path);
            }
            let (cwd, cwd_boundary) = match cwd {
                Some(value) => {
                    let boundary = if value == "${PLUGIN_DATA}" || value.starts_with("${PLUGIN_DATA}/") {
                        PluginCwdBoundary::Data
                    } else {
                        PluginCwdBoundary::Root
                    };
                    (resolve_cwd_for_mode(&value, root, data_path, mode)?, boundary)
                }
                None => (root.to_path_buf(), PluginCwdBoundary::Root),
            };
            Ok(Some(McpServerConfig::Stdio(McpStdioConfig {
                command,
                args,
                env,
                cwd: Some(cwd.to_string_lossy().to_string()),
                plugin: Some(PluginProcessContext {
                    root: root.to_string_lossy().to_string(),
                    data: data_path.to_string_lossy().to_string(),
                    cwd_boundary,
                }),
            })))
        }
        RawMcpServer::StreamableHttp { url, headers } => {
            parse_http_config(url, headers).map(McpServerConfig::StreamableHttp).map(Some)
        }
        RawMcpServer::Sse { url, headers } => {
            parse_http_config(url, headers)?;
            Ok(None)
        }
    }
}

fn parse_http_config(
    url: String,
    mut headers: HashMap<String, String>,
) -> anyhow::Result<McpHttpConfig> {
    validate_remote_url(&url)?;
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
    headers.retain(|name, _| !client_owned_http_header(name));
    Ok(McpHttpConfig { url, headers })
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
    tempfile::NamedTempFile::new_in(path)
        .with_context(|| format!("PLUGIN_DATA is not writable: {}", path.display()))?;
    Ok(())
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
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.is_dir() && !metadata.file_type().is_symlink() => {
            push_diag(diagnostics, &path, Some(plugin_name), component, format!("{name} does not resolve to a directory"));
            return None;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            push_diag(diagnostics, &path, Some(plugin_name), component, error);
            return None;
        }
    }
    match std::fs::canonicalize(&path) {
        Ok(path) if path.starts_with(root) && path.is_dir() => Some(path),
        Ok(_) => {
            push_diag(diagnostics, &path, Some(plugin_name), component, format!("{name} resolves outside the plugin root"));
            None
        }
        Err(error) => {
            push_diag(diagnostics, &path, Some(plugin_name), component, error);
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

#[cfg(windows)]
fn reserved_plugin_env_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("PLUGIN_ROOT") || name.eq_ignore_ascii_case("PLUGIN_DATA")
}

#[cfg(not(windows))]
fn reserved_plugin_env_name(name: &str) -> bool {
    name == "PLUGIN_ROOT" || name == "PLUGIN_DATA"
}

fn neutralize_diagnostics(diagnostics: &mut [PluginLoadDiagnostic]) {
    for diagnostic in diagnostics {
        diagnostic.path = neutralize_control_characters(&diagnostic.path);
        diagnostic.plugin = diagnostic.plugin.as_deref().map(neutralize_control_characters);
        diagnostic.component = neutralize_control_characters(&diagnostic.component);
        diagnostic.error = neutralize_control_characters(&diagnostic.error);
    }
}

fn neutralize_control_characters(value: &str) -> String {
    value.chars().fold(String::with_capacity(value.len()), |mut output, character| {
        match character {
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}' => {
                let _ = write!(output, "\\u{{{:04X}}}", character as u32);
            }
            _ => output.push(character),
        }
        output
    })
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
            serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": name }).to_string(),
        );
    }

    fn write_skill(root: &Path, dir: &str, name: &str) {
        write_file(
            &root.join("skills").join(dir).join("SKILL.md"),
            format!("---\nname: {name}\ndescription: Use this skill in plugin loader tests.\n---\n\n# {name}\n"),
        );
    }

    fn write_mcp(root: &Path, servers: Value) {
        write_file(
            &root.join("mcp.json"),
            serde_json::json!({ "$schema": MCP_SCHEMA_V1, "mcpServers": servers }).to_string(),
        );
    }

    fn load(root: &Path, data_root: &Path) -> PluginLoadReport {
        load_plugin_paths(&[root.to_string_lossy().to_string()], root.parent().unwrap(), data_root)
    }

    fn only_stdio(report: &PluginLoadReport) -> &McpStdioConfig {
        assert_eq!(report.mcp_servers.len(), 1);
        match report.mcp_servers.values().next().unwrap() {
            McpServerConfig::Stdio(config) => config,
            McpServerConfig::StreamableHttp(_) => panic!("expected a stdio server"),
        }
    }

    fn diagnostic_contains(report: &PluginLoadReport, component: &str, needle: &str) -> bool {
        report
            .diagnostics
            .iter()
            .any(|d| d.component == component && d.error.contains(needle))
    }

    #[test]
    fn loads_valid_plugin_skill_and_stdio_runtime_context() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("portable-plugin");
        let data_root = tmp.path().join("plugin-data");
        write_manifest(&root, "portable.tools");
        write_skill(&root, "deploy", "deploy");
        write_file(&root.join("bin/server"), "test executable placeholder");
        write_mcp(&root, serde_json::json!({
            "local": {
                "type": "stdio", "command": "./bin/server",
                "args": ["--root=${PLUGIN_ROOT}", "--data=${PLUGIN_DATA}", "unchanged"],
                "env": { "ROOT_PATH": "${PLUGIN_ROOT}", "CACHE_PATH": "${PLUGIN_DATA}/cache" },
                "cwd": "${PLUGIN_DATA}/runtime"
            }
        }));

        let report = load(&root, &data_root);
        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        assert_eq!((report.plugins.len(), report.skills.len()), (1, 1));
        let plugin = &report.plugins[0];
        let canonical_root = fs::canonicalize(&root).unwrap();
        let canonical_data = fs::canonicalize(&plugin.data_path).unwrap();
        assert_eq!(plugin.name, "portable.tools");
        assert_eq!(plugin.root_path, canonical_root.to_string_lossy());
        assert_eq!(plugin.skill_ids, vec![report.skills[0].id.clone()]);
        assert_eq!(plugin.mcp_server_ids.len(), 1);
        assert_eq!(report.skills[0].id, format!("{}.deploy", plugin.instance_id));

        let config = only_stdio(&report);
        assert_eq!(config.command, fs::canonicalize(root.join("bin/server")).unwrap().to_string_lossy());
        assert_eq!(config.args, vec![
            format!("--root={}", canonical_root.display()),
            format!("--data={}", canonical_data.display()),
            "unchanged".to_string(),
        ]);
        assert_eq!(config.env["ROOT_PATH"], canonical_root.to_string_lossy());
        assert_eq!(config.env["CACHE_PATH"], format!("{}/cache", canonical_data.display()));
        assert_eq!(config.cwd.as_deref(), Some(fs::canonicalize(canonical_data.join("runtime")).unwrap().to_string_lossy().as_ref()));
        let process = config.plugin.as_ref().unwrap();
        assert_eq!((&process.root, &process.data), (&canonical_root.to_string_lossy().to_string(), &canonical_data.to_string_lossy().to_string()));
    }

    #[test]
    fn manifest_nonfatal_diagnostics_control_chars_and_fatal_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let fwd = tmp.path().join("forward-compatible");
        write_file(&fwd.join("plugin.json"), serde_json::json!({
            "$schema": PLUGIN_SCHEMA_V1, "name": "forward-compatible",
            "future\n\r\t\u{001b}\u{0085}": { "opaque": true }, "extensions": "not-an-object"
        }).to_string());
        let report = load(&fwd, &tmp.path().join("data"));
        assert_eq!((report.plugins.len(), report.diagnostics.len()), (1, 2));
        assert!(diagnostic_contains(&report, "manifest", "unknown top-level field"));
        assert!(diagnostic_contains(&report, "manifest", "ignored"));
        assert!(diagnostic_contains(&report, "manifest", "non-object `extensions` field ignored"));
        let diag = report.diagnostics.iter().find(|d| d.error.contains("future")).unwrap();
        assert!(!diag.error.chars().any(char::is_control) && diag.error.contains("\\n\\r\\t") && diag.error.contains("\\u{001B}") && diag.error.contains("\\u{0085}"));

        let cases = [
            ("missing-schema", serde_json::json!({ "name": "missing-schema" })),
            ("unsupported-schema", serde_json::json!({ "$schema": "https://agent-plugins.org/schemas/2.0.0/plugin.schema.json", "name": "unsupported-schema" })),
            ("invalid-name", serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": "Invalid-Name" })),
            ("invalid-author", serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": "invalid-author", "author": { "unexpected": true } })),
        ];
        let mut paths = Vec::new();
        for (dir, manifest) in cases {
            let root = tmp.path().join(dir);
            write_file(&root.join("plugin.json"), manifest.to_string());
            write_skill(&root, "valid-skill", "valid-skill");
            write_mcp(&root, serde_json::json!({ "server": { "type": "stdio", "command": "echo" } }));
            paths.push(root.to_string_lossy().to_string());
        }
        let fatal = load_plugin_paths(&paths, tmp.path(), &tmp.path().join("data"));
        assert!(fatal.plugins.is_empty() && fatal.skills.is_empty() && fatal.mcp_servers.is_empty());
        assert_eq!(fatal.diagnostics.iter().filter(|d| d.component == "manifest").count(), 4);
    }

    #[test]
    fn fault_isolation_for_invalid_skills_mcp_envelope_and_unavailable_data_root() {
        let tmp = tempfile::tempdir().unwrap();
        let s_root = tmp.path().join("skill-isolation");
        write_manifest(&s_root, "skill-isolation");
        write_skill(&s_root, "valid-skill", "valid-skill");
        write_skill(&s_root, "invalid-skill", "different-name");
        write_mcp(&s_root, serde_json::json!({ "server": { "type": "stdio", "command": "echo" } }));
        let s_report = load(&s_root, &tmp.path().join("data"));
        assert_eq!((s_report.plugins.len(), s_report.skills.len(), s_report.mcp_servers.len()), (1, 1, 1));
        assert!(diagnostic_contains(&s_report, "skill", "must match parent directory"));

        let e_root = tmp.path().join("bad-envelope");
        write_manifest(&e_root, "bad-envelope");
        write_skill(&e_root, "valid-skill", "valid-skill");
        write_file(&e_root.join("mcp.json"), serde_json::json!({ "$schema": MCP_SCHEMA_V1, "mcpServers": {}, "unknown": true }).to_string());
        let e_report = load(&e_root, &tmp.path().join("data2"));
        assert_eq!((e_report.plugins.len(), e_report.skills.len(), e_report.mcp_servers.len()), (1, 1, 0));
        assert!(diagnostic_contains(&e_report, "mcp", "unknown top-level field"));

        let d_root = tmp.path().join("data-root-isolation");
        let bad_data = tmp.path().join("not-a-directory");
        write_manifest(&d_root, "data-root-isolation");
        write_skill(&d_root, "valid-skill", "valid-skill");
        write_mcp(&d_root, serde_json::json!({
            "remote": { "type": "streamable-http", "url": "https://example.com/mcp" },
            "local": { "type": "stdio", "command": "echo" }
        }));
        write_file(&bad_data, "blocks directory creation");
        let d_report = load(&d_root, &bad_data);
        assert_eq!((d_report.plugins.len(), d_report.skills.len(), d_report.mcp_servers.len()), (1, 1, 1));
        assert!(matches!(d_report.mcp_servers.values().next(), Some(McpServerConfig::StreamableHttp(_))));
        assert!(diagnostic_contains(&d_report, "plugin-data", "data root is unavailable"));
        assert!(diagnostic_contains(&d_report, "mcp-server", "server `local`: persistent PLUGIN_DATA is unavailable"));
    }

    #[test]
    fn inspect_and_runtime_data_materialization_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("inspection-and-remote");
        let absent_data = tmp.path().join("must-not-be-created");
        write_manifest(&root, "inspection-and-remote");
        write_skill(&root, "valid-skill", "valid-skill");
        write_mcp(&root, serde_json::json!({
            "remote": { "type": "streamable-http", "url": "https://example.com/mcp" },
            "local": { "type": "stdio", "command": "echo", "cwd": "${PLUGIN_DATA}/runtime/cache" }
        }));

        let inspected = inspect_plugin_paths(&[root.to_string_lossy().to_string()], root.parent().unwrap(), &absent_data);
        assert!(inspected.diagnostics.is_empty(), "{:?}", inspected.diagnostics);
        assert_eq!((inspected.plugins.len(), inspected.skills.len(), inspected.mcp_servers.len()), (1, 1, 2));
        assert!(!absent_data.exists());

        let remote_only = tmp.path().join("remote-only");
        write_manifest(&remote_only, "remote-only");
        write_mcp(&remote_only, serde_json::json!({ "remote": { "type": "streamable-http", "url": "https://example.com/mcp" } }));
        assert!(load_plugin_paths(&[], tmp.path(), &absent_data).diagnostics.is_empty());
        let remote_report = load(&remote_only, &absent_data);
        assert!(remote_report.diagnostics.is_empty() && remote_report.mcp_servers.len() == 1);
        assert!(!absent_data.exists());
    }

    #[test]
    fn mcp_server_commands_urls_headers_and_placeholders() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(resolve_command("my server", tmp.path()).unwrap(), "my server");
        #[cfg(unix)]
        assert_eq!(resolve_command(r"my\server", tmp.path()).unwrap(), r"my\server");
        assert!(resolve_command("bin/server", tmp.path()).is_err());

        let root = tmp.path().join("server-isolation");
        write_manifest(&root, "server-isolation");
        write_mcp(&root, serde_json::json!({
            "valid": { "type": "stdio", "command": "echo" },
            "bad-command": { "type": "stdio", "command": "bin/echo" },
            "bad-cwd": { "type": "stdio", "command": "echo", "cwd": "${PLUGIN_DATA}/../escape" },
            "reserved-env": { "type": "stdio", "command": "echo", "env": { "PLUGIN_ROOT": "override" } },
            "unknown-transport": { "type": "websocket", "url": "https://example.com" },
            "legacy": { "type": "sse", "url": "https://example.com/events" }
        }));
        let report = load(&root, &tmp.path().join("data"));
        assert_eq!((report.plugins.len(), report.mcp_servers.len()), (1, 1));
        for server in ["bad-command", "bad-cwd", "reserved-env", "unknown-transport", "legacy"] {
            assert!(diagnostic_contains(&report, "mcp-server", server), "missing {server}");
        }

        for url in ["https://example.com/mcp", "http://localhost:8080/mcp", "http://127.0.0.1/mcp", "http://[::1]/mcp"] {
            validate_remote_url(url).unwrap();
        }
        for url in ["http://example.com/mcp", "ftp://example.com/mcp", "https://user@example.com/mcp", "https://example.com/mcp#frag", "/rel"] {
            assert!(validate_remote_url(url).is_err());
        }
        assert_eq!(
            parse_http_config("https://example.com/mcp".into(), HashMap::from([
                ("Accept".into(), "text/plain".into()), ("Content-Type".into(), "text/plain".into()), ("X-Visible".into(), "${PLUGIN_ROOT}".into())
            ])).unwrap().headers,
            HashMap::from([("X-Visible".to_string(), "${PLUGIN_ROOT}".to_string())])
        );
        assert!(parse_http_config("https://example.com/mcp".into(), HashMap::from([("X-Test".into(), "1".into()), ("x-test".into(), "2".into())])).is_err());
        assert!(parse_http_config("https://example.com/mcp".into(), HashMap::from([("bad header".into(), "1".into())])).is_err());
        assert!(parse_http_config("https://example.com/mcp".into(), HashMap::from([("X-Test".into(), "a\nb".into())])).is_err());

        let p_root = Path::new("/plugins/${PLUGIN_DATA}/root");
        let p_data = Path::new("/state/plugin-data");
        assert_eq!(
            expand_placeholders("${PLUGIN_ROOT}|${PLUGIN_DATA}|x${PLUGIN_ROOT}${PLUGIN_DATA}y|${UNKNOWN}", p_root, p_data),
            "/plugins/${PLUGIN_DATA}/root|/state/plugin-data|x/plugins/${PLUGIN_DATA}/root/state/plugin-datay|${UNKNOWN}"
        );
        let c_root = fs::canonicalize(&root).unwrap();
        let c_data = fs::canonicalize(tmp.path().join("data")).unwrap();
        let raw_cwd = "${PLUGIN_DATA}/root-copy${PLUGIN_ROOT}/data-copy${PLUGIN_DATA}";
        let resolved = resolve_cwd(raw_cwd, &c_root, &c_data).unwrap();
        assert!(resolved.starts_with(&c_data) && !resolved.to_string_lossy().contains("${PLUGIN_"));
        #[cfg(unix)]
        {
            let suffix = c_root.strip_prefix(Path::new("/")).unwrap();
            fs::create_dir_all(c_root.join(suffix)).unwrap();
            assert!(resolve_cwd("./${PLUGIN_ROOT}", &c_root, &c_data).unwrap().starts_with(&c_root));
        }
    }

    #[test]
    fn identity_persistence_and_duplicate_plugin_skill_disambiguation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("stable-plugin");
        let data_root = tmp.path().join("data");
        write_file(&root.join("plugin.json"), serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": "stable-plugin", "version": "1.0.0" }).to_string());
        let first = load_plugin_paths(&["./stable-plugin".into()], tmp.path(), &data_root);
        write_file(Path::new(&first.plugins[0].data_path).join("sentinel").as_path(), "persistent");
        write_file(&root.join("plugin.json"), serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": "stable-plugin", "version": "2.0.0" }).to_string());
        let second = load_plugin_paths(&["stable-plugin/./".into()], tmp.path(), &data_root);
        assert_eq!(first.plugins[0].instance_id, second.plugins[0].instance_id);
        assert_eq!(first.plugins[0].data_path, second.plugins[0].data_path);
        assert_eq!(second.plugins[0].version.as_deref(), Some("2.0.0"));
        assert_eq!(fs::read_to_string(Path::new(&first.plugins[0].data_path).join("sentinel")).unwrap(), "persistent");

        let a = tmp.path().join("first-install");
        let b = tmp.path().join("second-install");
        for dir in [&a, &b] {
            write_manifest(dir, "same-plugin");
            write_skill(dir, "deploy", "deploy");
        }
        let dup = load_plugin_paths(&[a.to_string_lossy().into(), b.to_string_lossy().into()], tmp.path(), &data_root);
        assert_eq!((dup.plugins.len(), dup.skills.len()), (2, 2));
        assert_ne!(dup.plugins[0].instance_id, dup.plugins[1].instance_id);
        assert_ne!(dup.skills[0].invocation_name, dup.skills[1].invocation_name);
        assert!(dup.skills.iter().all(|s| s.invocation_name.starts_with("same-plugin:deploy@")));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_unwritable_data_security_invariants() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let data_root = tmp.path().join("plugin-data");

        // Manifest symlink escape rejects entire plugin
        let m_esc = tmp.path().join("manifest-escape");
        fs::create_dir_all(&m_esc).unwrap();
        write_file(&tmp.path().join("outside-m.json"), serde_json::json!({ "$schema": PLUGIN_SCHEMA_V1, "name": "manifest-escape" }).to_string());
        symlink(tmp.path().join("outside-m.json"), m_esc.join("plugin.json")).unwrap();
        let m_rep = load(&m_esc, &data_root);
        assert!(m_rep.plugins.is_empty() && m_rep.diagnostics.iter().filter(|d| d.component == "manifest").count() == 1);

        // Escaping skill, command, and skills-dir symlinks isolate only failing components
        let comp = tmp.path().join("component-escape");
        write_manifest(&comp, "component-escape");
        write_skill(&comp, "valid-skill", "valid-skill");
        write_file(&tmp.path().join("outside-skill.md"), "---\nname: escaped-skill\ndescription: No.\n---\n");
        fs::create_dir_all(comp.join("skills/escaped-skill")).unwrap();
        symlink(tmp.path().join("outside-skill.md"), comp.join("skills/escaped-skill/SKILL.md")).unwrap();
        write_file(&tmp.path().join("outside-cmd"), "no");
        fs::create_dir_all(comp.join("bin")).unwrap();
        symlink(tmp.path().join("outside-cmd"), comp.join("bin/escaped")).unwrap();
        write_mcp(&comp, serde_json::json!({ "valid": { "type": "stdio", "command": "echo" }, "escaped": { "type": "stdio", "command": "./bin/escaped" } }));
        let c_rep = load(&comp, &data_root);
        assert_eq!((c_rep.plugins.len(), c_rep.skills.len(), c_rep.mcp_servers.len()), (1, 1, 1));
        assert!(diagnostic_contains(&c_rep, "skill", "plugin root") && diagnostic_contains(&c_rep, "mcp-server", "escaped"));

        let s_dir = tmp.path().join("skills-dir-escape");
        write_manifest(&s_dir, "skills-dir-escape");
        write_file(&tmp.path().join("outside-skills/outside-skill/SKILL.md"), "---\nname: outside-skill\ndescription: No.\n---\n");
        symlink(tmp.path().join("outside-skills"), s_dir.join("skills")).unwrap();
        write_mcp(&s_dir, serde_json::json!({ "valid": { "type": "stdio", "command": "echo" } }));
        let sd_rep = load(&s_dir, &data_root);
        assert!(sd_rep.plugins.len() == 1 && sd_rep.skills.is_empty() && sd_rep.mcp_servers.len() == 1);
        assert!(diagnostic_contains(&sd_rep, "skills", "outside the plugin root"));

        // Symlink parent traversal keeps instance identity; escaping data cwd fails before create_dir_all
        let alias = tmp.path().join("alias");
        let p1 = tmp.path().join("first-parent/plugin");
        let p2 = tmp.path().join("second-parent/plugin");
        fs::create_dir_all(tmp.path().join("first-parent/inside")).unwrap();
        fs::create_dir_all(tmp.path().join("second-parent/inside")).unwrap();
        write_manifest(&p1, "symlink-traversal");
        write_manifest(&p2, "symlink-traversal");
        symlink(tmp.path().join("first-parent/inside"), &alias).unwrap();
        let a1 = load_plugin_paths(&["alias/../plugin".into()], tmp.path(), &data_root);
        fs::remove_file(&alias).unwrap();
        symlink(tmp.path().join("second-parent/inside"), &alias).unwrap();
        let a2 = load_plugin_paths(&["alias/../plugin".into()], tmp.path(), &data_root);
        assert_eq!((&a1.plugins[0].instance_id, &a1.plugins[0].data_path), (&a2.plugins[0].instance_id, &a2.plugins[0].data_path));
        assert_ne!(a1.plugins[0].root_path, a2.plugins[0].root_path);

        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, data_root.join("escape")).unwrap();
        assert!(resolve_cwd("${PLUGIN_DATA}/escape/created", &fs::canonicalize(&comp).unwrap(), &fs::canonicalize(&data_root).unwrap()).unwrap_err().to_string().contains("outside PLUGIN_DATA"));
        assert!(!outside.join("created").exists());

        // Symlinked or unwritable instance PLUGIN_DATA isolates only stdio servers
        let inst = tmp.path().join("instance-data-alias");
        write_manifest(&inst, "instance-data-alias");
        write_mcp(&inst, serde_json::json!({ "remote": { "type": "streamable-http", "url": "https://example.com/mcp" }, "local": { "type": "stdio", "command": "echo" } }));
        let id = plugin_instance_id(&stable_absolute_locator(inst.to_string_lossy().as_ref(), tmp.path()).unwrap().identity);
        let shared = data_root.join("shared");
        fs::create_dir_all(&shared).unwrap();
        symlink(&shared, data_root.join(&id)).unwrap();
        let sl_rep = load(&inst, &data_root);
        assert!(sl_rep.plugins.len() == 1 && sl_rep.mcp_servers.len() == 1);
        assert!(diagnostic_contains(&sl_rep, "plugin-data", "real directory directly beneath"));

        let ro_inst = tmp.path().join("unwritable-instance-data");
        write_manifest(&ro_inst, "unwritable-instance-data");
        write_mcp(&ro_inst, serde_json::json!({ "remote": { "type": "streamable-http", "url": "https://example.com/mcp" }, "local": { "type": "stdio", "command": "echo" } }));
        let ro_id = plugin_instance_id(&stable_absolute_locator(ro_inst.to_string_lossy().as_ref(), tmp.path()).unwrap().identity);
        let ro_dir = data_root.join(ro_id);
        fs::create_dir(&ro_dir).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::OpenOptions::new().write(true).create_new(true).open(ro_dir.join("preflight")).is_err() {
            let ro_rep = load(&ro_inst, &data_root);
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(ro_rep.plugins.len() == 1 && ro_rep.mcp_servers.len() == 1);
            assert!(diagnostic_contains(&ro_rep, "plugin-data", "PLUGIN_DATA is not writable"));
            assert!(diagnostic_contains(&ro_rep, "mcp-server", "server `local`: persistent PLUGIN_DATA is unavailable"));
        } else {
            let _ = fs::remove_file(ro_dir.join("preflight"));
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}
