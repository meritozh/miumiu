use crate::features::{FeatureId, FeatureScopeId, EXTENSION_SKILLS};
use crate::tools::registry::ToolRegistration;
use crate::tools::registry::ToolRegistry;
use crate::tools::types::{Tool, ToolEffectContract, ToolHandler};
use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPackage {
    pub id: String,
    /// User-facing activation key. Legacy packages use their display name;
    /// Agent Plugin packages use `plugin-name:skill-name` (with a stable
    /// instance suffix only when needed to disambiguate duplicate installs).
    #[serde(default)]
    pub invocation_name: String,
    pub name: String,
    pub description: String,
    pub root_path: String,
    pub skill_md_path: String,
    /// Canonical package boundary for Agent Plugin skills. Legacy native
    /// skills have no portable package boundary and retain their old behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary_root: Option<String>,
    pub scripts: Vec<SkillScript>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillScript {
    pub name: String,
    pub path: String,
    pub executable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLoadDiagnostic {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLoadReport {
    pub packages: Vec<SkillPackage>,
    pub diagnostics: Vec<SkillLoadDiagnostic>,
}

pub fn load_skill_roots(roots: &[String]) -> SkillLoadReport {
    let mut report = SkillLoadReport::default();

    for root in roots {
        let path = PathBuf::from(root);
        if path.join("SKILL.md").exists() {
            match load_package(&path) {
                Ok(package) => report.packages.push(package),
                Err(error) => report.diagnostics.push(SkillLoadDiagnostic {
                    path: root.clone(),
                    error: error.to_string(),
                }),
            }
            continue;
        }

        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) => {
                report.diagnostics.push(SkillLoadDiagnostic {
                    path: root.clone(),
                    error: error.to_string(),
                });
                continue;
            }
        };

        for entry in entries.flatten() {
            let package_path = entry.path();
            if !package_path.join("SKILL.md").exists() {
                continue;
            }
            match load_package(&package_path) {
                Ok(package) => report.packages.push(package),
                Err(error) => report.diagnostics.push(SkillLoadDiagnostic {
                    path: package_path.to_string_lossy().to_string(),
                    error: error.to_string(),
                }),
            }
        }
    }

    report
}

/// Make activation keys unique after every skill source has been merged.
/// Agent Plugin loading already isolates duplicate installed instances; this
/// final pass also covers collisions with legacy `skills.roots` packages.
pub fn disambiguate_skill_invocations(packages: &mut [SkillPackage]) {
    let mut counts = HashMap::<String, usize>::new();
    for package in packages.iter() {
        *counts.entry(package.invocation_name.clone()).or_default() += 1;
    }
    for package in packages {
        if counts
            .get(&package.invocation_name)
            .copied()
            .unwrap_or_default()
            > 1
        {
            let stable_id = package.id.split('.').next().unwrap_or(&package.id);
            package.invocation_name = format!(
                "{}@{}",
                package.invocation_name,
                &stable_id[..stable_id.len().min(8)]
            );
        }
    }
}

fn load_package(root: &Path) -> anyhow::Result<SkillPackage> {
    let skill_md_path = root.join("SKILL.md");
    let raw = std::fs::read_to_string(&skill_md_path)?;
    let metadata = parse_frontmatter(&raw);
    let id = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("skill")
        .to_string();
    let name = metadata.get("name").cloned().unwrap_or_else(|| id.clone());
    let description = metadata.get("description").cloned().unwrap_or_default();
    let scripts = load_scripts(root);

    Ok(SkillPackage {
        id,
        invocation_name: name.clone(),
        name,
        description,
        root_path: root.to_string_lossy().to_string(),
        skill_md_path: skill_md_path.to_string_lossy().to_string(),
        boundary_root: None,
        scripts,
    })
}

/// Load one Agent Skills package with the strict validation and containment
/// required when the package comes from an Agent Plugin.
pub(crate) fn load_agent_plugin_skill(
    root: &Path,
    plugin_root: &Path,
    plugin_name: &str,
    instance_id: &str,
) -> anyhow::Result<(SkillPackage, Vec<String>)> {
    let root = std::fs::canonicalize(root)
        .with_context(|| format!("failed to resolve skill directory {}", root.display()))?;
    if !root.starts_with(plugin_root) || !root.is_dir() {
        bail!("skill directory does not resolve inside the plugin root");
    }

    let skill_md_path = std::fs::canonicalize(root.join("SKILL.md"))
        .with_context(|| format!("failed to resolve {}", root.join("SKILL.md").display()))?;
    if !skill_md_path.starts_with(plugin_root) || !skill_md_path.is_file() {
        bail!("SKILL.md does not resolve to a regular file inside the plugin root");
    }

    let raw = std::fs::read_to_string(&skill_md_path)?;
    let metadata = parse_agent_skill_frontmatter(&raw)?;
    let directory_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .context("skill directory name is not valid UTF-8")?;
    if metadata.name != directory_name {
        bail!(
            "Agent Skill name `{}` must match parent directory `{directory_name}`",
            metadata.name
        );
    }

    let (scripts, diagnostics) = load_contained_scripts(&root, plugin_root);
    Ok((
        SkillPackage {
            id: format!("{instance_id}.{}", metadata.name),
            invocation_name: format!("{plugin_name}:{}", metadata.name),
            name: metadata.name,
            description: metadata.description,
            root_path: root.to_string_lossy().to_string(),
            skill_md_path: skill_md_path.to_string_lossy().to_string(),
            boundary_root: Some(plugin_root.to_string_lossy().to_string()),
            scripts,
        },
        diagnostics,
    ))
}

struct AgentSkillMetadata {
    name: String,
    description: String,
}

fn parse_agent_skill_frontmatter(raw: &str) -> anyhow::Result<AgentSkillMetadata> {
    let mut lines = raw.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        bail!("SKILL.md must start with YAML frontmatter");
    }

    let mut frontmatter = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        frontmatter.push(line);
    }
    if !closed {
        bail!("SKILL.md YAML frontmatter is not closed");
    }

    let value: serde_yaml::Value = serde_yaml::from_str(&frontmatter.join("\n"))
        .context("invalid SKILL.md YAML frontmatter")?;
    let mapping = value
        .as_mapping()
        .context("SKILL.md frontmatter must be a YAML mapping")?;
    let field = |name: &str| mapping.get(serde_yaml::Value::String(name.to_string()));

    let name = field("name")
        .and_then(serde_yaml::Value::as_str)
        .context("Agent Skill `name` is required and must be a string")?;
    validate_agent_skill_name(name)?;
    let description = field("description")
        .and_then(serde_yaml::Value::as_str)
        .context("Agent Skill `description` is required and must be a string")?;
    let description_len = description.chars().count();
    if !(1..=1024).contains(&description_len) {
        bail!("Agent Skill `description` must contain 1-1024 characters");
    }

    if let Some(value) = field("license") {
        if value.as_str().is_none() {
            bail!("Agent Skill `license` must be a string");
        }
    }
    if let Some(value) = field("compatibility") {
        let compatibility = value
            .as_str()
            .context("Agent Skill `compatibility` must be a string")?;
        if !(1..=500).contains(&compatibility.chars().count()) {
            bail!("Agent Skill `compatibility` must contain 1-500 characters");
        }
    }
    if let Some(value) = field("allowed-tools") {
        if value.as_str().is_none() {
            bail!("Agent Skill `allowed-tools` must be a string");
        }
    }
    if let Some(value) = field("metadata") {
        let metadata = value
            .as_mapping()
            .context("Agent Skill `metadata` must be a mapping")?;
        if metadata
            .iter()
            .any(|(key, value)| key.as_str().is_none() || value.as_str().is_none())
        {
            bail!("Agent Skill `metadata` keys and values must be strings");
        }
    }

    Ok(AgentSkillMetadata {
        name: name.to_string(),
        description: description.to_string(),
    })
}

fn validate_agent_skill_name(name: &str) -> anyhow::Result<()> {
    let len = name.chars().count();
    if !(1..=64).contains(&len)
        || name.starts_with('-')
        || name.ends_with('-')
        || name.contains("--")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        bail!(
            "Agent Skill `name` must be 1-64 lowercase ASCII letters, digits, or hyphens without edge or repeated hyphens"
        );
    }
    Ok(())
}

fn load_contained_scripts(root: &Path, plugin_root: &Path) -> (Vec<SkillScript>, Vec<String>) {
    let scripts_path = root.join("scripts");
    let metadata = match std::fs::symlink_metadata(&scripts_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return (Vec::new(), Vec::new());
        }
        Err(error) => return (Vec::new(), vec![error.to_string()]),
    };
    if !metadata.is_dir() && !metadata.file_type().is_symlink() {
        return (
            Vec::new(),
            vec!["scripts does not resolve to a directory".to_string()],
        );
    }
    let scripts_dir = match std::fs::canonicalize(&scripts_path) {
        Ok(path) if path.starts_with(plugin_root) && path.is_dir() => path,
        Ok(_) => {
            return (
                Vec::new(),
                vec!["scripts directory resolves outside the plugin root".to_string()],
            );
        }
        Err(error) => return (Vec::new(), vec![error.to_string()]),
    };

    let entries = match std::fs::read_dir(&scripts_dir) {
        Ok(entries) => entries,
        Err(error) => return (Vec::new(), vec![error.to_string()]),
    };
    let mut scripts = Vec::new();
    let mut diagnostics = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                diagnostics.push(error.to_string());
                continue;
            }
        };
        let source_path = entry.path();
        let path = match std::fs::canonicalize(&source_path) {
            Ok(path) if path.starts_with(plugin_root) && path.is_file() => path,
            Ok(_) => {
                diagnostics.push(format!(
                    "script {} does not resolve to a regular file inside the plugin root",
                    source_path.display()
                ));
                continue;
            }
            Err(error) => {
                diagnostics.push(format!("{}: {error}", source_path.display()));
                continue;
            }
        };
        let Some(name) = path
            .file_stem()
            .and_then(|name| name.to_str())
            .map(ToString::to_string)
        else {
            diagnostics.push(format!(
                "script name is not valid UTF-8: {}",
                path.display()
            ));
            continue;
        };
        scripts.push(SkillScript {
            name,
            executable: is_executable(&path),
            path: path.to_string_lossy().to_string(),
        });
    }
    scripts.sort_by(|left, right| left.name.cmp(&right.name));
    (scripts, diagnostics)
}

fn parse_frontmatter(raw: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut lines = raw.lines();
    if lines.next() != Some("---") {
        return map;
    }

    for line in lines {
        if line == "---" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            map.insert(
                key.trim().to_string(),
                value.trim().trim_matches('"').to_string(),
            );
        }
    }
    map
}

fn load_scripts(root: &Path) -> Vec<SkillScript> {
    let scripts_dir = root.join("scripts");
    let Ok(entries) = std::fs::read_dir(scripts_dir) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_file() {
                return None;
            }
            let name = path.file_stem()?.to_str()?.to_string();
            Some(SkillScript {
                name,
                executable: is_executable(&path),
                path: path.to_string_lossy().to_string(),
            })
        })
        .collect()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

pub fn register_skill_tools(
    packages: &[SkillPackage],
    registry: &ToolRegistry,
    scope: FeatureScopeId,
) -> anyhow::Result<Vec<ToolRegistration>> {
    let mut registrations = Vec::new();
    for package in packages {
        for script in package.scripts.iter().filter(|script| script.executable) {
            let tool_name = format!("skill:{}:{}", package.id, script.name);
            registrations.push(registry.register_scoped(
                scope,
                Tool {
                    name: tool_name,
                    description: format!("Run skill script {} from {}", script.name, package.name),
                    input_schema: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "args": {
                                "type": "array",
                                "items": { "type": "string" }
                            }
                        }
                    }),
                    output_schema: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "status": { "type": ["integer", "null"] },
                            "success": { "type": "boolean" },
                            "stdout": { "type": "string" },
                            "stderr": { "type": "string" }
                        },
                        "required": ["status", "success", "stdout", "stderr"]
                    }),
                    feature: FeatureId::new(EXTENSION_SKILLS).expect("static feature id is valid"),
                    effect: ToolEffectContract::non_idempotent_write(),
                    memory_exposure: crate::tools::types::MemoryExposureContract::none(),
                    handler: Arc::new(SkillScriptHandler {
                        script_path: script.path.clone(),
                        root_path: package.root_path.clone(),
                        boundary_root: package.boundary_root.clone(),
                    }),
                },
            )?);
        }
    }
    Ok(registrations)
}

struct SkillScriptHandler {
    script_path: String,
    root_path: String,
    boundary_root: Option<String>,
}

/// Maximum wall-clock seconds a skill script subprocess may run before
/// being timed out.
const SKILL_SCRIPT_TIMEOUT_SECS: u64 = 120;

#[async_trait::async_trait]
impl ToolHandler for SkillScriptHandler {
    async fn execute(
        &self,
        input: &serde_json::Value,
        _context: &crate::tools::types::ToolInvocationContext,
    ) -> anyhow::Result<serde_json::Value> {
        let args = input
            .get("args")
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let (script_path, working_directory) = if let Some(boundary_root) = &self.boundary_root {
            let boundary =
                revalidate_loaded_directory(boundary_root, boundary_root, "plugin root")?;
            let working_directory =
                revalidate_loaded_directory(&self.root_path, &boundary, "skill directory")?;
            let script_path = std::fs::canonicalize(&self.script_path)
                .with_context(|| format!("failed to resolve skill script {}", self.script_path))?;
            if !script_path.starts_with(&boundary) || !script_path.is_file() {
                bail!("skill script no longer resolves inside its loaded plugin root");
            }
            (script_path, working_directory)
        } else {
            (
                PathBuf::from(&self.script_path),
                PathBuf::from(&self.root_path),
            )
        };

        // Bound subprocess execution time so a hung skill script can't
        // pin a tool call (and the agent turn) forever.
        let subprocess = tokio::process::Command::new(&script_path)
            .args(args)
            .current_dir(&working_directory)
            .env_clear()
            .output();
        let output = match tokio::time::timeout(
            std::time::Duration::from_secs(SKILL_SCRIPT_TIMEOUT_SECS),
            subprocess,
        )
        .await
        {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => anyhow::bail!("skill script execution failed: {e}"),
            Err(_) => anyhow::bail!(
                "skill script timed out after {}s",
                SKILL_SCRIPT_TIMEOUT_SECS
            ),
        };

        Ok(serde_json::json!({
            "status": output.status.code(),
            "success": output.status.success(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }))
    }
}

fn revalidate_loaded_directory(
    original: &str,
    boundary: impl AsRef<Path>,
    label: &str,
) -> anyhow::Result<PathBuf> {
    let original = Path::new(original);
    let metadata = std::fs::symlink_metadata(original)
        .with_context(|| format!("failed to revalidate loaded {label}"))?;
    let canonical = std::fs::canonicalize(original)
        .with_context(|| format!("failed to revalidate loaded {label}"))?;
    if !original.is_absolute()
        || !metadata.file_type().is_dir()
        || canonical != original
        || !canonical.starts_with(boundary)
    {
        bail!("loaded {label} no longer resolves inside its original plugin boundary");
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_skill_package_from_root() {
        let tmp = tempfile::tempdir().unwrap();
        let skill_dir = tmp.path().join("demo");
        std::fs::create_dir_all(skill_dir.join("scripts")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: Demo\ndescription: Demo skill\n---\nbody",
        )
        .unwrap();
        std::fs::write(skill_dir.join("scripts").join("run.sh"), "#!/bin/sh\n").unwrap();

        let report = load_skill_roots(&[tmp.path().to_string_lossy().to_string()]);
        assert_eq!(report.packages.len(), 1);
        assert_eq!(report.packages[0].name, "Demo");
        assert_eq!(report.packages[0].scripts.len(), 1);
    }

    #[test]
    fn merged_skill_sources_receive_unique_invocation_names() {
        let package = |id: &str| SkillPackage {
            id: id.to_string(),
            invocation_name: "same-plugin:deploy".to_string(),
            name: "deploy".to_string(),
            description: String::new(),
            root_path: String::new(),
            skill_md_path: String::new(),
            boundary_root: None,
            scripts: Vec::new(),
        };
        let mut packages = vec![package("legacy"), package("0123456789abcdef.deploy")];

        disambiguate_skill_invocations(&mut packages);

        assert_eq!(packages[0].invocation_name, "same-plugin:deploy@legacy");
        assert_eq!(packages[1].invocation_name, "same-plugin:deploy@01234567");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plugin_skill_revalidates_working_directory_before_spawn() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let plugin = temp.path().join("plugin");
        let skill = plugin.join("skills/demo");
        let shared = plugin.join("shared");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let script = shared.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        let plugin = std::fs::canonicalize(plugin).unwrap();
        let skill_path = std::fs::canonicalize(&skill).unwrap();
        let script = std::fs::canonicalize(script).unwrap();

        std::fs::remove_dir(&skill).unwrap();
        symlink(&outside, &skill).unwrap();

        let handler = SkillScriptHandler {
            script_path: script.to_string_lossy().to_string(),
            root_path: skill_path.to_string_lossy().to_string(),
            boundary_root: Some(plugin.to_string_lossy().to_string()),
        };
        let error = handler
            .execute(
                &serde_json::json!({}),
                &crate::tools::types::ToolInvocationContext::global(
                    &crate::features::standard_snapshot(),
                ),
            )
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("skill directory"), "{error}");
    }
}
